use std::collections::VecDeque;
use std::io::Write;
use std::sync::Mutex;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_api::ResponsesApiRequest;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result;
use codex_protocol::error::UnexpectedResponseError;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
use http::StatusCode;
use image::DynamicImage;
use image::ImageFormat;
use image::ImageReader;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;
use image::codecs::webp::WebPEncoder;
use image::imageops::FilterType;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

#[cfg(test)]
#[path = "request_image_budget_tests.rs"]
mod tests;

const MIB: u64 = 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 2 * MIB as usize;
const MAX_IMAGE_EDGE: u32 = 1300;
const MAX_IMAGES: usize = 12;
const CACHE_BYTES: usize = 24 * MIB as usize;
const CACHE_ENTRIES: usize = 24;

type NormalizedImage = (ImageReference, Option<String>);
type ImageHash = [u8; 32];

#[derive(Default)]
struct ImageCache {
    entries: VecDeque<(ImageHash, Option<NormalizedImage>, usize)>,
    bytes: usize,
}

impl ImageCache {
    fn get(&mut self, key: ImageHash) -> Option<Option<NormalizedImage>> {
        let index = self.entries.iter().position(|entry| entry.0 == key)?;
        let entry = self.entries.remove(index)?;
        let result = entry.1.clone();
        self.entries.push_front(entry);
        Some(result)
    }

    fn insert(&mut self, key: ImageHash, image: Option<NormalizedImage>) {
        let bytes = image.as_ref().map_or(0, |(image, note)| {
            let ImageReference::Inline { image_url } = image else {
                return 0;
            };
            image_url.len() + note.as_ref().map_or(0, String::len)
        });
        if bytes > CACHE_BYTES || self.entries.iter().any(|entry| entry.0 == key) {
            return;
        }
        while self.bytes + bytes > CACHE_BYTES || self.entries.len() >= CACHE_ENTRIES {
            let Some((_, _, evicted_bytes)) = self.entries.pop_back() else {
                break;
            };
            self.bytes -= evicted_bytes;
        }
        self.bytes += bytes;
        self.entries.push_front((key, image, bytes));
    }
}

static IMAGE_CACHE: Mutex<ImageCache> = Mutex::new(ImageCache {
    entries: VecDeque::new(),
    bytes: 0,
});

#[derive(Clone, Copy, Debug)]
pub(crate) struct RequestImageBudget {
    body_bytes: u64,
    inline_bytes: u64,
}

impl RequestImageBudget {
    pub(crate) fn for_provider(provider: &ModelProviderInfo) -> Option<Self> {
        let capabilities = provider.capabilities.unwrap_or_default();
        let body_bytes = capabilities.request_body_max_bytes;
        let inline_bytes = capabilities.inline_image_max_bytes;
        (body_bytes.is_some() || inline_bytes.is_some()).then_some(Self {
            body_bytes: body_bytes.unwrap_or(u64::MAX),
            inline_bytes: inline_bytes.unwrap_or(u64::MAX),
        })
    }
}

pub(crate) fn too_large(request_id: Option<String>) -> CodexErr {
    CodexErr::new(CodexErrorDetails::UnexpectedStatus(UnexpectedResponseError {
        status: StatusCode::PAYLOAD_TOO_LARGE,
        user_message: Some(
            "The request is too large. Compact the conversation or remove images from this turn."
                .to_string(),
        ),
        body: String::new(),
        url: None,
        cf_ray: None,
        request_id,
        identity_authorization_error: None,
        identity_error_code: None,
    }))
}

enum ImagePart {
    Message(ContentItem),
    Tool(FunctionCallOutputContentItem),
    Generation(Box<ResponseItem>),
}

fn current_turn(input: &[ResponseItem]) -> usize {
    input
        .iter()
        .rposition(crate::compact::is_real_user_or_agent_message)
        .unwrap_or_default()
}

pub(crate) fn has_older_images(input: &[ResponseItem]) -> bool {
    input[..current_turn(input)].iter().any(|item| match item {
        ResponseItem::Message { content, .. } => content
            .iter()
            .any(|part| matches!(part, ContentItem::InputImage { .. })),
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => {
            output.content_items().is_some_and(|parts| {
                parts
                    .iter()
                    .any(|part| matches!(part, FunctionCallOutputContentItem::InputImage { .. }))
            })
        }
        ResponseItem::ImageGenerationCall { result, .. } => !result.is_empty(),
        _ => false,
    })
}

struct Candidate {
    item_index: usize,
    part_index: usize,
    image: ImageReference,
    detail: Option<ImageDetail>,
    revised_prompt: Option<String>,
}

impl Candidate {
    fn replace(&self, request: &mut ResponsesApiRequest, part: ImagePart, note: Option<String>) {
        match (&mut request.input[self.item_index], part) {
            (ResponseItem::Message { content, .. }, ImagePart::Message(part)) => {
                content[self.part_index] = part;
                if let Some(text) = note {
                    content.insert(self.part_index, ContentItem::InputText { text });
                }
            }
            (
                ResponseItem::FunctionCallOutput { output, .. }
                | ResponseItem::CustomToolCallOutput { output, .. },
                ImagePart::Tool(part),
            ) => {
                let content = output
                    .content_items_mut()
                    .expect("image candidate is in structured output");
                content[self.part_index] = part;
                if let Some(text) = note {
                    content.insert(
                        self.part_index,
                        FunctionCallOutputContentItem::InputText { text },
                    );
                }
            }
            (item @ ResponseItem::ImageGenerationCall { .. }, ImagePart::Generation(part)) => {
                *item = *part;
            }
            _ => unreachable!("image candidate identifies its original item"),
        }
    }
}

/// Budget only the provider request. Newest images are restored first from a
/// text-only baseline, so text and the complete request envelope get space first.
pub(crate) fn prepare(
    request: &mut ResponsesApiRequest,
    budget: Option<RequestImageBudget>,
    retry: bool,
) -> Result<()> {
    if budget.is_none() && !retry {
        return Ok(());
    }
    let current_turn = if retry {
        current_turn(&request.input)
    } else {
        0
    };
    let candidates = if budget.is_none() {
        replace_images(&mut request.input[..current_turn], usize::MAX)
    } else {
        replace_images(&mut request.input, current_turn)
    };
    if let Some(budget) = budget {
        fill_budget(request, budget, candidates)?;
    }
    Ok(())
}

pub(crate) fn omit_compaction_images(input: &mut [ResponseItem]) {
    replace_images(input, usize::MAX);
}

fn replace_images(input: &mut [ResponseItem], retain_from: usize) -> Vec<Candidate> {
    let mut candidates = Vec::new();
    for (item_index, item) in input.iter_mut().enumerate() {
        let keep_candidate = item_index >= retain_from;
        match item {
            ResponseItem::Message { content, .. } => {
                for (part_index, part) in content.iter_mut().enumerate() {
                    if let ContentItem::InputImage { image, detail } = part {
                        let text = placeholder(image);
                        if keep_candidate {
                            candidates.push(Candidate {
                                item_index,
                                part_index,
                                image: take_image(image),
                                detail: *detail,
                                revised_prompt: None,
                            });
                        }
                        *part = ContentItem::InputText { text };
                    }
                }
            }
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                if let Some(parts) = output.content_items_mut() {
                    for (part_index, part) in parts.iter_mut().enumerate() {
                        if let FunctionCallOutputContentItem::InputImage { image, detail } = part {
                            let text = placeholder(image);
                            if keep_candidate {
                                candidates.push(Candidate {
                                    item_index,
                                    part_index,
                                    image: take_image(image),
                                    detail: *detail,
                                    revised_prompt: None,
                                });
                            }
                            *part = FunctionCallOutputContentItem::InputText { text };
                        }
                    }
                }
            }
            ResponseItem::ImageGenerationCall {
                result,
                revised_prompt,
                ..
            } if !result.is_empty() => {
                let image = ImageReference::Inline {
                    image_url: format!("data:image/png;base64,{}", std::mem::take(result)),
                };
                let text = placeholder(&image);
                if keep_candidate {
                    candidates.push(Candidate {
                        item_index,
                        part_index: 0,
                        image,
                        detail: None,
                        revised_prompt: revised_prompt.clone(),
                    });
                }
                append_generation_note(revised_prompt, &text);
            }
            _ => {}
        }
    }
    candidates
}

fn fill_budget(
    request: &mut ResponsesApiRequest,
    budget: RequestImageBudget,
    candidates: Vec<Candidate>,
) -> Result<()> {
    let mut body_bytes = json_bytes(request)?;
    let mut inline_bytes = 0;
    let mut image_count = 0;
    for candidate in candidates.into_iter().rev() {
        if image_count == MAX_IMAGES {
            break;
        }
        let Some((image, note)) = normalize(&candidate.image) else {
            continue;
        };
        let image_bytes = inline_size(&image);
        if image_bytes > budget.inline_bytes - inline_bytes {
            continue;
        }
        // Both message and tool input text have the same wire shape. The
        // inserted list item also adds one comma to the serialized request.
        let note_bytes = match &note {
            Some(text) => json_bytes(&ContentItem::InputText { text: text.clone() })? + 1,
            None => 0,
        };
        let (old_bytes, new_bytes, part) = match &request.input[candidate.item_index] {
            ResponseItem::Message { content, .. } => {
                let value = ContentItem::InputImage {
                    image,
                    detail: candidate.detail,
                };
                (
                    json_bytes(&content[candidate.part_index])?,
                    json_bytes(&value)? + note_bytes,
                    ImagePart::Message(value),
                )
            }
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                let value = FunctionCallOutputContentItem::InputImage {
                    image,
                    detail: candidate.detail,
                };
                let parts = output
                    .content_items()
                    .expect("image candidate is in structured output");
                (
                    json_bytes(&parts[candidate.part_index])?,
                    json_bytes(&value)? + note_bytes,
                    ImagePart::Tool(value),
                )
            }
            item @ ResponseItem::ImageGenerationCall { .. } => {
                let ImageReference::Inline { image_url } = image else {
                    unreachable!("generated image results are inline");
                };
                let (_, data) = data_payload(&image_url).expect("generated images contain base64");
                let mut value = item.clone();
                let ResponseItem::ImageGenerationCall {
                    result,
                    revised_prompt,
                    ..
                } = &mut value
                else {
                    unreachable!("generated image candidate identifies a generation result");
                };
                *result = data.to_string();
                *revised_prompt = candidate.revised_prompt.clone();
                if let Some(text) = &note {
                    append_generation_note(revised_prompt, text);
                }
                (
                    json_bytes(item)?,
                    json_bytes(&value)?,
                    ImagePart::Generation(Box::new(value)),
                )
            }
            _ => unreachable!("image candidate identifies its original item"),
        };
        let next_body_bytes = body_bytes - old_bytes + new_bytes;
        if next_body_bytes > budget.body_bytes && new_bytes >= old_bytes {
            continue;
        }
        candidate.replace(request, part, note);
        body_bytes = next_body_bytes;
        inline_bytes += image_bytes;
        image_count += 1;
    }
    if body_bytes > budget.body_bytes {
        return Err(too_large(None));
    }
    Ok(())
}

fn append_generation_note(revised_prompt: &mut Option<String>, note: &str) {
    let prompt = revised_prompt.get_or_insert_with(String::new);
    if !prompt.is_empty() {
        prompt.push('\n');
    }
    prompt.push_str(note);
}

fn take_image(image: &mut ImageReference) -> ImageReference {
    std::mem::replace(
        image,
        ImageReference::Inline {
            image_url: String::new(),
        },
    )
}

fn data_payload(url: &str) -> Option<(&str, &str)> {
    let (kind, data) = url.strip_prefix("data:")?.split_once(',')?;
    Some((kind.strip_suffix(";base64")?, data))
}

fn inline_size(image: &ImageReference) -> u64 {
    match image {
        ImageReference::Inline { image_url } => {
            data_payload(image_url).map_or(0, |(_, data)| data.len() as u64)
        }
        _ => 0,
    }
}

fn placeholder(image: &ImageReference) -> String {
    let id = match image {
        ImageReference::File { file_id } => file_id.clone(),
        ImageReference::Saved { saved_image } => format!("sha256:{}", saved_image.sha256),
        ImageReference::Inline { image_url } => {
            let digest = data_payload(image_url)
                .and_then(|(_, data)| STANDARD.decode(data).ok())
                .map_or_else(|| Sha256::digest(image_url.as_bytes()), Sha256::digest);
            format!("sha256:{digest:x}")
        }
    };
    format!("[Image omitted. Attachment ID: {id}]")
}

fn normalize(image: &ImageReference) -> Option<NormalizedImage> {
    let ImageReference::Inline { image_url } = image else {
        return Some((image.clone(), None));
    };
    if !image_url.starts_with("data:") {
        return Some((image.clone(), None));
    }
    // The declared format also affects whether an existing encoding can pass through.
    let key = Sha256::digest(image_url.as_bytes()).into();
    if let Some(result) = IMAGE_CACHE.lock().ok().and_then(|mut cache| cache.get(key)) {
        return result;
    }
    let result = normalize_data_url(image, image_url);
    if let Ok(mut cache) = IMAGE_CACHE.lock() {
        cache.insert(key, result.clone());
    }
    result
}

fn normalize_data_url(image: &ImageReference, image_url: &str) -> Option<NormalizedImage> {
    let (kind, data) = data_payload(image_url)?;
    let bytes = STANDARD.decode(data).ok()?;
    let mut reader = ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .ok()?;
    let format = reader.format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(256 * MIB);
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    reader.limits(limits);
    let pixels = reader.decode().ok()?;
    let original_size = (pixels.width(), pixels.height());
    if original_size.0.max(original_size.1) <= MAX_IMAGE_EDGE
        && bytes.len() <= MAX_IMAGE_BYTES
        && matches!(
            (kind, format),
            ("image/jpeg", ImageFormat::Jpeg) | ("image/webp", ImageFormat::WebP)
        )
    {
        return Some((image.clone(), None));
    }
    let first_frame_only = match format {
        ImageFormat::Gif => true,
        ImageFormat::Png => PngDecoder::new(std::io::Cursor::new(&bytes))
            .ok()
            .and_then(|decoder| decoder.is_apng().ok())
            .unwrap_or(false),
        ImageFormat::WebP => WebPDecoder::new(std::io::Cursor::new(&bytes))
            .is_ok_and(|decoder| decoder.has_animation()),
        _ => false,
    };
    let resized = (original_size.0.max(original_size.1) > MAX_IMAGE_EDGE)
        .then(|| pixels.resize(MAX_IMAGE_EDGE, MAX_IMAGE_EDGE, FilterType::Lanczos3));
    let prepared = resized.as_ref().unwrap_or(&pixels);
    let (kind, bytes, sent_size) = encode(prepared, format)?;
    let mut note = format!(
        "Original image size: {} × {} px. Sent image size: {} × {} px.",
        original_size.0, original_size.1, sent_size.0, sent_size.1
    );
    if first_frame_only {
        note.push_str(" Only the first frame is sent.");
    }
    Some((inline(kind, &bytes), Some(note)))
}

fn encode(
    pixels: &DynamicImage,
    format: ImageFormat,
) -> Option<(&'static str, Vec<u8>, (u32, u32))> {
    let mut encoded = Vec::new();
    if let Some(mut rgba) = pixels
        .color()
        .has_alpha()
        .then(|| pixels.to_rgba8())
        .filter(|rgba| rgba.pixels().any(|pixel| pixel[3] != u8::MAX))
    {
        loop {
            encoded.clear();
            WebPEncoder::new_lossless(&mut encoded)
                .encode(
                    &rgba,
                    rgba.width(),
                    rgba.height(),
                    image::ExtendedColorType::Rgba8,
                )
                .ok()?;
            if encoded.len() <= MAX_IMAGE_BYTES {
                return Some(("image/webp", encoded, rgba.dimensions()));
            }
            let edge = rgba.width().max(rgba.height()) * 4 / 5;
            rgba = DynamicImage::ImageRgba8(rgba)
                .resize(edge, edge, FilterType::Lanczos3)
                .into_rgba8();
        }
    }
    let rgb = pixels.to_rgb8();
    // A lossless encoding keeps sharp text in PNG screenshots when it fits.
    if matches!(format, ImageFormat::Png | ImageFormat::Gif)
        && WebPEncoder::new_lossless(&mut encoded)
            .encode(
                &rgb,
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )
            .is_ok()
        && encoded.len() <= MAX_IMAGE_BYTES
    {
        return Some(("image/webp", encoded, rgb.dimensions()));
    }
    for quality in [92, 82, 68] {
        encoded.clear();
        JpegEncoder::new_with_quality(&mut encoded, quality)
            .encode(
                &rgb,
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )
            .ok()?;
        if encoded.len() <= MAX_IMAGE_BYTES {
            return Some(("image/jpeg", encoded, rgb.dimensions()));
        }
    }
    None
}

fn inline(kind: &str, bytes: &[u8]) -> ImageReference {
    ImageReference::Inline {
        image_url: codex_utils_image::data_url_from_bytes(kind, bytes),
    }
}

fn json_bytes(value: &impl Serialize) -> Result<u64> {
    #[derive(Default)]
    struct Counter(u64);

    impl Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len() as u64;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut counter = Counter::default();
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

use super::*;
use codex_protocol::models::FunctionCallOutputPayload;
use image::DynamicImage;
use image::ImageFormat;

fn message(content: Vec<ContentItem>) -> ResponseItem {
    ResponseItem::Message {
        content,
        role: "user".into(),
        id: None,
        status: None,
        phase: None,
        encrypted_content: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

fn request(input: Vec<ResponseItem>) -> ResponsesApiRequest {
    ResponsesApiRequest {
        model: "test-model".into(),
        stream: true,
        service_tier: None,
        instructions: None,
        input,
        tools: None,
        tool_choice: "auto".into(),
        parallel_tool_calls: true,
        reasoning: None,
        store: false,
        stream_options: None,
        include: Vec::new(),
        prompt_cache_key: None,
        prompt_cache_options: None,
        text: None,
        client_metadata: None,
        access_programs: None,
        request_country: Default::default(),
    }
}

fn png_image() -> ImageReference {
    let mut output = std::io::Cursor::new(Vec::new());
    DynamicImage::new_rgb8(1550, 30)
        .write_to(&mut output, ImageFormat::Png)
        .unwrap();
    inline("image/png", &output.into_inner())
}

fn file_part(id: &str) -> ContentItem {
    ContentItem::InputImage {
        image: ImageReference::File { file_id: id.into() },
        detail: None,
    }
}

#[test]
fn normal_http_without_budget_preserves_images_and_retries_with_current_turn_only() {
    let old_tool = FunctionCallOutputPayload::from_content_items(vec![
        FunctionCallOutputContentItem::InputImage {
            image: ImageReference::File {
                file_id: "file-old-tool".into(),
            },
            detail: None,
        },
    ]);
    let mut request = request(vec![
        message(vec![file_part("file-old")]),
        ResponseItem::FunctionCallOutput {
            id: None,
            namespace: None,
            name: None,
            call_id: Some("call-old".into()),
            output: old_tool,
            internal_chat_message_metadata_passthrough: None,
        },
        message(vec![file_part("file-current")]),
    ]);
    let original = serde_json::to_value(&request).unwrap();
    prepare(&mut request, None, false).unwrap();
    assert_eq!(serde_json::to_value(&request).unwrap(), original);
    assert!(has_older_images(&request.input));

    prepare(&mut request, None, true).unwrap();
    let retried = serde_json::to_value(&request).unwrap();
    assert_eq!(
        retried["input"][0]["content"][0]["text"],
        "[Image omitted. Attachment ID: file-old]"
    );
    assert_eq!(
        retried["input"][1]["output"][0]["text"],
        "[Image omitted. Attachment ID: file-old-tool]"
    );
    assert_eq!(retried["input"][2], original["input"][2]);
    assert!(!has_older_images(&request.input));
}

#[test]
fn official_openai_request_bytes_and_detail_are_unchanged() {
    let provider = ModelProviderInfo::create_openai_provider(None);
    let mut request = request(vec![message(vec![ContentItem::InputImage {
        image: png_image(),
        detail: Some(ImageDetail::High),
    }])]);
    request.prompt_cache_key = Some("official-route-test".into());
    let original_bytes = serde_json::to_vec(&request).unwrap();
    let original_ws =
        serde_json::to_vec(&codex_api::ResponseCreateWsRequest::from(&request)).unwrap();
    let budget = RequestImageBudget::for_provider(&provider);
    assert!(budget.is_none());
    prepare(&mut request, budget, false).unwrap();
    assert_eq!(serde_json::to_vec(&request).unwrap(), original_bytes);
    assert_eq!(
        serde_json::to_vec(&codex_api::ResponseCreateWsRequest::from(&request)).unwrap(),
        original_ws,
    );
}

#[test]
fn image_budgets_require_capabilities_at_any_endpoint() {
    let mut provider = ModelProviderInfo::create_openai_provider(None);
    provider.base_url = Some("https://api.deepseek.com/".into());
    provider.capabilities = None;
    assert!(RequestImageBudget::for_provider(&provider).is_none());
    provider.base_url = Some("http://127.0.0.1:9/".into());
    provider.capabilities = Some(codex_model_provider_info::ModelProviderCapabilities {
        request_body_max_bytes: Some(48 * MIB),
        inline_image_max_bytes: Some(20 * MIB),
        ..Default::default()
    });
    let budget = RequestImageBudget::for_provider(&provider).unwrap();
    assert_eq!(budget.body_bytes, 48 * MIB);
    assert_eq!(budget.inline_bytes, 20 * MIB);
}

#[test]
fn format_only_conversion_writes_dimensions_and_reuses_the_result() {
    let mut png = std::io::Cursor::new(Vec::new());
    let pixels = image::RgbaImage::from_pixel(400, 120, image::Rgba([18, 32, 64, 255]));
    DynamicImage::ImageRgba8(pixels)
        .write_to(&mut png, ImageFormat::Png)
        .unwrap();
    let source = inline("image/png", png.get_ref());
    let (encoded, note) = normalize(&source).unwrap();
    let ImageReference::Inline { image_url } = &encoded else {
        panic!("expected inline output");
    };
    assert!(image_url.starts_with("data:image/webp;"));
    assert_eq!(
        note.as_deref(),
        Some("Original image size: 400 × 120 px. Sent image size: 400 × 120 px.")
    );
    let ImageReference::Inline { image_url } = source else {
        panic!("expected inline source");
    };
    let key = Sha256::digest(image_url.as_bytes()).into();
    assert_eq!(
        IMAGE_CACHE.lock().unwrap().get(key),
        Some(Some((encoded, note)))
    );
}

#[test]
fn prefers_recent_images_and_fits_serialized_and_inline_budgets() {
    let image = png_image();
    let (normalized, note) = normalize(&image).unwrap();
    assert_eq!(
        normalize(&image).unwrap(),
        (normalized.clone(), note.clone())
    );
    let ImageReference::Inline { image_url } = normalized else {
        panic!("expected an inline image");
    };
    let (mime, data) = data_payload(&image_url).unwrap();
    let bytes = STANDARD.decode(data).unwrap();
    assert_eq!(mime, "image/webp");
    let decoded = image::load_from_memory(&bytes).unwrap();
    assert_eq!(decoded.width().max(decoded.height()), MAX_IMAGE_EDGE);
    assert!(bytes.len() <= MAX_IMAGE_BYTES);

    let mut input = (0..14)
        .map(|index| message(vec![file_part(&format!("file-{index:02}"))]))
        .collect::<Vec<_>>();
    input.push(message(vec![ContentItem::InputImage {
        image,
        detail: None,
    }]));
    let mut request = request(input);
    let budget = RequestImageBudget {
        body_bytes: 65_536,
        inline_bytes: data.len() as u64,
    };
    prepare(&mut request, Some(budget), false).unwrap();
    let body = serde_json::to_value(&request).unwrap();
    assert!(json_bytes(&request).unwrap() <= budget.body_bytes);
    let parts = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|item| item["content"].as_array().unwrap());
    assert_eq!(
        parts
            .clone()
            .filter(|part| part["type"] == "input_image")
            .count(),
        12
    );
    assert_eq!(
        body["input"][2]["content"][0]["text"],
        "[Image omitted. Attachment ID: file-02]"
    );
    assert_eq!(body["input"][3]["content"][0]["file_id"], "file-03");
    assert_eq!(body["input"][14]["content"][0]["text"], note.unwrap());
    assert_eq!(body["input"][14]["content"][1]["image_url"], image_url);

    omit_compaction_images(&mut request.input);
    let text_body = json_bytes(&request).unwrap();
    let too_small = RequestImageBudget {
        body_bytes: text_body - 1,
        ..budget
    };
    let err = prepare(&mut request, Some(too_small), false).unwrap_err();
    assert_eq!(err.http_status_code_value(), Some(413));
    assert!(err.retry_delay(1).is_none());
    assert!(err.to_string().contains("Compact the conversation"));
}

#[test]
fn animated_transparent_input_sends_the_first_frame_as_webp_with_dimensions() {
    use image::Delay;
    use image::Frame;
    use image::Rgba;
    use image::RgbaImage;
    use image::codecs::gif::GifEncoder;

    let mut gif = Vec::new();
    {
        let mut encoder = GifEncoder::new(&mut gif);
        for color in [Rgba([5, 10, 15, 0]), Rgba([50, 100, 150, 255])] {
            encoder
                .encode_frame(Frame::from_parts(
                    RgbaImage::from_pixel(1400, 720, color),
                    0,
                    0,
                    Delay::from_numer_denom_ms(100, 1),
                ))
                .unwrap();
        }
    }
    let (image, note) = normalize(&inline("image/gif", &gif)).unwrap();
    let ImageReference::Inline { image_url } = image else {
        panic!("expected an inline image");
    };
    let (mime, data) = data_payload(&image_url).unwrap();
    let bytes = STANDARD.decode(data).unwrap();
    let webp = image::load_from_memory(&bytes).unwrap().to_rgba8();
    assert_eq!(mime, "image/webp");
    assert!(bytes.len() <= MAX_IMAGE_BYTES);
    assert_eq!(webp.width(), 1300);
    assert_eq!(webp.get_pixel(0, 0).0[3], 0);
    let note = note.unwrap();
    assert!(note.contains("Original image size: 1400 × 720 px."));
    assert!(note.contains("Sent image size: 1300 ×"));
    assert!(note.contains("Only the first frame is sent."));
}

#[test]
fn produces_stable_attachment_ids_for_compaction_before_hydration() {
    let mut request = request(vec![message(vec![file_part("file-id")])]);
    omit_compaction_images(&mut request.input);
    let body = serde_json::to_value(request).unwrap();
    assert_eq!(
        body["input"][0]["content"][0]["text"],
        "[Image omitted. Attachment ID: file-id]"
    );
    assert!(body["input"][0]["content"][0].get("file_id").is_none());
}

#[test]
fn generated_image_results_share_the_budget_and_leave_only_text_in_compaction() {
    let ImageReference::Inline { image_url } = png_image() else {
        panic!("expected inline PNG");
    };
    let (_, data) = data_payload(&image_url).unwrap();
    let original = ResponseItem::ImageGenerationCall {
        encrypted_content: None,
        id: None,
        status: "completed".to_string(),
        revised_prompt: Some("Draw a test image.".to_string()),
        result: data.to_string(),
        internal_chat_message_metadata_passthrough: None,
    };
    let mut request = request(vec![
        original.clone(),
        message(vec![ContentItem::InputText {
            text: "Next turn".to_string(),
        }]),
    ]);
    assert!(has_older_images(&request.input));
    prepare(
        &mut request,
        Some(RequestImageBudget {
            body_bytes: 1024 * 1024,
            inline_bytes: 1024 * 1024,
        }),
        false,
    )
    .unwrap();
    let generated = serde_json::to_value(&request.input[0]).unwrap();
    let bytes = STANDARD
        .decode(generated["result"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        image::load_from_memory(&bytes).unwrap().width(),
        MAX_IMAGE_EDGE
    );
    assert!(
        generated["revised_prompt"]
            .as_str()
            .unwrap()
            .starts_with("Draw a test image.\nOriginal image size: ")
    );

    for compaction in [false, true] {
        request.input[0] = original.clone();
        if compaction {
            omit_compaction_images(&mut request.input);
        } else {
            prepare(&mut request, None, true).unwrap();
        }
        let generated = serde_json::to_value(&request.input[0]).unwrap();
        assert_eq!(generated["result"], "");
        assert!(
            generated["revised_prompt"]
                .as_str()
                .unwrap()
                .starts_with("Draw a test image.\n[Image omitted. Attachment ID: sha256:")
        );
    }
}

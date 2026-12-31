//! Local opt-in measurements of the encoded Responses request prefix.
use std::time::Instant;

use codex_login::AuthOwner;
use codex_model_provider::ResponsesConnectionKey;
use codex_protocol::protocol::TokenUsage;
use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::Digest;
use sha2::Sha256;

const LIMIT: usize = 4096;

#[derive(Deserialize)]
struct Wire<'a> {
    #[serde(borrow)]
    model: &'a RawValue,
    #[serde(borrow)]
    instructions: Option<&'a RawValue>,
    #[serde(borrow)]
    tools: Option<&'a RawValue>,
    #[serde(borrow)]
    input: Option<Vec<&'a RawValue>>,
    #[serde(borrow)]
    previous_response_id: Option<&'a RawValue>,
}

struct Shape {
    tools: sha2::digest::Output<Sha256>,
    system: sha2::digest::Output<Sha256>,
    tool_bytes: usize,
    items: Vec<([u8; 32], usize)>,
}

pub(crate) struct Previous {
    route: ResponsesConnectionKey,
    owner: Option<AuthOwner>,
    model: [u8; 32],
    started: Instant,
    full: Option<Shape>,
}

pub(crate) struct RequestId(uuid::Uuid);

fn bytes(raw: Option<&RawValue>) -> &[u8] {
    raw.map_or(b"null", |value| value.get().as_bytes())
}

fn hash(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub(crate) fn observe(
    previous: &std::sync::Mutex<Option<Previous>>,
    route: ResponsesConnectionKey,
    owner: Option<AuthOwner>,
    transport: &'static str,
    wire: &[u8],
) -> Option<RequestId> {
    if !std::env::var_os("CUTEX_REQUEST_FINGERPRINTS").is_some_and(|flag| flag == "1") {
        return None;
    }
    let started = Instant::now();
    let wire: Wire<'_> = serde_json::from_slice(wire).ok()?;
    let model = hash(bytes(Some(wire.model)));
    let tools = bytes(wire.tools);
    let system = bytes(wire.instructions);
    let tools_hash = Sha256::digest(tools);
    let system_hash = Sha256::digest(system);
    let delta = wire.previous_response_id.is_some();
    let input = wire.input.unwrap_or_default();
    let mut rolling = Sha256::new();
    let mut item_offset = tools.len() + system.len();
    let mut items = Vec::with_capacity(input.len().min(LIMIT));
    for item in &input {
        let encoded = bytes(Some(item));
        rolling.update((encoded.len() as u64).to_be_bytes());
        rolling.update(encoded);
        if items.len() < LIMIT {
            items.push((hash(encoded), item_offset));
        }
        item_offset += encoded.len();
    }
    let mut previous = previous.lock().unwrap_or_else(|error| error.into_inner());
    let same_route = previous.as_ref().filter(|previous| {
        previous.route == route && previous.owner == owner && previous.model == model
    });
    let idle_gap_ms = same_route.and_then(|previous| {
        started
            .checked_duration_since(previous.started)
            .map(|gap| gap.as_millis() as u64)
    });
    let mut first_field = None;
    let mut first_index = None;
    let mut first_offset = None;
    if let Some(old) = same_route.and_then(|previous| previous.full.as_ref()) {
        if old.tools != tools_hash {
            first_field = Some("tools");
            first_offset = Some(0);
        } else if old.system != system_hash {
            first_field = Some("instructions");
            first_offset = Some(old.tool_bytes);
        } else if !delta {
            for index in 0..items.len().max(old.items.len()) {
                let old_item = old.items.get(index);
                let current_item = items.get(index);
                if old_item.map(|(hash, _)| hash) != current_item.map(|(hash, _)| hash) {
                    first_field = Some("input");
                    first_index = Some(index);
                    first_offset = current_item.or(old_item).map(|(_, offset)| *offset);
                    break;
                }
            }
        }
    }
    let id = RequestId(uuid::Uuid::new_v4());
    tracing::info!(
        target: "cutex_request_fingerprint",
        request = %id.0,
        transport,
        scope = if delta { "responses_delta" } else { "responses_full" },
        tools_sha256 = %format_args!("{tools_hash:x}"),
        system_sha256 = %format_args!("{system_hash:x}"),
        messages_rolling_sha256 = %format_args!("{:x}", rolling.finalize()),
        input_items = input.len(),
        first_diff_field = first_field,
        first_diff_index = first_index,
        first_diff_offset = first_offset,
        offset_unit = "prefix_section_bytes",
        cache_breakpoints = "implicit_unreported",
        idle_gap_ms,
        "model request fingerprint"
    );
    let full = if delta {
        // Resumed wire deltas do not carry their previous input. Keep the last
        // observed full request on this route for the next full comparison.
        if same_route.is_some() {
            previous.take().and_then(|previous| previous.full)
        } else {
            None
        }
    } else {
        Some(Shape {
            tools: tools_hash,
            system: system_hash,
            tool_bytes: tools.len(),
            items,
        })
    };
    *previous = Some(Previous {
        route,
        owner,
        model,
        started,
        full,
    });
    Some(id)
}

impl RequestId {
    pub(crate) fn completed(&self, usage: Option<&TokenUsage>) {
        tracing::info!(
            target: "cutex_request_fingerprint",
            request = %self.0,
            input = usage.map(|usage| usage.input_tokens),
            cache_read = usage.map(|usage| usage.cached_input_tokens),
            cache_write = usage.map(|usage| usage.cache_write_input_tokens),
            output = usage.map(|usage| usage.output_tokens),
            "model request usage"
        );
    }
}

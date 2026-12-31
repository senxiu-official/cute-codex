//! Replaces only base instructions from known older Cutex model catalogs.

use std::io;
use std::path::Path;
use std::path::PathBuf;

use codex_login::CodexAuth;
use codex_protocol::ThreadId;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::BaseInstructionsProvenance;
use codex_protocol::openai_models::ModelInfo;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use crate::config::Config;

// Exact LF and CRLF versions of the Codex 0.154.0 prompt and old DeepSeek
// preset distributed by Cutex. The replacements are the corresponding two
// catalog prompts from Cutex commit 9db0aa338001e813b57885cc798aeb0c9baf2266.
const LEGACY_TEMPLATE_HASHES: &[&str] = &[
    "ac8ae107a0d72fe3476b430afb161ea4e67da2e446d778aefc44828160559807",
    "2ed1c769d32e1edd63a3b8262e28fe2e4778d5854014ec24b6780a36eaadc797",
    "cbefa6b0bede0e332d957fca70ccacf9f12f4c0ecdf81b819e5cbe1a3b16e265",
    "87a3725146eea831c906c0c5e240fc757a6d7ac66688ac8ebaf5f7071a2ec76e",
];
const NEUTRAL_TEMPLATE_HASHES: &[&str] = &[
    "33979960643944f8ff4ccd2bba07317cba23a9417af8142675b22b3fb3db9e44",
    "988c2a4c5f8c194aef666a7262f0f29cda1b8f71e27f1771f51524b9337583f6",
    "7f4cab5b55c99ea21f0b4c6ca4896455cb636c1a8d252c2009020bd80f81f348",
    "9b0040fa4160aee969e588f19f0ebef0b9e0a23ca5023ef50454e3c089101d0a",
];

/// Only the two distributed line-ending variants of the 0.154 Codex default.
pub(super) fn is_legacy_codex_template(text: &str) -> bool {
    LEGACY_TEMPLATE_HASHES[..2].contains(&digest(text).as_str())
}

#[derive(Deserialize, Serialize)]
struct SavedReplacement {
    legacy_sha256: String,
    instructions: BaseInstructions,
}

fn record_path(home: &Path, thread_id: ThreadId) -> PathBuf {
    // Keep this outside sessions/, which is scanned by older runtime releases.
    home.join("neutral-base-instructions")
        .join(format!("{thread_id}.json"))
}

/// Read only a replacement tied to the current thread and its original saved bytes.
pub(super) async fn load(
    home: &Path,
    thread_id: ThreadId,
    original: &BaseInstructions,
) -> Option<BaseInstructions> {
    if matches!(
        original.provenance,
        Some(BaseInstructionsProvenance::Custom)
    ) {
        return None;
    }
    let legacy_sha256 = digest(&original.text);
    if !LEGACY_TEMPLATE_HASHES.contains(&legacy_sha256.as_str()) {
        return None;
    }
    let bytes = match tokio::fs::read(record_path(home, thread_id)).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(%thread_id, %error, "failed to read saved neutral base instructions");
            return None;
        }
    };
    let stored: SavedReplacement = match serde_json::from_slice(&bytes) {
        Ok(stored) => stored,
        Err(error) => {
            tracing::warn!(%thread_id, %error, "invalid saved neutral base instructions");
            return None;
        }
    };
    (stored.legacy_sha256 == legacy_sha256
        && matches!(
            stored.instructions.provenance,
            Some(BaseInstructionsProvenance::Model { .. })
        )
        && known_transition(&legacy_sha256, &digest(&stored.instructions.text)))
    .then_some(stored.instructions)
}

/// Called after acquiring the resumed local thread's writer.
pub(super) async fn persist(
    home: &Path,
    thread_id: ThreadId,
    original: &BaseInstructions,
    instructions: BaseInstructions,
) -> anyhow::Result<BaseInstructions> {
    let path = record_path(home, thread_id);
    let stored = SavedReplacement {
        legacy_sha256: digest(&original.text),
        instructions,
    };
    let body = serde_json::to_string(&stored)?;
    tokio::task::spawn_blocking(move || codex_utils_path::write_atomically(&path, &body)).await??;
    Ok(stored.instructions)
}

pub(super) fn replacement(
    config: &Config,
    auth: Option<&CodexAuth>,
    model: &ModelInfo,
    current_text: &str,
    provenance: Option<&BaseInstructionsProvenance>,
) -> Option<BaseInstructions> {
    if config.model_catalog.is_none()
        || matches!(provenance, Some(BaseInstructionsProvenance::Custom))
        || matches!(
            auth,
            Some(CodexAuth::Chatgpt(_) | CodexAuth::ChatgptAuthTokens(_))
        )
        || is_openai(config, model.request_model())
    {
        return None;
    }
    let neutral = model
        .model_messages
        .as_ref()?
        .instructions_template
        .as_ref()?;
    known_transition(&digest(current_text), &digest(neutral)).then(|| BaseInstructions {
        text: neutral.to_string(),
        provenance: Some(BaseInstructionsProvenance::Model {
            model: model.slug.clone(),
        }),
    })
}

fn known_transition(old: &str, new: &str) -> bool {
    LEGACY_TEMPLATE_HASHES.contains(&old) && NEUTRAL_TEMPLATE_HASHES.contains(&new)
}

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn is_openai(config: &Config, model_id: &str) -> bool {
    let endpoint = config.model_provider.base_url.as_deref();
    (endpoint.is_none() && config.model_provider_id == "openai")
        || endpoint
            .and_then(|url| url::Url::parse(url).ok())
            .is_some_and(|url| url.scheme() == "https" && url.host_str() == Some("api.openai.com"))
        || openai_model_id(model_id)
}

fn openai_model_id(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    let slug = id.rsplit('/').next().unwrap_or(&id);
    id.starts_with("openai/")
        || slug.starts_with("gpt-")
        || slug.starts_with("chatgpt-")
        || slug.starts_with("codex-")
        || slug == "codex"
        || ["o1", "o3", "o4"].into_iter().any(|prefix| {
            slug == prefix
                || slug
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('-'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_exact_hashes_can_trigger_migration() {
        assert!(known_transition(
            LEGACY_TEMPLATE_HASHES[0],
            NEUTRAL_TEMPLATE_HASHES[0]
        ));
        assert!(known_transition(
            LEGACY_TEMPLATE_HASHES[2],
            NEUTRAL_TEMPLATE_HASHES[2]
        ));
        assert!(!known_transition(
            NEUTRAL_TEMPLATE_HASHES[0],
            NEUTRAL_TEMPLATE_HASHES[0]
        ));
        assert!(!known_transition(
            LEGACY_TEMPLATE_HASHES[0],
            LEGACY_TEMPLATE_HASHES[0]
        ));
        assert!(!known_transition(
            &digest("Owner prompt"),
            NEUTRAL_TEMPLATE_HASHES[0]
        ));
        assert!(!known_transition(
            LEGACY_TEMPLATE_HASHES[0],
            &digest("Unrecognized neutral prompt")
        ));
        assert_ne!(digest("original"), digest("original\n"));
    }

    #[test]
    fn model_names_match_the_cutex_catalog_classification() {
        for id in [
            "OpenAI/custom",
            "relay/gpt-5.5",
            "chatgpt-latest",
            "codex",
            "codex-mini",
            "o1",
            "relay/O3-mini",
            "o4-mini",
        ] {
            assert!(openai_model_id(id), "{id}");
        }
        for id in [
            "deepseek-v4-flash",
            "gpt5",
            "o10",
            "mistral/large",
            "codexish",
        ] {
            assert!(!openai_model_id(id), "{id}");
        }
    }
}

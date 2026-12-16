//! Read-only measurement of superseded service snapshots at history rebuilds.
use std::collections::BTreeMap;

use codex_login::AuthOwner;
use codex_protocol::external_input::{Delivery, Envelope, SourceKind};
use codex_protocol::models::{ContentItem, ResponseItem};
use codex_utils_output_truncation::approx_token_count;
use serde::Deserialize;

use crate::session::session::Session;

pub(crate) struct SamplingBoundaries {
    fork: bool,
    previous: Option<(String, Option<AuthOwner>, bool)>,
}

impl SamplingBoundaries {
    pub(crate) fn new(fork: bool) -> Self {
        Self {
            fork,
            previous: None,
        }
    }

    fn observe(
        &mut self,
        model: &str,
        account: Option<AuthOwner>,
        stable_identity: bool,
    ) -> Option<&'static str> {
        let previous = self
            .previous
            .replace((model.into(), account.clone(), stable_identity));
        if std::mem::take(&mut self.fork) {
            return Some("fork");
        }
        let (old_model, old_account, old_identity) = previous?;
        if old_model != model {
            Some("model_switch")
        } else if old_account.is_some() && account.is_some() && old_account != account {
            Some("account_switch")
        } else if !old_identity && stable_identity {
            Some("stable_identity_prefix_upgrade")
        } else {
            None
        }
    }
}

pub(crate) async fn measure_sampling(
    session: &Session,
    prompt: &crate::client_common::Prompt,
    model: &codex_protocol::openai_models::ModelInfo,
) {
    const STABLE_IDENTITY: &str =
        "Use the latest event from the Cutex service `cutex-agent-identity`";
    let stable_identity = prompt.base_instructions.text.contains(STABLE_IDENTITY)
        || prompt.input.iter().any(|item| {
            matches!(
                item,
                ResponseItem::Message { role, content, .. } if role == "developer"
                    && content.iter().any(|part| matches!(part, ContentItem::InputText { text }
                        if text.contains(STABLE_IDENTITY)))
            )
        });
    let boundary = session
        .context_shadow_boundaries
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .observe(
            model.request_model(),
            session.services.model_client.auth_owner(),
            stable_identity,
        );
    if let Some(boundary) = boundary {
        measure(
            session,
            &prompt.get_formatted_input_for_request(model),
            boundary,
        )
        .await;
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    kind: String,
    scope: String,
    objects: BTreeMap<String, u64>,
    protected: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuotaSnapshot {
    scope: String,
    objects: BTreeMap<String, u64>,
}

impl Snapshot {
    fn from_envelope(envelope: &Envelope) -> Option<Self> {
        let message = &envelope.message;
        let view = envelope.view.as_ref()?;
        if message.source.kind != SourceKind::Service
            || message.delivery != Delivery::Passive
            || message.images.is_some()
        {
            return None;
        }
        let snapshot = match (view.schema.as_str(), message.source.id.as_str(), message.event_type.as_str()) {
            ("cutex.state-snapshot.v1", "cutex-agendas", "project_agendas") => {
                let snapshot: Self = serde_json::from_value(view.data.clone()).ok()?;
                if snapshot.kind != "agenda" { return None; }
                snapshot
            }
            ("cutex.profileQuota.notice.v1", "cutex-profile-quota", "profile_quota_notice") => {
                let QuotaSnapshot { scope, objects } = serde_json::from_value(
                    view.data.get("shadowSnapshot")?.clone(),
                ).ok()?;
                Self { kind: "quota".into(), scope, objects, protected: true }
            }
            _ => return None,
        };
        (!snapshot.objects.is_empty() && !snapshot.scope.is_empty()).then_some(snapshot)
    }

    fn supersedes(&self, previous: &Self) -> bool {
        self.kind == previous.kind
            && self.scope == previous.scope
            && self.objects.len() == previous.objects.len()
            && previous.objects.iter().all(|(key, revision)| {
                self.objects
                    .get(key)
                    .is_some_and(|updated| updated >= revision)
            })
            && previous.objects.iter().any(|(key, revision)| {
                self.objects
                    .get(key)
                    .is_some_and(|updated| updated > revision)
            })
    }
}

struct VisibleSnapshot {
    index: usize,
    ordinal: u64,
    id: String,
    text_tokens: usize,
    data: Snapshot,
}

pub(crate) fn enabled() -> bool {
    std::env::var_os("CUTEX_CONTEXT_SHADOW").is_some_and(|flag| flag == "1")
}

pub(crate) async fn measure(session: &Session, input: &[ResponseItem], boundary: &'static str) {
    let state = session.external_input.lock().await;
    let Some(runtime) = state.as_ref() else {
        return;
    };
    let visible: Vec<_> = input
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            // The inbox owns provenance. A user message, an ordinary tool result,
            // or copied text shaped like an external event has no matching commit.
            let commit = &runtime.recovery.messages.get(item.id()?.as_str())?.commit;
            let envelope = &commit.envelope;
            let data = Snapshot::from_envelope(envelope)?;
            if envelope.owner_id != runtime.owner || &envelope.response_item().ok()? != item {
                return None;
            }
            Some(VisibleSnapshot {
                index,
                ordinal: commit.receipt.ordinal,
                id: envelope.message.id.clone(),
                text_tokens: approx_token_count(&envelope.message.text),
                data,
            })
        })
        .collect();
    drop(state);
    let mut count = 0;
    let mut delta = 0usize;
    let mut first = None;
    for (index, previous) in visible.iter().enumerate() {
        if previous.data.protected {
            continue;
        }
        let replacement = visible[index + 1..]
            .iter()
            .rev()
            .find(|next| next.ordinal > previous.ordinal && next.data.supersedes(&previous.data));
        if let Some(replacement) = replacement {
            let stub = format!(
                "Earlier {} snapshot {}. Current snapshot reference: {}.",
                previous.data.kind, previous.id, replacement.id
            );
            let saved = previous
                .text_tokens
                .saturating_sub(approx_token_count(&stub));
            if saved > 0 {
                count += 1;
                delta += saved;
                first.get_or_insert(previous.index);
            }
        }
    }
    let suffix_tokens_estimate = first.map(|index| {
        input[index..]
            .iter()
            .filter_map(|item| serde_json::to_string(item).ok())
            .map(|item| approx_token_count(&item))
            .sum::<usize>()
    });
    tracing::info!(
        target: "cutex_context_shadow",
        boundary,
        source = "formatted_request_input",
        token_estimator = "utf8_bytes",
        authenticated_snapshots = visible.len(),
        authenticated_quota_snapshots = visible.iter().filter(|snapshot| snapshot.data.kind == "quota").count(),
        protected_snapshots = visible.iter().filter(|snapshot| snapshot.data.protected).count(),
        projected_snapshots = count,
        net_tokens_estimate = delta,
        first_diff_index = first,
        suffix_tokens_estimate,
        "model context shadow measurement"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(scope: &str, rows: &[(&str, u64)]) -> Snapshot {
        Snapshot {
            kind: "agenda".into(),
            scope: scope.into(),
            protected: false,
            objects: rows
                .iter()
                .map(|(key, rev)| ((*key).into(), *rev))
                .collect(),
        }
    }

    #[test]
    fn only_strictly_newer_complete_same_scope_supersedes() {
        let original = snapshot("project", &[("a", 2), ("b", 3)]);
        assert!(snapshot("project", &[("a", 3), ("b", 3)]).supersedes(&original));
        assert!(!snapshot("project", &[("a", 3)]).supersedes(&original));
        assert!(!snapshot("project", &[("a", 3), ("b", 2)]).supersedes(&original));
        assert!(!snapshot("project", &[("a", 2), ("b", 3)]).supersedes(&original));
        assert!(!snapshot("other", &[("a", 3), ("b", 3)]).supersedes(&original));
    }

    #[test]
    fn quota_notice_keeps_ui_fields_and_only_measures_protected_metadata() {
        let mut envelope: Envelope = serde_json::from_value(serde_json::json!({
            "version": 2, "ownerId": "owner", "threadId": "thread", "runtimeGeneration": 1,
            "semanticSha256": "fixture",
            "message": {"id": "quota", "source": {"kind": "service", "id": "cutex-profile-quota"},
                "type": "profile_quota_notice", "delivery": "passive", "text": "Quota warning"},
            "view": {"schema": "cutex.profileQuota.notice.v1", "data": {"profile": "Test profile",
                "shadowSnapshot": {"scope": "pool", "objects": {"window": 42}}}}
        })).unwrap();
        let snapshot = Snapshot::from_envelope(&envelope).unwrap();
        assert!(snapshot.protected);
        assert_eq!(snapshot.objects["window"], 42);
        envelope.message.source.kind = SourceKind::Agent;
        assert!(Snapshot::from_envelope(&envelope).is_none());
        envelope.message.source.kind = SourceKind::Service;
        envelope.view.as_mut().unwrap().data = serde_json::json!({"profile": "Test profile"});
        assert!(Snapshot::from_envelope(&envelope).is_none());
    }

    #[test]
    fn ordinary_requests_do_not_create_sampling_boundaries() {
        let mut tracker = SamplingBoundaries::new(true);
        assert_eq!(tracker.observe("first", None, false), Some("fork"));
        assert_eq!(tracker.observe("first", None, false), None);
        assert_eq!(tracker.observe("second", None, false), Some("model_switch"));
        assert_eq!(
            tracker.observe("second", None, true),
            Some("stable_identity_prefix_upgrade")
        );
        assert_eq!(tracker.observe("second", None, true), None);
    }
}

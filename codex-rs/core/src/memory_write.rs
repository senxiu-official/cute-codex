//! Cutex's private, best-effort project memory journal. The host captures
//! the preimage on begin. Only execution deltas can attest to its contents.
use codex_apply_patch::AppliedPatchDelta;
use codex_apply_patch::AppliedPatchFileChange;
use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use codex_protocol::ThreadId;
use codex_utils_path_uri::PathUri;
use futures::future::BoxFuture;
use futures::future::join_all;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const RETRY: Duration = Duration::from_millis(250);
const MAX_WAIT: Duration = Duration::from_secs(130);

#[derive(Debug)]
pub(crate) struct RewindBusy;

type Request = dyn Fn(&'static str, Value) -> BoxFuture<'static, Option<Value>> + Send + Sync;

#[derive(Clone)]
pub struct MemoryWriter {
    directory: PathUri,
    pause_on_rewind: bool,
    disconnect: CancellationToken,
    request: Arc<Request>,
}

pub(crate) struct Pending {
    writer: Arc<MemoryWriter>,
    path: PathUri,
    params: Value,
    moved: bool,
}

impl MemoryWriter {
    pub fn new(
        directory: PathUri,
        pause_on_rewind: bool,
        disconnect: CancellationToken,
        request: impl Fn(&'static str, Value) -> BoxFuture<'static, Option<Value>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            directory,
            pause_on_rewind,
            disconnect,
            request: Arc::new(request),
        }
    }

    // Compare the encoded path first. No disk access, decoding, or allocations
    // for ordinary paths. Check the authority as well via PathUri equality.
    fn topic(&self, path: &PathUri) -> bool {
        let Some((parent, name)) = path.encoded_path().rsplit_once('/') else {
            return false;
        };
        let directory = self.directory.encoded_path().trim_end_matches('/');
        let same_directory = if cfg!(windows) {
            directory.eq_ignore_ascii_case(parent)
        } else {
            directory == parent
        };
        same_directory
            && !(cfg!(windows) && name.eq_ignore_ascii_case("MEMORY.md"))
            && name.len() <= 128
            && name.ends_with(".md")
            && name
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && name.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
            })
            && path.parent().as_ref() == Some(&self.directory)
    }

    pub(crate) async fn begin(
        self: Arc<Self>,
        action: &ApplyPatchAction,
        thread: ThreadId,
        turn_id: &str,
        call_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Pending>, RewindBusy> {
        let mut topics = HashMap::new();
        for (path, change) in action.changes() {
            let operation = match change {
                ApplyPatchFileChange::Add { .. } => ("create", false),
                ApplyPatchFileChange::Delete { .. } => ("delete", false),
                ApplyPatchFileChange::Update {
                    move_path: Some(dest),
                    ..
                } => {
                    if self.topic(dest) {
                        topics.insert(dest, ("create", true));
                    }
                    ("delete", true)
                }
                ApplyPatchFileChange::Update { .. } => ("update", false),
            };
            if self.topic(path) {
                topics
                    .entry(path)
                    .and_modify(|(_, moved)| *moved = true)
                    .or_insert(operation);
            }
        }
        if topics.is_empty() {
            return Ok(Vec::new());
        }
        let thread_id = thread.to_string();
        let replies = join_all(
            topics
                .into_iter()
                .map(|(path, op)| self.start(path, op, &thread_id, turn_id, call_id, cancel)),
        )
        .await;
        let blocked = replies.iter().any(Result::is_err) || cancel.is_cancelled();
        let pending = replies.into_iter().flatten().flatten().collect();
        if blocked {
            // No part of this patch may run. Close all admitted siblings.
            finish(pending, &AppliedPatchDelta::default(), true).await;
            return Err(RewindBusy);
        }
        Ok(pending)
    }

    // Keep legacy telemetry best effort. Once the host reports a rewind,
    // only an affirmative admission can release this particular write.
    async fn admit(
        &self,
        params: &Value,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, RewindBusy> {
        let deadline = Instant::now() + MAX_WAIT;
        let mut waiting = false;
        let mut rewind_seen = false;
        loop {
            let reply = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(RewindBusy),
                _ = self.disconnect.cancelled(), if waiting || self.pause_on_rewind => return Err(RewindBusy),
                _ = tokio::time::sleep_until(deadline) => return Err(RewindBusy),
                reply = async {
                    if waiting {
                        tokio::time::sleep(RETRY).await;
                    }
                    (self.request)("cutex/memory/write/begin", params.clone()).await
                } => reply,
            };
            if let Some(response) = reply {
                match (response["tracked"].as_bool(), response["reason"].as_str()) {
                    (Some(true), _) => {
                        if let Some(id) = response["writeId"].as_str().filter(|id| !id.is_empty()) {
                            return Ok(Some(id.to_owned()));
                        }
                    }
                    (Some(false), Some("memory_rewind_busy")) => {
                        rewind_seen = true;
                        waiting = true;
                        continue;
                    }
                    (Some(false), Some("busy")) if self.pause_on_rewind => {
                        waiting = true;
                        continue;
                    }
                    _ => {}
                }
            } else if self.pause_on_rewind && !rewind_seen {
                waiting = true;
                continue;
            }
            return if waiting { Err(RewindBusy) } else { Ok(None) };
        }
    }

    async fn start(
        self: &Arc<Self>,
        path: &PathUri,
        (op, moved): (&str, bool),
        thread: &str,
        turn: &str,
        call: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Pending>, RewindBusy> {
        let mut params = json!({
            "threadId":thread, "turnId":turn, "callId":call,
            "path":path.inferred_native_path_string(), "operation":op,
        });
        let Some(id) = self.admit(&params, cancel).await? else {
            return Ok(None);
        };
        params
            .as_object_mut()
            .ok_or(RewindBusy)?
            .remove("operation");
        params["writeId"] = json!(id);
        Ok(Some(Pending {
            writer: Arc::clone(self),
            path: path.clone(),
            params,
            moved,
        }))
    }
}

type Images<'a> = (Option<&'a str>, Option<&'a str>);

// Recover the exact bytes read and written by the executor, including the
// preimage of an Add that overwrote an existing file.
// Repeated touches are ambiguous and never promoted to verified.
fn images<'a>(delta: &'a AppliedPatchDelta, target: &PathUri) -> Option<Images<'a>> {
    let mut result = None;
    for item in delta.changes() {
        let source = &item.path == target;
        let pair = match &item.change {
            AppliedPatchFileChange::Add {
                content,
                overwritten_content,
            } if source => (overwritten_content.as_deref(), Some(content.as_str())),
            AppliedPatchFileChange::Delete { content } if source => (Some(content.as_str()), None),
            AppliedPatchFileChange::Update {
                move_path: None,
                old_content,
                new_content,
                ..
            } if source => (Some(old_content.as_str()), Some(new_content.as_str())),
            _ => continue,
        };
        if result.replace(pair).is_some() {
            return None;
        }
    }
    result
}

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

pub(crate) async fn finish(pending: Vec<Pending>, delta: &AppliedPatchDelta, failed: bool) {
    join_all(pending.into_iter().map(
        |Pending {
             writer,
             path,
             mut params,
             moved,
         }| async move {
            let (outcome, before, after) = match images(delta, &path) {
                None if failed && delta.is_empty() && delta.is_exact() => ("failed", None, None),
                // V1 cannot roll back a move atomically. Both ends stay candidates.
                _ if moved => ("unknown", None, None),
                Some((old, new)) if delta.is_exact() && !failed => {
                    ("verified", old.map(digest), new.map(digest))
                }
                None if failed && delta.is_exact() => ("failed", None, None),
                _ => ("unknown", None, None),
            };
            params["outcome"] = json!(outcome);
            params["beforeSha256"] = json!(before);
            params["afterSha256"] = json!(after);
            (writer.request)("cutex/memory/write/finish", params).await
        },
    ))
    .await;
}

#[cfg(test)]
mod tests;

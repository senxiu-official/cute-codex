//! The text context admitted at an explicit provider change.
//!
//! Work from the persisted, displayable turn projection. The original rollout
//! and provider continuation items are independent of this text projection.

use codex_app_server_protocol::CommandExecutionStatus;
use codex_app_server_protocol::ThreadHistoryBuilder;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput;
use codex_protocol::ThreadId;
use codex_protocol::models::{ContentItem, ResponseItem};
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_rollout::{ResponseItemEnvelope, RolloutItem};
use serde::Deserialize;
use std::path::Path;
use tokio::io::AsyncReadExt;
use uuid::Uuid;

const MAX_BOUNDARY_BYTES: u64 = 4096;
pub(crate) const MAX_CONTEXT_BYTES: usize = 1024 * 1024;
const LAUNCH_BOUNDARY: &str = "CUTEX_NATIVE_SAME_SERVICE_BOUNDARY";

/// The owning daemon writes this selection under the pinned private Native home
/// after it fences the source runtime. The file contains no transcript content.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Boundary {
    pub(crate) version: u32,
    pub(crate) boundary_id: Uuid,
    pub(crate) thread_id: ThreadId,
    pub(crate) target_provider: String,
    pub(crate) target_model: String,
    pub(crate) through_turn_id: Option<String>,
    pub(crate) source_rollout_items: usize,
    pub(crate) max_bytes: usize,
    #[serde(skip)]
    fresh: bool,
}

pub(crate) async fn load_boundary(
    home: &Path,
    thread_id: ThreadId,
) -> anyhow::Result<Option<Boundary>> {
    let launch = std::env::var(LAUNCH_BOUNDARY).ok();
    let launch_binding = parse_launch_boundary(launch.as_deref(), thread_id)?;
    let path = codex_core::same_service_boundary_path(home, thread_id);
    let stat = match tokio::fs::symlink_metadata(&path).await {
        Ok(stat) => stat,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && launch_binding.is_none() => {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        stat.is_file() && !stat.file_type().is_symlink(),
        "invalid same-service context boundary file"
    );
    let mut bytes = Vec::new();
    tokio::fs::File::open(path)
        .await?
        .take(MAX_BOUNDARY_BYTES + 1)
        .read_to_end(&mut bytes)
        .await?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_BOUNDARY_BYTES,
        "same-service boundary exceeds its storage limit"
    );
    let mut boundary: Boundary = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(
        boundary.version == 1 && boundary.thread_id == thread_id,
        "invalid same-service context boundary identity"
    );
    let Some((launch_id, fresh)) = launch_binding else {
        anyhow::bail!("same-service resume requires its matching daemon launch boundary");
    };
    anyhow::ensure!(
        launch_id == boundary.boundary_id,
        "same-service resume requires its matching daemon launch boundary"
    );
    boundary.fresh = fresh;
    anyhow::ensure!(
        (1..=MAX_CONTEXT_BYTES).contains(&boundary.max_bytes),
        "invalid same-service context budget"
    );
    Ok(Some(boundary))
}

fn parse_launch_boundary(
    value: Option<&str>,
    thread_id: ThreadId,
) -> anyhow::Result<Option<(Uuid, bool)>> {
    let Some(value) = value else { return Ok(None) };
    let (owner_thread, boundary_and_stage) = value
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("invalid same-service launch boundary"))?;
    if ThreadId::from_string(owner_thread)? != thread_id {
        return Ok(None);
    }
    let (boundary, stage) = boundary_and_stage
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("invalid same-service launch boundary stage"))?;
    let fresh = match stage {
        "fresh" => true,
        "established" => false,
        _ => anyhow::bail!("invalid same-service launch boundary stage"),
    };
    Ok(Some((Uuid::parse_str(boundary)?, fresh)))
}

/// Return the model-facing replay only. The app-server keeps the authentic
/// rollout for history APIs, account checks and other resume metadata.
pub(crate) fn verified_model_replay(
    home: &Path,
    mut boundary: Boundary,
    rollout: &[Option<RolloutItem>],
    history_mode: ThreadHistoryMode,
) -> anyhow::Result<Vec<RolloutItem>> {
    let accepted = codex_core::same_service_boundary_path(home, boundary.thread_id)
        .with_extension(format!("{}.accepted", boundary.boundary_id));
    let arrival_verified = match std::fs::symlink_metadata(&accepted) {
        Ok(stat) => {
            anyhow::ensure!(
                stat.is_file() && !stat.file_type().is_symlink() && stat.len() == 0,
                "invalid same-service arrival receipt"
            );
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    // An offline switch can settle before the target has ever held the writer.
    // Treat its first launch as fresh until the target verifies the prefix while
    // holding the writer. Later resumes can load target-owned turns after it.
    boundary.fresh |= !arrival_verified;
    let replay = model_replay(&boundary, rollout, history_mode)?;
    if !arrival_verified {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(accepted)?
            .sync_all()?;
    }
    Ok(replay)
}

fn model_replay(
    boundary: &Boundary,
    rollout: &[Option<RolloutItem>],
    history_mode: ThreadHistoryMode,
) -> anyhow::Result<Vec<RolloutItem>> {
    let (source, destination) = rollout
        .split_at_checked(boundary.source_rollout_items)
        .ok_or_else(|| {
            anyhow::anyhow!("same-service source history is shorter than its recorded boundary")
        })?;
    if boundary.fresh {
        anyhow::ensure!(
            !destination
                .iter()
                .flatten()
                .any(|item| matches!(item.event_msg(), Some(EventMsg::TurnStarted(_)))),
            "the source added a turn after the confirmed same-service boundary",
        );
    }
    let (turns, latest_completed) = source_turns(source.iter().flatten(), history_mode)?;
    let through = boundary.through_turn_id.as_deref();
    anyhow::ensure!(
        latest_completed.as_deref() == through,
        "same-service source history changed at its recorded boundary",
    );
    let context = project(&turns, through, boundary.max_bytes).map_err(anyhow::Error::msg)?;
    let messages = context.messages.into_iter().map(|message| {
            let (role, content) = match message.role {
                Role::User => ("user", ContentItem::InputText { text: message.text }),
                Role::Assistant => (
                    "assistant",
                    ContentItem::OutputText {
                        text: message.text,
                        annotations: None,
                        logprobs: None,
                    },
                ),
            };
            RolloutItem::ResponseItem(ResponseItemEnvelope::new(ResponseItem::Message {
                encrypted_content: None,
                id: None,
                status: None,
                role: role.into(),
                content: vec![content],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }))
        });
    let mut replay = Vec::new();
    replay.extend(
        rollout
            .first()
            .and_then(Option::as_ref)
            .filter(|item| matches!(item, RolloutItem::SessionMeta(_)))
            .cloned(),
    );
    replay.extend(messages);
    // Late callbacks from the source before the first destination turn have no
    // place in the destination's model context.
    replay.extend(
        destination
            .iter()
            .flatten()
            .skip_while(|item| !matches!(item.event_msg(), Some(EventMsg::TurnStarted(_))))
            .cloned(),
    );
    Ok(replay)
}

pub(crate) fn source_turns<'a>(
    source: impl Iterator<Item = &'a RolloutItem> + Clone,
    history_mode: ThreadHistoryMode,
) -> anyhow::Result<(Vec<Turn>, Option<String>)> {
    let mut builder = ThreadHistoryBuilder::new();
    for item in source.clone() {
        builder.handle_rollout_item_for_history_mode(item, history_mode);
    }
    let turns = builder.finish_checked()?;
    anyhow::ensure!(
        turns
            .iter()
            .all(|turn| turn.status != TurnStatus::InProgress),
        "same-service source history still contains an open turn",
    );
    let latest_completed = turns
        .iter()
        .rev()
        .find(|turn| turn.status == TurnStatus::Completed)
        .map(|turn| turn.id.clone());
    if let Some(through) = latest_completed.as_deref() {
        anyhow::ensure!(
            source.clone().any(|item| matches!(item.event_msg(), Some(EventMsg::TurnComplete(turn)) if turn.turn_id == through && turn.error.is_none())),
            "same-service source history has no successful terminal record for its boundary turn",
        );
    }
    Ok((turns, latest_completed))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Role {
    User,
    Assistant,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Message {
    pub(crate) role: Role,
    pub(crate) text: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct VisibleContext {
    pub(crate) messages: Vec<Message>,
    pub(crate) truncated: bool,
}

pub(crate) fn project(
    turns: &[Turn],
    through_turn_id: Option<&str>,
    max_bytes: usize,
) -> Result<VisibleContext, &'static str> {
    let Some(through_turn_id) = through_turn_id else {
        return if turns
            .iter()
            .all(|turn| matches!(turn.status, TurnStatus::Interrupted | TurnStatus::Failed))
        {
            Ok(VisibleContext {
                messages: Vec::new(),
                truncated: false,
            })
        } else {
            Err("expected an empty thread")
        };
    };
    let prefix = turns
        .iter()
        .position(|turn| turn.id == through_turn_id)
        .filter(|index| turns[*index].status == TurnStatus::Completed)
        .ok_or("switch boundary is not a completed turn")?;
    let mut remaining = max_bytes;
    let mut newest_first = Vec::new();
    let mut truncated = false;
    for turn in turns[..=prefix]
        .iter()
        .rev()
        .filter(|turn| turn.status == TurnStatus::Completed)
    {
        if turn.items_view != TurnItemsView::Full {
            return Err("switch requires complete persisted turn items");
        }
        let mut visible = Vec::new();
        let mut omitted_attachment = false;
        for item in &turn.items {
            match &item.payload {
                ThreadItemPayload::UserMessage { content, .. } => {
                    for input in content {
                        match input {
                            UserInput::Text { text, .. } => {
                                visible.push(Message {
                                    role: Role::User,
                                    text: text.clone(),
                                });
                            }
                            _ => omitted_attachment = true,
                        }
                    }
                }
                ThreadItemPayload::AgentMessage {
                    text,
                    moderation: None,
                    ..
                } => {
                    visible.push(Message {
                        role: Role::Assistant,
                        text: text.clone(),
                    });
                }
                ThreadItemPayload::CommandExecution {
                    status: CommandExecutionStatus::Completed | CommandExecutionStatus::Failed,
                    aggregated_output: Some(output),
                    ..
                } => {
                    visible.push(Message {
                        role: Role::Assistant,
                        text: format!("Historical command output (reference only):\n{output}"),
                    });
                }
                _ => {}
            }
        }
        visible.retain(|message| !message.text.is_empty());
        let size = visible.iter().fold(0usize, |total, message| {
            total.saturating_add(message.text.len())
        });
        if size > remaining {
            truncated = true;
            break;
        }
        remaining -= size;
        truncated |= omitted_attachment;
        newest_first.push(visible);
    }
    let messages = newest_first.into_iter().rev().flatten().collect();
    Ok(VisibleContext {
        messages,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn turn(id: &str, status: TurnStatus, items: Vec<serde_json::Value>) -> Turn {
        serde_json::from_value(json!({
            "id": id, "items": items, "itemsView": "full", "status": status,
        }))
        .unwrap()
    }

    #[test]
    fn replay_excludes_interrupted_source_turns_and_keeps_destination_turns() {
        fn item(value: serde_json::Value) -> Option<RolloutItem> {
            Some(RolloutItem::EventMsg(
                serde_json::from_value(value).unwrap(),
            ))
        }

        let rollout = vec![
            item(json!({"type":"task_started","turn_id":"old-interrupted"})),
            item(json!({"type":"turn_aborted","turn_id":"old-interrupted","reason":"interrupted"})),
            None,
            item(json!({"type":"task_started","turn_id":"destination"})),
        ];
        let boundary = Boundary {
            version: 1,
            boundary_id: Uuid::new_v4(),
            thread_id: ThreadId::new(),
            target_provider: "openai".into(),
            target_model: "test-model".into(),
            through_turn_id: None,
            source_rollout_items: 3,
            max_bytes: 100,
            fresh: false,
        };
        let replay = model_replay(&boundary, &rollout, ThreadHistoryMode::Legacy).unwrap();
        assert!(
            matches!(replay[0].event_msg(), Some(EventMsg::TurnStarted(turn)) if turn.turn_id == "destination")
        );
        assert_eq!(replay.len(), 1);
        assert!(model_replay(&boundary, &rollout[..1], ThreadHistoryMode::Legacy).is_err());
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("cutex-same-service-context-v1")).unwrap();
        assert!(verified_model_replay(
            home.path(), boundary.clone(), &rollout, ThreadHistoryMode::Legacy,
        ).is_err());
        verified_model_replay(
            home.path(), boundary.clone(), &rollout[..3], ThreadHistoryMode::Legacy,
        ).unwrap();
        assert_eq!(verified_model_replay(
            home.path(), boundary.clone(), &rollout, ThreadHistoryMode::Legacy,
        ).unwrap().len(), 1);
        assert!(
            model_replay(
                &Boundary {
                    fresh: true,
                    ..boundary
                },
                &rollout,
                ThreadHistoryMode::Legacy,
            )
            .is_err()
        );
    }

    #[test]
    fn launch_boundary_is_bound_to_its_thread() {
        let thread_id = ThreadId::new();
        let boundary_id = Uuid::new_v4();
        let launch = format!("{thread_id}:{boundary_id}:fresh");
        assert_eq!(
            parse_launch_boundary(Some(&launch), thread_id).unwrap(),
            Some((boundary_id, true))
        );
        assert_eq!(
            parse_launch_boundary(Some(&launch), ThreadId::new()).unwrap(),
            None
        );
        assert!(parse_launch_boundary(Some("invalid"), thread_id).is_err());
    }

    #[test]
    fn selects_only_visible_text_through_the_completed_boundary() {
        let turns = vec![
            turn(
                "completed",
                TurnStatus::Completed,
                vec![
                    json!({"type":"userMessage","id":"u","content":[{"type":"text","text":"visible input"}]}),
                    json!({"type":"reasoning","id":"r","summary":["omitted"],"content":["opaque"]}),
                    json!({"type":"agentMessage","id":"a","text":"visible answer"}),
                ],
            ),
            turn(
                "running",
                TurnStatus::InProgress,
                vec![json!({"type":"agentMessage","id":"tail","text":"outside the boundary"})],
            ),
        ];
        let context = project(&turns, Some("completed"), 100).unwrap();
        assert_eq!(
            context.messages,
            vec![
                Message {
                    role: Role::User,
                    text: "visible input".into()
                },
                Message {
                    role: Role::Assistant,
                    text: "visible answer".into()
                },
            ]
        );
        assert!(!context.truncated);
        assert!(project(&turns, Some("running"), 100).is_err());
        assert!(project(&turns, None, 100).is_err());
    }

    #[test]
    fn keeps_a_suffix_of_whole_completed_turns_under_the_budget() {
        let turns = vec![
            turn(
                "earlier",
                TurnStatus::Completed,
                vec![json!({"type":"agentMessage","id":"a","text":"earlier response"})],
            ),
            turn(
                "later",
                TurnStatus::Completed,
                vec![json!({"type":"agentMessage","id":"b","text":"后"})],
            ),
        ];
        let context = project(&turns, Some("later"), 3).unwrap();
        assert_eq!(
            context.messages,
            vec![Message {
                role: Role::Assistant,
                text: "后".into()
            }]
        );
        assert!(context.truncated);
    }
}

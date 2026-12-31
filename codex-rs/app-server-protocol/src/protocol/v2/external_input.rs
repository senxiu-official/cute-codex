use crate::JsonSchema;
use crate::TS;
use codex_protocol::external_input::Envelope;
use codex_protocol::external_input::Message;
use codex_protocol::external_input_record::MessageKey;
use codex_protocol::external_input_status::Status;
use serde::Deserialize;
use serde::Serialize;
use uuid::Uuid;

/// A launch-bound controller notice which never becomes a queued input.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputTurnNoticeParams {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub turn_id: String,
    pub notice_id: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputTurnNoticeResponse {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub turn_id: String,
    pub accepted: bool,
}

/// Maintenance ownership is durable across runtime generations of the same owner/thread.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputMaintenanceGateParams {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub operation_id: String,
    pub held: bool,
    /// Explicit owner recovery only; never inferred from a timeout or restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub abandon_unresolved_interrupts: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputMaintenanceGateResponse {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub operation_id: String,
    pub held: bool,
    pub changed: bool,
    pub active_turn_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputMaintenanceInterruptParams {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub operation_id: String,
    pub request_id: String,
    pub turn_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum ExternalInputMaintenanceInterruptPhase {
    InterruptRequested,
    AlreadyTerminal,
    TerminalObserved,
    Abandoned,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum ExternalInputMaintenanceTurnStatus {
    Completed,
    Failed,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputMaintenanceInterruptResponse {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub operation_id: String,
    pub request_id: String,
    pub turn_id: String,
    pub phase: ExternalInputMaintenanceInterruptPhase,
    pub was_halted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub turn_status: Option<ExternalInputMaintenanceTurnStatus>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputSubmitParams {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub message: Message,
    #[ts(optional = nullable)]
    pub view: Option<codex_protocol::external_input_view::View>,
    pub semantic_sha256: String,
    /// Absent means `queue`. Not part of the envelope or its digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub admission: Option<ExternalInputAdmission>,
}

/// Atomic ordered publication. Eligibility deadlines are owned by the trusted caller.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputSubmitBatchParams {
    /// Exact held maintenance operation authorizing one durable continuation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub maintenance_operation_id: Option<String>,
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub messages: Vec<Envelope>,
    pub trigger_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub notes_at_start: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputBatchCapacityParams {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputBatchCapacityResponse {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub available_members: usize,
    pub available_bytes: usize,
}

/// How a submitted item may start or join a turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export_to = "v2/")]
pub enum ExternalInputAdmission {
    /// Pending until a safe input boundary; idle threads start an automatic turn.
    #[default]
    Queue,
    /// Start a dedicated turn now, or fail with `busy` and queue nothing. The
    /// turn consumes this item, passive input, and no other active item.
    /// Requires an active delivery.
    ExclusiveTurn,
    /// Exclusive admission of an active cutex-asks service ANSWER through only
    /// the current process's owner-Stop gate. Leaves the gate closed and takes
    /// no other queued input. Requires externalInputStopAnswer: 1.
    StopAnswer,
}

impl From<ExternalInputSubmitParams> for Envelope {
    fn from(value: ExternalInputSubmitParams) -> Self {
        Self {
            version: value.version,
            owner_id: value.owner_id,
            thread_id: value.thread_id,
            runtime_generation: value.runtime_generation,
            message: value.message,
            view: value.view,
            semantic_sha256: value.semantic_sha256,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputStatusParams {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub messages: Vec<MessageKey>,
}

/// Submit returns this same shape with exactly one status; status preserves the
/// requested batch's count and order. Only context_persisted carries a receipt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputResponse {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub statuses: Vec<Status>,
    /// Dedicated admission (`exclusive_turn` or `stop_answer`): the turn that carries this item. The
    /// receipt, once context is persisted, carries the same turn id; if the
    /// turn ends first, the item is dropped and its status becomes `unknown`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub turn_id: Option<String>,
}

/// Reopens the interruption gate without a human turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputResumeParams {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputResumeResponse {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    /// Whether the gate was closed before this call.
    pub reopened: bool,
}

/// Interrupts the named active turn without closing the interruption gate.
/// Responds like `turn/interrupt`, once the turn is aborted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputInterruptParams {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub turn_id: String,
}

/// Same wire shape as `TurnInterruptResponse`, sent once the turn is aborted.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ExternalInputInterruptResponse {}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputRetryParams {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub message_id: String,
    pub semantic_sha256: String,
    #[schemars(with = "Option<String>")]
    pub expected_attempt_id: Option<Uuid>,
    pub retry_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export_to = "v2/")]
pub enum ExternalInputRetryDisposition {
    Released,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputRetryResponse {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub message_id: String,
    pub semantic_sha256: String,
    #[schemars(with = "Option<String>")]
    pub expected_attempt_id: Option<Uuid>,
    pub retry_id: String,
    pub disposition: ExternalInputRetryDisposition,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ExternalInputStatusChangedNotification {
    pub thread_id: String,
    pub message_id: String,
}

/// cutex fork: agent pause at the next tool boundary. `held: true` makes every
/// later tool call of the bound thread wait before it starts; `false` lets the
/// waiting calls run in the same turn. Same launch binding as ExternalInput.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ToolGateSetParams {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub runtime_generation: u64,
    pub held: bool,
    /// Optional host hold for new automatic turns. Existing turns keep running.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub automatic_turns_held: Option<bool>,
    /// Return the current bound gate revision without applying either setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub inspect_only: Option<bool>,
    /// An automatic gate update must match the revision observed before
    /// checking host intent. A fresh startup may unconditionally close both.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub expected_gate_revision: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ToolGateHeldCall {
    pub call_id: String,
    pub tool: String,
    pub turn_id: String,
    /// The thread the call belongs to: the bound thread or one of its
    /// sub-agent threads (they wait on the root's gate).
    pub thread_id: String,
    #[ts(type = "number")]
    pub since_ms: i64,
}

/// The gate and the calls waiting at it, oldest first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ToolGateSetResponse {
    pub thread_id: String,
    pub held: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub automatic_turns_held: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub gate_revision: Option<String>,
    pub waiting: Vec<ToolGateHeldCall>,
}

/// Sent whenever the gate or its waiting calls change.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ToolGateChangedNotification {
    pub thread_id: String,
    pub held: bool,
    pub waiting: Vec<ToolGateHeldCall>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ClientRequest;
    use crate::experimental_api::ExperimentalApi;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    fn submit(admission: Option<&str>) -> serde_json::Value {
        let mut params = json!({
            "version": 1,
            "ownerId": "owner",
            "threadId": "thread",
            "runtimeGeneration": 3,
            "message": {
                "id": "ask-1",
                "source": {"kind": "agent", "id": "requester"},
                "type": "ASK",
                "delivery": "after_turn",
                "text": "text",
            },
            "view": null,
            "semanticSha256": "0".repeat(64),
        });
        if let Some(admission) = admission {
            params["admission"] = json!(admission);
        }
        params
    }

    #[test]
    fn submit_admission_defaults_to_queue_and_stays_out_of_the_envelope() {
        let queued: ExternalInputSubmitParams = serde_json::from_value(submit(None)).unwrap();
        assert_eq!(queued.admission, None);
        assert_eq!(serde_json::to_value(&queued).unwrap(), submit(None));
        let exclusive: ExternalInputSubmitParams =
            serde_json::from_value(submit(Some("exclusive_turn"))).unwrap();
        assert_eq!(
            exclusive.admission,
            Some(ExternalInputAdmission::ExclusiveTurn)
        );
        let answer: ExternalInputSubmitParams =
            serde_json::from_value(submit(Some("stop_answer"))).unwrap();
        assert_eq!(answer.admission, Some(ExternalInputAdmission::StopAnswer));
        assert_eq!(
            Envelope::from(exclusive),
            Envelope::from(queued),
            "admission is not part of the envelope"
        );
        assert!(
            serde_json::from_value::<ExternalInputSubmitParams>(submit(Some("exclusiveTurn")))
                .is_err()
        );
    }

    #[test]
    fn response_turn_id_is_optional() {
        let response = json!({
            "version": 1,
            "ownerId": "owner",
            "threadId": "thread",
            "runtimeGeneration": 3,
            "statuses": [],
        });
        let parsed: ExternalInputResponse = serde_json::from_value(response.clone()).unwrap();
        assert_eq!(parsed.turn_id, None);
        assert_eq!(serde_json::to_value(&parsed).unwrap(), response);
        let mut started = response;
        started["turnId"] = json!("turn-1");
        let parsed: ExternalInputResponse = serde_json::from_value(started).unwrap();
        assert_eq!(parsed.turn_id.as_deref(), Some("turn-1"));
    }

    #[test]
    fn stop_answer_initialize_is_an_optional_top_level_numeric_capability() {
        let mut response: crate::InitializeResponse = serde_json::from_value(json!({
            "userAgent": "test", "codexHome": std::env::current_dir().unwrap(),
            "platformFamily": "test", "platformOs": "test"
        }))
        .unwrap();
        assert!(
            serde_json::to_value(&response)
                .unwrap()
                .get("externalInputStopAnswer")
                .is_none()
        );
        response.external_input_stop_answer = Some(1);
        let response = serde_json::to_value(response).unwrap();
        assert_eq!(response["externalInputStopAnswer"], json!(1));
        assert!(response.get("capabilities").is_none());
    }

    #[test]
    fn gate_controls_are_experimental_owner_requests() {
        let binding = json!({
            "version": 1,
            "ownerId": "owner",
            "threadId": "thread",
            "runtimeGeneration": 3,
        });
        let resume: ClientRequest = serde_json::from_value(json!({
            "id": 1,
            "method": "thread/externalInput/resume",
            "params": binding,
        }))
        .unwrap();
        assert_eq!(
            resume.experimental_reason(),
            Some("thread/externalInput/resume")
        );
        let mut params = binding;
        params["turnId"] = json!("turn-1");
        let interrupt: ClientRequest = serde_json::from_value(json!({
            "id": 2,
            "method": "thread/externalInput/interrupt",
            "params": params,
        }))
        .unwrap();
        assert_eq!(
            interrupt.experimental_reason(),
            Some("thread/externalInput/interrupt")
        );
        let ClientRequest::ThreadExternalInputInterrupt { params, .. } = interrupt else {
            panic!("expected interrupt request");
        };
        assert_eq!(params.turn_id, "turn-1");
    }

    #[test]
    fn ordered_batch_wire_keeps_binding_and_optional_startup_mode() {
        let binding =
            json!({"version": 1, "ownerId": "owner", "threadId": "thread", "runtimeGeneration": 3});
        let mut params = binding.clone();
        params["messages"] = json!([]);
        params["triggerId"] = serde_json::Value::Null;
        let request: ClientRequest = serde_json::from_value(
            json!({"id":1,"method":"thread/externalInput/submitBatch","params":params}),
        )
        .unwrap();
        assert_eq!(
            request.experimental_reason(),
            Some("thread/externalInput/submitBatch")
        );
        let ClientRequest::ThreadExternalInputSubmitBatch { params, .. } = request else {
            panic!("batch request");
        };
        assert!(params.notes_at_start.is_none());
        assert!(params.trigger_id.is_none());
        let request: ClientRequest = serde_json::from_value(
            json!({"id":2,"method":"thread/externalInput/batchCapacity","params":binding}),
        )
        .unwrap();
        assert_eq!(
            request.experimental_reason(),
            Some("thread/externalInput/batchCapacity")
        );
        let mut response: crate::InitializeResponse = serde_json::from_value(json!({
            "userAgent": "test", "codexHome": std::env::current_dir().unwrap(),
            "platformFamily": "test", "platformOs": "test"
        }))
        .unwrap();
        assert!(
            serde_json::to_value(&response)
                .unwrap()
                .get("externalInputOrderedBatch")
                .is_none()
        );
        response.external_input_ordered_batch = Some(1);
        assert_eq!(
            serde_json::to_value(response).unwrap()["externalInputOrderedBatch"],
            json!(1)
        );
    }
}

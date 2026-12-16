//! Model-invisible, versioned ExternalInput history facts.
use crate::external_input::Commit;
use crate::external_input::HoldReason;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Record {
    pub version: u32,
    pub owner_id: String,
    pub thread_id: String,
    pub fact: Fact,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub enum Fact {
    /// Model-invisible maintenance checkpoint; never a context or delivery receipt.
    MaintenanceGate {
        #[serde(rename = "operationId")]
        operation_id: String,
        held: bool,
        checkpoint: Option<Box<MaintenanceCheckpoint>>,
    },
    MaintenanceInputClaim {
        #[serde(rename = "operationId")]
        operation_id: String,
    },
    MaintenanceInputRecorded {
        #[serde(rename = "operationId")]
        operation_id: String,
    },
    MaintenanceInterrupt {
        interrupt: MaintenanceInterruptRecord,
    },
    /// Atomic continuation ownership and ordered admission; never a context receipt.
    MaintenanceContinuation {
        #[serde(rename = "operationId")]
        operation_id: String,
        batch: Box<OrderedBatch>,
    },
    /// Durable admission identity only; this fact is never a context receipt.
    OrderedBatchAccepted {
        batch: Box<OrderedBatch>,
    },
    /// All canonical commit/item pairs must immediately follow this barrier.
    OrderedBatchCommitted {
        #[serde(rename = "firstMessageId")]
        first_message_id: String,
    },
    Commit {
        commit: Box<Commit>,
    },
    Claim {
        key: MessageKey,
        #[serde(rename = "attemptId")]
        #[schemars(with = "String")]
        attempt_id: Uuid,
    },
    Output {
        key: MessageKey,
        #[serde(rename = "attemptId")]
        #[schemars(with = "String")]
        attempt_id: Uuid,
    },
    Hold {
        key: MessageKey,
        #[serde(rename = "attemptId")]
        #[schemars(with = "Option<String>")]
        attempt_id: Option<Uuid>,
        reason: HoldReason,
    },
    Retry {
        key: MessageKey,
        #[serde(rename = "expectedAttemptId")]
        #[schemars(with = "Option<String>")]
        expected_attempt_id: Option<Uuid>,
        #[serde(rename = "retryId")]
        retry_id: String,
    },
    DispatchGate {
        paused: bool,
        reason: GateReason,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(rename = "ExternalInputMessageKey", export_to = "v2/")]
#[schemars(rename = "ExternalInputMessageKey")]
pub struct MessageKey {
    pub message_id: String,
    pub semantic_sha256: String,
}

/// The private v1 gate represents an explicit interruption only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GateReason {
    Interrupted,
}

/// Model-invisible publication identity. Its first member uniquely names the group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OrderedBatch {
    pub messages: Vec<crate::external_input::Envelope>,
    pub trigger_id: Option<String>,
    pub notes_at_start: bool,
}

impl OrderedBatch {
    pub const MAX_MEMBERS: usize = 100;
    pub const MAX_BYTES: usize = 1024 * 1024;

    pub fn validate(&self) -> Result<usize, crate::external_input::Error> {
        use crate::external_input::Error;
        let first = self
            .messages
            .first()
            .ok_or(Error::Invalid("ordered batch is empty"))?;
        if self.messages.len() > Self::MAX_MEMBERS
            || (self.notes_at_start && self.trigger_id.is_some())
        {
            return Err(Error::Invalid(
                "invalid ordered batch membership or startup mode",
            ));
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut bytes: usize = 0;
        for envelope in &self.messages {
            envelope.validate()?;
            if envelope.owner_id != first.owner_id
                || envelope.thread_id != first.thread_id
                || envelope.runtime_generation != first.runtime_generation
                || !ids.insert(envelope.message.id.as_str())
            {
                return Err(Error::Invalid("ordered batch binding or identity mismatch"));
            }
            if envelope.message.delivery.is_active()
                != (self.trigger_id.as_deref() == Some(envelope.message.id.as_str()))
            {
                return Err(Error::Invalid(
                    "ordered batch delivery differs from trigger",
                ));
            }
            bytes = bytes
                .checked_add(
                    serde_json::to_vec(envelope)
                        .map_err(|_| Error::Corrupt)?
                        .len(),
                )
                .ok_or(Error::Invalid("ordered batch too large"))?;
            if bytes > Self::MAX_BYTES {
                return Err(Error::Invalid("ordered batch exceeds 1 MiB"));
            }
        }
        if self
            .trigger_id
            .as_deref()
            .is_some_and(|id| !ids.contains(id))
        {
            return Err(Error::Invalid("ordered batch trigger missing"));
        }
        Ok(bytes)
    }

    pub fn first_id(&self) -> &str {
        &self.messages[0].message.id
    }
}

/// Original identities survive a maintenance restart; no envelope is re-authored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MaintenanceCheckpoint {
    pub pending: Vec<crate::external_input::Envelope>,
    /// Versioned Core TurnInput payload plus explicit owner-carries metadata.
    pub inputs: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MaintenanceInterruptRecord {
    pub operation_id: String,
    pub request_id: String,
    pub turn_id: String,
    pub phase: MaintenanceInterruptPhase,
    pub was_halted: bool,
    pub turn_status: Option<MaintenanceTurnStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum MaintenanceInterruptPhase {
    InterruptRequested,
    AlreadyTerminal,
    TerminalObserved,
    Abandoned,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum MaintenanceTurnStatus {
    Completed,
    Failed,
    Interrupted,
}

//! Agent configuration, options, events, and results.

use std::pin::Pin;
use std::time::Duration;

use futures::Stream;
use serde_json::{Value, value::RawValue};

use crate::BoxliteResult;

/// A stream of agent events.
pub type AgentEventStream = Pin<Box<dyn Stream<Item = BoxliteResult<AgentEvent>> + Send + Sync>>;

/// Initial adapter configuration. Tools/MCP entries identify Box-managed resources.
#[derive(Debug, Clone, Default)]
pub struct AgentConfig {
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub instructions: Option<String>,
    pub tools: Vec<String>,
    pub mcp: Vec<String>,
    pub permissions: Option<Value>,
    pub limits: Option<Value>,
    pub output_schema: Option<Value>,
}

/// Creation options; no default working directory is assumed.
#[derive(Debug, Clone, Default)]
pub struct AgentCreateOptions {
    pub cwd: Option<String>,
    pub config: AgentConfig,
    pub idempotency_key: Option<String>,
}

/// Admission modes for submitted work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AgentSendMode {
    #[default]
    Queue,
    Reject,
}

/// Submit text with optional JSON data and a retry key.
///
/// `model` and `reasoning` apply to this turn and later ones. A value that
/// differs from the agent's current one needs an idle agent: while a turn runs
/// or waits, the send fails with `InvalidState`. A different model without a
/// `reasoning` starts at that model's default.
#[derive(Debug, Clone, Default)]
pub struct AgentSendOptions {
    pub mode: AgentSendMode,
    pub data: Option<Box<RawValue>>,
    pub idempotency_key: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<String>,
}

/// A model the agent can switch to, as the agent reports it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentModel {
    /// The value [`AgentSendOptions::model`] and [`AgentConfig::model`] take.
    pub id: String,
    pub name: String,
    /// The values [`AgentSendOptions::reasoning`] takes with this model; empty
    /// when the model has no choice of reasoning effort.
    pub reasoning_levels: Vec<String>,
}

/// Deadline for waiting; None leaves waiting unbounded.
#[derive(Debug, Clone, Default)]
pub struct AgentWaitOptions {
    pub timeout: Option<Duration>,
}

/// Resume events after an opaque cursor, where the adapter supports it.
#[derive(Debug, Clone, Default)]
pub struct AgentEventsOptions {
    pub after: Option<String>,
}

/// Retry identity for close, reply, steering and interruption operations.
#[derive(Debug, Clone, Default)]
pub struct AgentControlOptions {
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatus {
    Ready,
    Busy,
    Closing,
    Closed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTurnStatus {
    Queued,
    Running,
    WaitingInput,
    Interrupting,
    Completed,
    Cancelled,
    Failed,
    Unknown,
}

/// Snapshot cursor and pending interaction state are retained together.
/// `cursor` is `None` when the adapter cannot resume events after this snapshot.
#[derive(Debug, Clone)]
pub struct AgentState {
    pub id: String,
    pub status: AgentStatus,
    pub cursor: Option<String>,
    pub active_turn_id: Option<String>,
    pub queued_turn_ids: Vec<String>,
    pub requests: Vec<AgentRequest>,
    pub steering: Vec<AgentSteeringReceipt>,
}

#[derive(Debug, Clone)]
pub struct AgentTurnState {
    pub id: String,
    pub agent_id: String,
    pub status: AgentTurnStatus,
    pub cursor: Option<String>,
    pub result: Option<AgentResult>,
    pub requests: Vec<AgentRequest>,
    pub steering: Vec<AgentSteeringReceipt>,
}

/// Advertised operations and bounds, never assumed from an adapter's name.
/// A `None` bound is unknown or unsupported; it never means zero.
#[derive(Debug, Clone)]
pub struct AgentCapabilities {
    pub operations: Vec<String>,
    pub input_kinds: Vec<String>,
    pub max_queued_turns: Option<usize>,
    pub max_pending_steering: Option<usize>,
    pub idempotency_retention: Option<Duration>,
}

/// Agent-owned request with the turn that produced it.
#[derive(Debug, Clone)]
pub struct AgentRequest {
    pub id: String,
    pub turn_id: String,
    pub kind: AgentRequestKind,
}

#[derive(Debug, Clone)]
pub enum AgentRequestKind {
    Question { text: String, schema: Option<Value> },
    Permission { tool: String, arguments: Value },
}

/// Text can answer a question; only the Permission variant can grant authority.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentResponse {
    Answer {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        data: Option<Box<RawValue>>,
    },
    Permission {
        approved: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSteeringStatus {
    Accepted,
    Applied,
    Unused,
    Unknown,
}

/// Applied means delivered to context, not guaranteed model compliance.
#[derive(Debug, Clone)]
pub struct AgentSteeringReceipt {
    pub id: String,
    pub turn_id: String,
    pub status: AgentSteeringStatus,
}

#[cfg_attr(feature = "rest", derive(serde::Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentOutcome {
    Answer,
    Question,
}

/// Result provenance and optional adapter-reported usage; unavailable usage is not zero.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AgentResult {
    pub turn_id: String,
    pub status: AgentTurnStatus,
    pub outcome: Option<AgentOutcome>,
    pub text: Option<String>,
    pub data: Option<Box<RawValue>>,
    pub artifacts: Vec<String>,
    pub usage: Option<Value>,
    pub error: Option<String>,
}

/// One event. Cursor and IDs are opaque; data is adapter-reported JSON.
/// `cursor` is `None` for live-only events that cannot be resumed after.
#[derive(Debug, Clone)]
pub struct AgentEvent {
    pub cursor: Option<String>,
    pub agent_id: String,
    pub turn_id: Option<String>,
    pub kind: String,
    pub data: Value,
}

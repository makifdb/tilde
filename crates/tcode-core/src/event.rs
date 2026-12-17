use crate::message::{Message, Modality, StopReason, Usage};
use crate::output::ToolUsageStat;
use crate::tool::ToolUi;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunEnd {
    Completed,
    Aborted,
    Budget,
    MaxTurns,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AgentEvent {
    RunStarted,
    TurnStarted {
        turn: u32,
    },
    /// Stable prompt-prefix fingerprint for prompt-cache diagnostics.
    RequestPrefix {
        fingerprint: String,
        model: String,
        system_bytes: usize,
        tools_bytes: usize,
        tools: usize,
        messages: usize,
    },
    MessageDelta {
        delta: Arc<str>,
    },
    /// Chain-of-thought delta; never part of the assistant answer.
    ReasoningDelta {
        delta: Arc<str>,
    },
    MessageCompleted {
        stop: StopReason,
    },
    ToolStarted {
        call_id: Arc<str>,
        name: Arc<str>,
        preview: String,
    },
    ToolOutput {
        call_id: Arc<str>,
        content: String,
    },
    ToolFinished {
        call_id: Arc<str>,
        ok: bool,
        summary: String,
        #[serde(default)]
        duration_ms: u64,
        #[serde(default)]
        usage: Option<Usage>,
        #[serde(default)]
        ui: Option<ToolUi>,
        /// Modalities of attachments returned by the tool, used by UIs to
        /// warn when the current model cannot consume them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachment_modalities: Vec<Modality>,
    },
    CompactionStarted {
        reason: String,
    },
    CompactionFinished {
        before: usize,
        after: usize,
    },
    Usage(Usage),
    /// Child-agent usage counted into the session total when a background
    /// report is delivered automatically (not part of the last-turn usage).
    SubagentUsage(Usage),
    BudgetExceeded {
        message: String,
    },
    Error {
        message: String,
        retryable: bool,
    },
    RunFinished {
        reason: RunEnd,
    },
    /// Emitted in response to a host idle probe after all queued prompts and
    /// synthetic background deliveries have drained.
    Idle,
    SessionChanged {
        reason: String,
        path: Option<String>,
        title: Option<String>,
        #[serde(default)]
        variant: Option<String>,
        messages: Vec<Message>,
        subagent_usage: Usage,
    },
    /// Windowed session snapshot emitted on startup and after session switches.
    /// Only the recent messages are sent; usage metadata is pre-aggregated so
    /// the UI does not need to scan the whole conversation.
    SessionWindow {
        reason: String,
        path: Option<String>,
        title: Option<String>,
        #[serde(default)]
        variant: Option<String>,
        messages: Vec<Message>,
        history_start_index: usize,
        total_messages: usize,
        session_usage: Usage,
        last_usage: Usage,
        tool_usage: BTreeMap<String, ToolUsageStat>,
        last_assistant_text: String,
        subagent_usage: Usage,
    },
    /// Response to a backward history page request from the UI. Older history
    /// is loaded on demand instead of building the whole transcript up front.
    HistoryPage {
        request_id: u64,
        start_index: usize,
        end_index: usize,
        total: usize,
        has_more: bool,
        messages: Vec<Message>,
    },
    Notice {
        message: String,
    },
    SessionTitle {
        title: String,
        auto: bool,
    },
    /// Emitted when a lazy session file is created and attached to the agent.
    SessionAttached {
        path: String,
        #[serde(default)]
        title: Option<String>,
    },
    /// Events from a side fork (`/btw`) agent, tagged with the fork id. The
    /// payload is a normal agent event stream so UIs can render the fork like a
    /// conversation without mixing it into the main transcript.
    Btw {
        id: u64,
        event: Box<AgentEvent>,
    },
    /// Emitted inside a `/btw` event stream after the current side fork has
    /// been materialized as a standalone sibling session.
    BtwSaved {
        path: String,
        title: Option<String>,
    },
}

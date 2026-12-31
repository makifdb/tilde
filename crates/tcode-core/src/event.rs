use crate::goal::Goal;
use crate::message::{AttachmentBlock, Message, Modality, StopReason, Usage};
use crate::output::ToolUsageStat;
use crate::tool::{TodoItem, ToolUi};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserPromptKind {
    /// A run-starting prompt (idle submit, queued follow-up, or retry).
    Prompt,
    /// A steering message delivered into the next turn of an active run.
    Steer,
}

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
    /// Best-effort live output from a running tool, for the UI only. The model
    /// receives the final `ToolOutput` content when the call completes.
    ToolProgress {
        call_id: Arc<str>,
        chunk: String,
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
    /// Compaction did not rewrite history because summarization failed or was
    /// unusable; the conversation was left unchanged.
    CompactionFailed {
        reason: String,
        message: String,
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
    /// Emitted when a user-authored prompt is appended to the conversation,
    /// so UIs can render it at delivery time instead of at submit time.
    UserPromptDelivered {
        #[serde(default)]
        submission_id: Option<u64>,
        kind: UserPromptKind,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AttachmentBlock>,
    },
    /// Emitted when a queued submission was withdrawn before delivery (for
    /// example the dequeue/edit key); the UI restores it to the composer.
    PromptDequeued {
        #[serde(default)]
        submission_id: Option<u64>,
        kind: UserPromptKind,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AttachmentBlock>,
    },
    /// Emitted after `/undo` removed the last user turn; the UI restores the
    /// dropped prompt to the composer so it can be edited and resubmitted.
    PromptRestored {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AttachmentBlock>,
    },
    /// Emitted after `/queue clear` removed queued user submissions.
    QueueCleared {
        #[serde(default)]
        submission_ids: Vec<u64>,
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
    /// Current session goal snapshot after any create/update/clear/accounting
    /// transition. `None` means no goal is attached to the session.
    GoalUpdated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal: Option<Goal>,
    },
    /// Current session todo list snapshot after any mutation or restore.
    TodoUpdated {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        todos: Vec<TodoItem>,
    },
    /// Active loop mode label, or `None` when no loop is running.
    LoopUpdated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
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

use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Prefix of the user message that replaces compacted history.
pub(crate) const COMPACTED_SUMMARY_PREFIX: &str = "[compacted conversation summary]\n";

/// Marks messages the harness injected instead of the user. They use the user
/// role for provider compatibility but must not be read as user intent by the
/// reviewer, `/retry`, session titles or first-prompt detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    CompactionSummary,
    WorkspaceNotice,
    TurnLimit,
    /// Mid-session system prompt section change delivered as a trailing
    /// message so the system prompt and earlier history stay cache-stable.
    PromptUpdate,
    /// Synthetic continuation reminding the model that todo items remain.
    TodoContinuation,
    /// Active goal context injected when a goal is created, updated, or resumed.
    GoalContext,
    /// Automatic continuation for an active session goal.
    GoalContinuation,
    /// Wrap-up instruction injected once when a goal token budget is exhausted.
    GoalBudgetLimit,
    /// Bounded result of a local `!` shell command explicitly shared by the user.
    UserShellResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: Arc<str>,
    pub name: Arc<str>,
    /// Raw JSON argument string as streamed by the provider.
    pub arguments: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: Arc<str>,
    pub content: String,
    pub is_error: bool,
    /// Usage incurred by a child agent during this tool call.
    #[serde(default)]
    pub usage: Option<Usage>,
    /// Images returned by a tool (for example `read` on an image file). Chat
    /// Completions cannot embed images inside `tool` messages, so providers
    /// lower these into a follow-up user message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentBlock>,
}

/// Modality derived from an attachment's MIME type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Image,
    Document,
    Audio,
    Video,
    Other,
}

impl Modality {
    pub fn label(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Document => "document",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Other => "attachment",
        }
    }

    pub fn from_mime(mime: &str) -> Self {
        let base = mime
            .split(';')
            .next()
            .unwrap_or(mime)
            .trim()
            .to_ascii_lowercase();
        if base.starts_with("image/") {
            Self::Image
        } else if base == "application/pdf" {
            Self::Document
        } else if base.starts_with("audio/") {
            Self::Audio
        } else if base.starts_with("video/") {
            Self::Video
        } else {
            Self::Other
        }
    }
}

/// Binary attachment stored inline in the transcript. v1 only produces image
/// attachments; the envelope is modality-agnostic so later modalities add a
/// provider lowering arm without touching the message schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttachmentBlock {
    /// MIME type sniffed from magic bytes, e.g. "image/png".
    pub mime: Arc<str>,
    /// Raw base64 payload without a `data:` prefix.
    pub data: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<Arc<str>>,
    /// Pixel dimensions for images.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Byte length of the decoded payload.
    pub bytes: u64,
}

impl AttachmentBlock {
    pub fn modality(&self) -> Modality {
        Modality::from_mime(&self.mime)
    }

    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or("attachment")
    }

    /// Short human label used in composer strips, transcript cards and export:
    /// `shot.png 1440×900 312 KB`.
    pub fn card_label(&self) -> String {
        let mut label = self.display_name().to_string();
        if let (Some(width), Some(height)) = (self.width, self.height) {
            label.push_str(&format!(" {width}×{height}"));
        }
        label.push(' ');
        label.push_str(&size_label(self.bytes));
        label
    }

    /// Indexed transcript/export line: `[attachment 1: shot.png 1440×900 312 KB]`.
    pub fn card_line(&self, index: usize) -> String {
        format!("[attachment {}: {}]", index + 1, self.card_label())
    }
}

fn size_label(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{} KB", bytes / KB)
    } else {
        format!("{bytes} B")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ContentBlock {
    Text(Arc<str>),
    /// Chain-of-thought returned by thinking models. Never rendered as the
    /// assistant answer, but replayed to providers that require it.
    Reasoning(Arc<str>),
    Attachment(AttachmentBlock),
    ToolCall(ToolCall),
    ToolResult(ToolResult),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Cost in USD recorded when this generation finished: the provider's own
    /// number when it reports one (OpenRouter returns `usage.cost`), otherwise
    /// a catalog estimate at the peak/off-peak tier active for that call.
    #[serde(default)]
    pub cost_usd: Option<f64>,
}

/// Aggregates assistant usage and tool-result usage across a conversation.
/// Returns `(total_usage, last_assistant_usage)`.
pub fn conversation_usage(messages: &[Message]) -> (Usage, Usage) {
    let mut total = Usage::default();
    let mut last = Usage::default();
    for message in messages {
        if message.role == Role::Assistant {
            total.merge(message.usage);
            last = message.usage;
        }
        for result in message.tool_results() {
            if let Some(usage) = result.usage {
                total.merge(usage);
            }
        }
    }
    (total, last)
}

impl Usage {
    /// Adds another usage record in place (token counters and recorded cost).
    pub fn merge(&mut self, other: Usage) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.cost_usd = match (self.cost_usd, other.cost_usd) {
            (None, None) => None,
            (left, right) => Some(left.unwrap_or(0.0) + right.unwrap_or(0.0)),
        };
    }

    /// Tokens counted against a goal token budget. Providers normalize
    /// `input` to include cached tokens; cache reads are reused prefix and do
    /// not count as new work, while cache writes remain part of input.
    pub fn goal_tokens(&self) -> u64 {
        self.input
            .saturating_sub(self.cache_read)
            .saturating_add(self.output)
    }

    /// Sum of recorded costs, if any record carries one.
    pub fn reported_cost(records: impl IntoIterator<Item = Usage>) -> Option<f64> {
        let mut total = 0.0;
        let mut found = false;
        for usage in records {
            if let Some(cost) = usage.cost_usd.filter(|cost| cost.is_finite()) {
                total += cost;
                found = true;
            }
        }
        found.then_some(total)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    #[default]
    Stop,
    Length,
    Aborted,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub blocks: Vec<ContentBlock>,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub stop: StopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<MessageKind>,
}

impl Message {
    pub fn user(text: impl Into<Arc<str>>) -> Self {
        Self {
            role: Role::User,
            blocks: vec![ContentBlock::Text(text.into())],
            usage: Usage::default(),
            stop: StopReason::Stop,
            kind: None,
        }
    }

    /// Harness-injected user-role message (compaction summary, workspace
    /// notice, turn-limit prompt).
    pub fn synthetic_user(kind: MessageKind, text: impl Into<Arc<str>>) -> Self {
        Self {
            kind: Some(kind),
            ..Self::user(text)
        }
    }

    pub fn user_with_attachments(
        text: impl Into<Arc<str>>,
        attachments: Vec<AttachmentBlock>,
    ) -> Self {
        let text: Arc<str> = text.into();
        let mut blocks = Vec::with_capacity(attachments.len() + 1);
        if !text.is_empty() {
            blocks.push(ContentBlock::Text(text));
        }
        blocks.extend(attachments.into_iter().map(ContentBlock::Attachment));
        Self {
            role: Role::User,
            blocks,
            usage: Usage::default(),
            stop: StopReason::Stop,
            kind: None,
        }
    }

    pub fn assistant(text: impl Into<Arc<str>>, usage: Usage, stop: StopReason) -> Self {
        let text: Arc<str> = text.into();
        let blocks = if text.is_empty() {
            Vec::new()
        } else {
            vec![ContentBlock::Text(text)]
        };
        Self::assistant_blocks(blocks, usage, stop)
    }

    pub fn assistant_blocks(blocks: Vec<ContentBlock>, usage: Usage, stop: StopReason) -> Self {
        Self {
            role: Role::Assistant,
            blocks,
            usage,
            stop,
            kind: None,
        }
    }

    pub fn tool(result: ToolResult) -> Self {
        Self {
            role: Role::Tool,
            blocks: vec![ContentBlock::ToolResult(result)],
            usage: Usage::default(),
            stop: StopReason::Stop,
            kind: None,
        }
    }

    /// True when the harness, not the user, authored this message. Old
    /// sessions have no `kind` tag, so the compaction prefix still counts.
    pub fn is_synthetic(&self) -> bool {
        self.kind.is_some()
            || (self.role == Role::User && self.text().starts_with(COMPACTED_SUMMARY_PREFIX))
    }

    /// Text-only projection for providers and UIs.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            if let ContentBlock::Text(text) = block {
                out.push_str(text);
            }
        }
        out
    }

    /// Chain-of-thought projection used only for provider replay.
    pub fn reasoning(&self) -> Option<&str> {
        self.blocks.iter().find_map(|block| match block {
            ContentBlock::Reasoning(text) => Some(text.as_ref()),
            _ => None,
        })
    }

    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.blocks.iter().filter_map(|block| match block {
            ContentBlock::ToolCall(call) => Some(call),
            _ => None,
        })
    }

    pub fn tool_results(&self) -> impl Iterator<Item = &ToolResult> {
        self.blocks.iter().filter_map(|block| match block {
            ContentBlock::ToolResult(result) => Some(result),
            _ => None,
        })
    }

    pub fn attachments(&self) -> impl Iterator<Item = &AttachmentBlock> {
        self.blocks.iter().filter_map(|block| match block {
            ContentBlock::Attachment(attachment) => Some(attachment),
            _ => None,
        })
    }
}

/// One user turn sent to the agent: text plus any inline attachments.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UserPrompt {
    pub text: String,
    pub attachments: Vec<AttachmentBlock>,
    /// Correlates a queued UI submission with its delivery/dequeue events.
    pub submission_id: Option<u64>,
    /// Harness-authored prompt kind; `None` for user input.
    pub kind: Option<MessageKind>,
}

impl UserPrompt {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            attachments: Vec::new(),
            submission_id: None,
            kind: None,
        }
    }

    pub fn with_attachments(text: impl Into<String>, attachments: Vec<AttachmentBlock>) -> Self {
        Self {
            text: text.into(),
            attachments,
            submission_id: None,
            kind: None,
        }
    }

    pub fn with_kind(mut self, kind: MessageKind) -> Self {
        self.kind = Some(kind);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.attachments.is_empty()
    }

    /// Text used for session titles; an attachment-only prompt still needs one.
    pub fn title_text(&self) -> String {
        let text = self.text.trim();
        if text.is_empty() && !self.attachments.is_empty() {
            "[attachment]".to_string()
        } else {
            text.to_string()
        }
    }

    pub fn into_message(self) -> Message {
        let message = if self.attachments.is_empty() {
            Message::user(self.text)
        } else {
            Message::user_with_attachments(self.text, self.attachments)
        };
        match self.kind {
            Some(kind) => Message {
                kind: Some(kind),
                ..message
            },
            None => message,
        }
    }
}

impl From<&str> for UserPrompt {
    fn from(text: &str) -> Self {
        Self::text(text)
    }
}

impl From<String> for UserPrompt {
    fn from(text: String) -> Self {
        Self::text(text)
    }
}

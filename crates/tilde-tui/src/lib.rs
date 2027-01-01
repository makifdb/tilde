use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{self, Stdout, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
    MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::style::Print;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, BeginSynchronizedUpdate, EndSynchronizedUpdate,
    EnterAlternateScreen, LeaveAlternateScreen,
};
use futures_util::{future, StreamExt};
use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Alignment, Constraint, Layout, Position, Rect, Size};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::{Frame, Terminal};
use tilde_core::auth::{mask_key, AuthStoreMode, CredentialStore};
use tilde_core::{
    ActionReviewer, AgentEvent, ApprovalDecision, ApprovalOutcome, ApprovalRequest, Approver,
    AttachmentBlock, CatalogOptions, CatalogSnapshot, EditDiffStyle, Goal, GoalCommand, GoalStatus,
    Message, MessageKind, Modality, ProviderSlot, ReviewVerdict, RiskLevel, Role, RuleEffect,
    RuleStore, RunEnd, StopReason, TodoItem, TodoStatus, ToolCall, ToolResult, ToolTier, ToolUi,
    ToolUsageStat, Usage, UserPrompt, UserPromptKind, AUTO_MODE_INSTRUCTION, HISTORY_PAGE_MESSAGES,
    HISTORY_SNAPSHOT_REQUEST_ID, INITIAL_HISTORY_MESSAGES, YOLO_MODE_INSTRUCTION,
};
use tilde_host::{AgentHandle, LoopCondition, LoopSpec, SubagentLaunch};
use tilde_providers::auth::{
    auth_spec, build_api_key_provider, open_browser, provider_statuses_configured,
    unconfigured_provider, verify_api_key, ProviderAuthSpec, ProviderStatus, VerifyOutcome,
};
use tilde_tools::bash::{
    run_shell_pty_stream, ShellChunk as ToolShellChunk, ShellPtyControl, ShellPtyOptions,
    ShellResult, ShellStreamKind,
};
use tilde_tools::bash_review::{auto_exec_allowed_in, review_command, session_grantable};
use tilde_tools::jobs::{JobInfo, JobManager};
use tilde_tools::sandbox::Sandbox;
use tilde_tools::subagents::{
    SubagentEntry, SubagentManager, SubagentStatus, SubagentStep, SubagentStepKind,
};
use tokio::sync::mpsc;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

mod catalog;
mod diff;
mod highlight;
mod history_window;
pub mod markdown;
mod notify;
mod theme;
mod transcript_view;
mod update;
pub mod wrap;

mod actions;
mod approval;
mod auth;
mod btw;
mod commands;
mod composer;
mod git;
mod input;
mod keymap;
mod modals;
mod palette;
mod render;
mod session;
mod shell;
mod terminal;
mod tool_view;
mod transcript;
use catalog::{
    catalog_refresh_needed, remember_recent_model, spawn_catalog_refresh, CatalogOutcome,
    CatalogRefreshReason,
};

use markdown::{render_markdown, wrap_spans, CopyMeta, MarkdownLine};
use transcript_view::{
    render_viewport, BlockKey, CellChunkCache, CellSection, LayoutConfig, TailKind, TailPart,
    TailRemap, TailTarget, TranscriptScroll, TranscriptSequence,
};
use update::spawn_update;
pub use update::{TuiExit, UpdateOutcome, Updater};
pub use wrap::{
    clip_line, clip_line_from, slice_cells, wrap_preformatted, wrap_preformatted_from, wrap_text,
};

use approval::*;
pub use approval::{
    approval_channel, approval_channel_with, approval_channel_with_cwd, ApprovalMode,
    ApprovalPrompt, BlockedActions, ModeState, SessionGrants, TuiApprover,
};
use auth::*;
use btw::*;
use commands::*;
use composer::*;
use git::*;
use history_window::*;
use keymap::*;
use modals::*;
use palette::*;
use render::*;
use session::*;
use shell::*;
use terminal::*;
pub use terminal::{restore_terminal, set_panic_hook};
use tool_view::*;
use transcript::*;
/// Section index of the live cell stream inside the transcript sequence.
const LIVE_STREAM: usize = 2;
const COMPOSER_MAX_LINES: usize = 6;
/// Display columns taken by the composer prompt marker (`› `).
const COMPOSER_PREFIX_WIDTH: usize = 2;
/// Pastes over these limits collapse to a placeholder in the composer, matching
/// Claude Code: more than three lines or more than 800 characters.
const PASTE_COLLAPSE_MAX_LINES: usize = 3;
const PASTE_COLLAPSE_MAX_CHARS: usize = 800;
/// Quiet time after the last typed key before a card that opened mid-typing
/// accepts decision keys.
const TYPING_GUARD: Duration = Duration::from_millis(700);
/// Shortest time a card that opened on its own ignores decision keys: nobody
/// reads and answers it faster, but a sentence may be starting.
const DECISION_GRACE: Duration = Duration::from_millis(400);
const INPUT_HISTORY_MAX: usize = 200;
/// Cleared drafts kept for Up-arrow recall during one session.
const INPUT_HISTORY_DRAFT_MAX: usize = 10;
/// Cross-workspace pool searched by Ctrl+R.
const INPUT_HISTORY_SEARCH_MAX: usize = tilde_core::history::HISTORY_LOAD_MAX;
/// Bounds for the loaded session-history page cache (tail/live cells are
/// retained separately and are not evicted by paging).
const MAX_LOADED_HISTORY_CHUNKS: usize = 8;
const MAX_LOADED_HISTORY_CELLS: usize = 1600;
#[derive(Clone)]
pub struct TuiConfig {
    pub model: String,
    pub variant: Option<String>,
    /// Last non-off variant level restored when thinking is re-enabled.
    pub thinking_variant: Option<String>,
    pub provider: String,
    pub mode: String,
    pub show_reasoning: bool,
    /// Terminal notification when a run completes.
    pub notify: bool,
    /// Cut an in-flight model stream when a steer arrives and re-request now.
    pub interrupt_on_steer: bool,
    /// Diff card rendering style for `edit`/`write` tool results.
    pub edit_diff_style: EditDiffStyle,
    pub mode_state: ModeState,
    pub mode_editable: bool,
    pub sandbox: String,
    pub tool_output_tokens: usize,
    pub tasks: Arc<SubagentManager>,
    pub subagents: bool,
    pub grants: SessionGrants,
    pub rules: RuleStore,
    pub blocked: BlockedActions,
    pub auto_review: bool,
    pub session: Option<String>,
    /// User config file updated when model, variant, thinking, mode,
    /// reasoning visibility, notifications, or edit diff style changes.
    pub config_path: Option<PathBuf>,
    pub context_window: usize,
    /// True when the window came from an explicit CLI override instead of the
    /// model catalog.
    pub context_window_pinned: bool,
    pub compact_threshold: f32,
    pub max_cost_usd: Option<f64>,
    pub max_wall_seconds: Option<u64>,
    pub jobs: std::sync::Arc<JobManager>,
    pub auth: Option<TuiAuthConfig>,
    /// Online model catalog settings; `None` in unit tests uses the bundled snapshot.
    pub catalog: Option<CatalogOptions>,
    /// Recently selected `provider/model` entries, newest first.
    pub recent_models: Vec<String>,
    /// Live MCP server state for `/mcp`; `None` in unit tests.
    pub mcp: Option<std::sync::Arc<tilde_tools::mcp::McpRuntime>>,
    /// Saved TUI theme: auto | dark | light | contrast.
    pub theme: String,
    /// One-line notice shown at startup (cached update check).
    pub update_notice: Option<String>,
    /// Installs the latest release for `/update`; `None` disables the command.
    pub update: Option<Arc<dyn Updater>>,
}

#[derive(Clone)]
pub struct TuiAuthConfig {
    pub slot: ProviderSlot,
    pub provider: String,
    pub base_url: String,
    pub env_var: String,
    /// True when the session provider can be rebuilt in-place after
    /// `/auth login` or `/auth logout` (no replay/record wrapper).
    pub hot_swap: bool,
    pub store_mode: AuthStoreMode,
    pub helper: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct TextSelection {
    anchor: (u16, u16),
    focus: (u16, u16),
}

#[derive(Debug, Clone)]
struct Toast {
    text: String,
    until: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingInputKind {
    Steer,
    FollowUp,
}

/// A submission held by the host while a run is active. It stays in the
/// composer band until the host confirms delivery (or a dequeue).
#[derive(Debug, Clone)]
struct PendingInput {
    submission_id: u64,
    kind: PendingInputKind,
    text: String,
    attachment_count: usize,
}

/// A collapsed paste: the composer shows `placeholder` while the full text is
/// expanded back in when the prompt is submitted.
#[derive(Debug, Clone)]
struct PastedText {
    placeholder: String,
    text: String,
}

#[derive(Debug, Clone)]
struct StoredLine {
    spans: Vec<Span<'static>>,
    bg: Option<Color>,
    links: Vec<markdown::LineLink>,
    copy: CopyMeta,
}

impl StoredLine {
    fn plain(text: impl Into<String>, style: Style) -> Self {
        Self {
            bg: style.bg,
            spans: vec![Span::styled(text.into(), style)],
            links: Vec::new(),
            copy: CopyMeta::default(),
        }
    }

    fn blank() -> Self {
        Self {
            spans: Vec::new(),
            bg: None,
            links: Vec::new(),
            copy: CopyMeta::default(),
        }
    }

    fn spans(spans: Vec<Span<'static>>) -> Self {
        Self {
            spans,
            bg: None,
            links: Vec::new(),
            copy: CopyMeta::default(),
        }
    }

    fn from_markdown(line: MarkdownLine) -> Self {
        let mut spans = line.spans;
        if let Some(bg) = line.bg {
            for span in &mut spans {
                span.style = span.style.bg(bg);
            }
        }
        Self {
            spans,
            bg: line.bg,
            links: line.links,
            copy: line.copy,
        }
    }

    fn dim(mut self) -> Self {
        for span in &mut self.spans {
            span.style = span.style.fg(theme::muted_color());
        }
        self
    }
}

#[derive(Debug, Clone)]
struct TasksModal {
    show_all: bool,
    /// Row to fall back to when `selected_id` leaves the list.
    selected: usize,
    /// Highlighted task, tracked by id because rows shift as tasks finish.
    selected_id: Option<u64>,
    detail: Option<u64>,
    detail_from_list: bool,
    /// First visible transcript line; `None` follows the newest output.
    detail_top: Option<usize>,
    /// Largest valid `detail_top`, measured by the last render.
    detail_max_top: usize,
}

/// Composer draft set aside while a prefilled command borrows the composer.
#[derive(Debug, Clone)]
struct StashedDraft {
    input: String,
    cursor: usize,
    pasted_texts: Vec<PastedText>,
    paste_seq: u64,
}

#[derive(Debug, Clone)]
struct PlanModal {
    path: PathBuf,
    content: String,
    scroll_back: usize,
    comments: Vec<String>,
    typing_comment: bool,
    comment_input: String,
}

type PlanUsage = Result<Vec<(&'static str, String)>, String>;

#[derive(Debug, Clone)]
struct UsageModal {
    scroll: usize,
}

#[derive(Debug, Clone, Copy)]
struct HistoryChunk {
    start_index: usize,
    end_index: usize,
    cell_count: usize,
    last_used: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PrefixInfo {
    fingerprint: String,
    model: String,
    system_bytes: usize,
    tools_bytes: usize,
    tools: usize,
    messages: usize,
}

#[derive(Debug, Clone)]
struct CacheEvent {
    turn: u32,
    fingerprint: String,
    status: String,
    input: u64,
    cache_read: u64,
    hit_pct: f64,
    compaction: bool,
    saved_usd: Option<f64>,
}

#[derive(Debug, Clone)]
struct DiffHunk {
    path: String,
    header: String,
    patch: String,
}

/// Tail lines frozen while the reader is anchored inside a streaming block, so
/// tokens arriving below (or a re-parse changing earlier wrapping) cannot move
/// the rows under the cursor.
#[derive(Clone, Debug)]
struct TailHold {
    kind: TailKind,
    width: usize,
    lines: Rc<Vec<StoredLine>>,
    connect_auto: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LiveTailKey {
    width: usize,
    revision: u64,
    show_reasoning: bool,
}

/// Cached render of the streaming live block; a hit is a refcount bump instead
/// of re-parsing the whole message as Markdown.
struct LiveTailCache {
    key: LiveTailKey,
    lines: Rc<Vec<StoredLine>>,
}

/// Same cache for the `/btw` modal, whose streaming reasoning and answer are two
/// separate tail blocks.
#[derive(Debug, Clone)]
struct BtwTailCache {
    key: LiveTailKey,
    reasoning: Option<Rc<Vec<StoredLine>>>,
    live: Option<Rc<Vec<StoredLine>>>,
}

/// Where the next flushed pending group lands, for tail anchor remapping.
struct PendingLiveCommit {
    reasoning: Option<BlockKey>,
    /// Rows the pending group renders before the committed Markdown starts.
    markdown_lead: Option<usize>,
}

/// Cached composer row map for the last input+width pair.
struct ComposerRowsCache {
    input: String,
    width: usize,
    rows: Vec<(usize, usize)>,
}

/// Which modal owns input and the screen. One source of truth for both the
/// input dispatcher and the renderer: they used to disagree (render put the
/// plan modal before tasks, input the other way around), so with both open
/// keys went to one modal while the other was drawn on top.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActiveModal {
    Auth,
    Approval,
    Plan,
    Tasks,
    Usage,
    Btw,
    Shell,
}

impl App {
    pub(crate) fn active_modal(&self) -> Option<ActiveModal> {
        if self.auth_modal.is_some() {
            return Some(ActiveModal::Auth);
        }
        if !self.pending_approvals.is_empty() {
            return Some(ActiveModal::Approval);
        }
        if self.plan_modal.is_some() {
            return Some(ActiveModal::Plan);
        }
        if self.tasks_modal.is_some() {
            return Some(ActiveModal::Tasks);
        }
        if self.usage_modal.is_some() {
            return Some(ActiveModal::Usage);
        }
        if self.btw_modal.is_some() {
            return Some(ActiveModal::Btw);
        }
        if self.shell_modal.is_some() {
            return Some(ActiveModal::Shell);
        }
        None
    }
}

struct App {
    handle: AgentHandle,
    model: String,
    variant: Option<String>,
    last_thinking_variant: Option<String>,
    show_reasoning: bool,
    notify: bool,
    interrupt_on_steer: bool,
    edit_diff_style: EditDiffStyle,
    provider: String,
    mode: String,
    mode_state: ModeState,
    mode_editable: bool,
    previous_mode: Option<ApprovalMode>,
    diff_hunks: Vec<DiffHunk>,
    /// Working directory used by git helpers (`/diff` accept/revert).
    cwd: PathBuf,
    sandbox: String,
    tool_output_tokens: usize,
    tasks: Arc<SubagentManager>,
    subagents: bool,
    grants: SessionGrants,
    rules: RuleStore,
    blocked: BlockedActions,
    auto_review: bool,
    session_path: Option<String>,
    session_title: Option<String>,
    goal: Option<Goal>,
    todos: Vec<TodoItem>,
    todo_panel: bool,
    loop_label: Option<String>,
    config_path: Option<PathBuf>,
    selection: Option<TextSelection>,
    screen_rows: Vec<String>,
    screen_copy: Vec<CopyMeta>,
    transcript_area: Rect,
    /// Clickable rect of the `back to bottom` chip in the status line.
    follow_hint_area: Rect,
    /// Last pointer position, for chip hover highlighting.
    follow_hint_pointer: Option<Position>,
    /// A left press landed on the chip and still awaits its release.
    follow_hint_pressed: bool,
    toast: Option<Toast>,
    pending_inputs: VecDeque<PendingInput>,
    pending_input_seq: u64,
    /// Screen rects of clickable pending-band rows: `(submission_id, area)`.
    pending_row_areas: Vec<(u64, Rect)>,
    /// A dequeued follow-up stays a follow-up if submitted again unchanged.
    restored_follow_up: bool,
    input: String,
    cursor: usize,
    composer_scroll: usize,
    /// Cached `composer_rows` for the last input+width pair. Each frame wrapped
    /// the composer four times (`composer_height`, `render_composer`,
    /// `composer_cursor_at`, `place_composer_cursor`).
    composer_rows_cache: Option<ComposerRowsCache>,
    pasted_texts: Vec<PastedText>,
    paste_seq: u64,
    draft_attachments: Vec<AttachmentBlock>,
    pending_clipboard: bool,
    /// Pasted paths whose attachment sniffing/decoding runs off the UI thread.
    /// A large image paste froze the event loop and stopped the spinner.
    pending_pastes: Vec<String>,
    /// Text the event loop still has to copy to the clipboard.
    pending_copy: Option<String>,
    /// `/diff` view the event loop still has to load.
    diff_request: Option<DiffView>,
    /// True when `/resume` asked the event loop to list sessions off the UI
    /// thread. Listing used to read_dir/stat every session inside the input
    /// handler before the palette opened.
    sessions_request: bool,
    undo: Vec<(String, usize)>,
    kill_ring: Vec<String>,
    input_history: InputHistory,
    history_search: Option<HistorySearch>,
    /// Workspace files offered by `@`; kept while a background scan refreshes
    /// them.
    files: Option<Vec<String>>,
    files_stale: bool,
    files_scanning: bool,
    files_request: bool,
    live: String,
    live_reasoning: String,
    live_markdown_cache: markdown::StreamingMarkdown,
    live_reasoning_cache: markdown::StreamingMarkdown,
    palette: Option<Palette>,
    tasks_modal: Option<TasksModal>,
    stashed_drafts: Vec<StashedDraft>,
    plan_modal: Option<PlanModal>,
    usage_modal: Option<UsageModal>,
    /// Subscription limits shown by `/usage`; fetched when the modal opens.
    plan_usage: Option<PlanUsage>,
    plan_usage_requested: bool,
    btw_modal: Option<BtwModal>,
    btw_seq: u64,
    btw_body_area: Rect,
    btw_screen_rows: Vec<String>,
    btw_screen_copy: Vec<CopyMeta>,
    pending: Vec<TranscriptCell>,
    /// Loaded window of session history.
    history: HistoryWindow,
    /// Live turns, tool activity, and local notices that follow session history.
    live_cells: Vec<TranscriptCell>,
    live_cache: CellChunkCache,
    transcript_scroll: TranscriptScroll,
    /// Tail revision held while the reader is anchored inside a streaming block.
    tail_hold: Option<TailHold>,
    live_tail_cache: Option<LiveTailCache>,
    live_revision: u64,
    /// Terminal renders OSC 8 hyperlinks (resolved at TUI startup).
    hyperlinks: bool,
    /// Streamed output arrived while the reader was scrolled away from the end.
    scroll_unseen: bool,
    /// Cells that receive a finalized live message, so the tail anchor can be
    /// rewritten onto them once they are flushed.
    pending_live_commit: Option<PendingLiveCommit>,
    expanded_tools: bool,
    tool_verbosity: ToolVerbosity,
    tool_entries: Vec<ToolEntry>,
    mcp: Option<std::sync::Arc<tilde_tools::mcp::McpRuntime>>,
    mcp_reconnect_request: Option<Option<String>>,
    theme_choice: &'static str,
    tool_usage: BTreeMap<String, ToolUsageStat>,
    last_committed_blank: Option<bool>,
    last_assistant_text: String,
    pending_approvals: VecDeque<PendingApproval>,
    auth: Option<TuiAuthConfig>,
    auth_modal: Option<AuthModal>,
    /// Provider credential statuses, read once and reused until this session
    /// changes a credential: each OS keyring read is a subprocess on macOS, so
    /// re-reading on every `/models`, `/auth` or `/doctor` open is visible lag.
    auth_statuses_cache: Option<Vec<ProviderStatus>>,
    provider_endpoints: BTreeMap<String, (String, String)>,
    model_scope_provider: Option<String>,
    catalog: Option<CatalogOptions>,
    /// Snapshot the TUI renders from; refreshed from every catalog outcome so the
    /// pickers and `/usage` never depend on the process-wide snapshot.
    catalog_snapshot: std::sync::Arc<tilde_core::CatalogSnapshot>,
    catalog_refresh_request: Option<CatalogRefreshReason>,
    /// Recent model picks as `provider/model`, newest first.
    recent_models: Vec<String>,
    usage: Usage,
    session_usage: Usage,
    prefix_previous: Option<PrefixInfo>,
    prefix_current: Option<PrefixInfo>,
    prefix_compacted: bool,
    cache_events: Vec<CacheEvent>,
    message_count: usize,
    last_compaction: Option<(usize, usize)>,
    context_window: usize,
    context_window_pinned: bool,
    compact_threshold: f32,
    max_cost_usd: Option<f64>,
    max_wall_seconds: Option<u64>,
    jobs: std::sync::Arc<JobManager>,
    jobs_running: usize,
    /// In-session `/update` installer and its request/in-flight flags.
    update: Option<Arc<dyn Updater>>,
    update_requested: bool,
    update_in_progress: bool,
    /// Set when `/update` replaced the binary; the TUI exits for a restart.
    restart_from: Option<String>,
    /// Old version of a postponed update; `/update` then only restarts.
    restart_pending: Option<String>,
    /// Interactive `!` shell modal, when open.
    shell_modal: Option<ShellModal>,
    shell_seq: u64,
    /// Fresh `!` command the event loop still has to spawn.
    shell_request: Option<ShellRequest>,
    /// Completion notification the event loop still has to write.
    pending_notification: Option<(String, String)>,
    tasks_running: usize,
    turn: u32,
    active: bool,
    started_at: Option<Instant>,
    /// Clock of every spinner; the frame on screen is `last_spinner_frame`.
    spinner_epoch: Instant,
    last_spinner_frame: u128,
    quit: bool,
    quit_armed: bool,
    /// Last key typed into a text field, cleared when Enter submits it.
    last_typed_at: Option<Instant>,
    /// While set, typed keys keep going to the draft under a decision card.
    typing_guard_until: Option<Instant>,
    dirty: bool,
    width: u16,
    state: &'static str,
    git: Option<GitInfo>,
}

fn batch_tool(name: &str) -> bool {
    matches!(name, "read" | "glob" | "grep" | "index" | "search")
}

fn bash_command(preview: &str) -> Option<String> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(preview) {
        if let Some(command) = value.get("command").and_then(serde_json::Value::as_str) {
            return Some(command.to_string());
        }
    }
    let command = preview.strip_prefix("bash: ").unwrap_or(preview).trim();
    (!command.is_empty()).then(|| command.to_string())
}

fn tool_is_exploration(name: &str, command: Option<&str>) -> bool {
    if batch_tool(name) {
        return true;
    }
    name == "bash" && command.is_some_and(|command| review_command(command).risk == RiskLevel::Safe)
}

/// Rebuilds the transcript card for a persisted tool call so resumed sessions
/// keep their tool history. Persisted results only carry content and the error
/// flag, so the card summary falls back to the first output line.
fn history_tool_entry(
    call: &ToolCall,
    result: Option<&ToolResult>,
    provider: &str,
    model: &str,
) -> ToolEntry {
    let command = (call.name.as_ref() == "bash")
        .then(|| bash_command(&call.arguments))
        .flatten();
    let preview = history_tool_preview(&call.name, &call.arguments, command.as_deref());
    let (summary, output, detail) = match result {
        Some(result) => {
            let content = display_tool_content(&result.content);
            let summary = history_result_summary(&call.name, &content);
            let content = content.into_owned();
            let detail = matches!(call.name.as_ref(), "write" | "edit").then(|| content.clone());
            (Some((!result.is_error, summary)), Some(content), detail)
        }
        None => (None, None, None),
    };
    let omitted_attachment = result.and_then(|result| {
        result
            .attachments
            .iter()
            .map(AttachmentBlock::modality)
            .find(|modality| {
                tilde_core::supports_modality(provider, model, *modality) == Some(false)
            })
    });
    ToolEntry {
        id: call.id.to_string(),
        name: call.name.to_string(),
        label: format_tool_call(&call.name, &preview),
        exploration: tool_is_exploration(&call.name, command.as_deref()),
        command,
        ui: None,
        result: summary.map(|(ok, summary)| ToolResultInfo {
            ok,
            summary,
            duration_ms: 0,
        }),
        output,
        detail,
        omitted_attachment,
        started_at: Instant::now(),
    }
}

fn history_tool_preview(name: &str, arguments: &str, command: Option<&str>) -> String {
    match name {
        "bash" => command
            .map(|command| format!("bash: {command}"))
            .unwrap_or_else(|| arguments.to_string()),
        "task" | "worker" => {
            let value: Option<serde_json::Value> = serde_json::from_str(arguments).ok();
            let label = value
                .as_ref()
                .and_then(|value| {
                    value
                        .get("description")
                        .or_else(|| value.get("prompt"))
                        .and_then(serde_json::Value::as_str)
                })
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .unwrap_or(arguments);
            format!("{name}: {label}")
        }
        _ => arguments.to_string(),
    }
}

fn history_result_summary(name: &str, content: &str) -> String {
    if name == "bash" {
        if let Some(code) = content
            .lines()
            .find_map(|line| line.strip_prefix("exit_code: "))
        {
            return format!("bash exit {}", code.trim());
        }
    }
    content
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .unwrap_or_default()
        .to_string()
}

pub async fn run_tui(
    handle: AgentHandle,
    mut events: UnboundedReceiver<AgentEvent>,
    mut approvals: Option<UnboundedReceiver<ApprovalPrompt>>,
    config: TuiConfig,
) -> Result<TuiExit, String> {
    set_panic_hook();
    let mut signals = TerminationSignals::new().map_err(|error| error.to_string())?;
    TERMINAL_FLAGS.store(0, Ordering::SeqCst);
    TERMINAL_RESTORED.store(false, Ordering::SeqCst);
    enable_raw_mode().map_err(|error| error.to_string())?;
    let _guard = TerminalGuard;
    if matches!(
        crossterm::terminal::supports_keyboard_enhancement(),
        Ok(true)
    ) && execute!(
        io::stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )
    .is_ok()
    {
        TERMINAL_FLAGS.fetch_or(TERMINAL_KEYBOARD_ENHANCED, Ordering::SeqCst);
    }
    if execute!(io::stdout(), Print("\x1b[>4;1m")).is_ok() {
        TERMINAL_FLAGS.fetch_or(TERMINAL_MODIFY_OTHER_KEYS, Ordering::SeqCst);
    }
    if execute!(io::stdout(), EnableBracketedPaste).is_ok() {
        TERMINAL_FLAGS.fetch_or(TERMINAL_BRACKETED_PASTE, Ordering::SeqCst);
    }
    execute!(io::stdout(), EnterAlternateScreen).map_err(|error| error.to_string())?;
    if execute!(io::stdout(), EnableMouseCapture).is_ok() {
        TERMINAL_FLAGS.fetch_or(TERMINAL_MOUSE_CAPTURE, Ordering::SeqCst);
    }

    let backend = TrackedBackend::new(Position::ORIGIN);
    let mut terminal = Terminal::new(backend).map_err(|error| format!("TUI failed: {error}"))?;
    terminal.clear().map_err(|error| error.to_string())?;
    terminal.hide_cursor().map_err(|error| error.to_string())?;

    let notifier = notify::Notifier::from_env();
    let initial_catalog = config.catalog.clone();
    let update_notice = config.update_notice.clone();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut app = App::new(handle, config);
    if let Some(notice) = update_notice {
        app.push_notice(&notice);
        app.commit_pending();
    }
    app.hyperlinks = terminal::hyperlinks_supported();
    app.load_input_history(tilde_core::history::history_path(), &cwd);
    let (auth_tx, mut auth_rx) = mpsc::unbounded_channel::<AuthOutcome>();
    let (clipboard_tx, mut clipboard_rx) = mpsc::unbounded_channel::<ClipboardOutcome>();
    let (paste_tx, mut paste_rx) = mpsc::unbounded_channel::<PasteOutcome>();
    let (shell_tx, mut shell_rx) = mpsc::unbounded_channel::<ShellEvent>();
    let (catalog_tx, mut catalog_rx) = mpsc::unbounded_channel::<CatalogOutcome>();
    let (plan_tx, mut plan_rx) = mpsc::unbounded_channel::<PlanUsage>();
    let (files_tx, mut files_rx) = mpsc::unbounded_channel::<Vec<String>>();
    let (diff_tx, mut diff_rx) = mpsc::unbounded_channel::<DiffOutcome>();
    let (git_tx, mut git_rx) = mpsc::unbounded_channel::<GitInfo>();
    let (sessions_tx, mut sessions_rx) = mpsc::unbounded_channel::<Vec<PaletteItem>>();
    let (mcp_tx, mut mcp_rx) = mpsc::unbounded_channel::<Result<String, String>>();
    let (update_tx, mut update_rx) = mpsc::unbounded_channel::<UpdateOutcome>();
    spawn_git_status_poller(cwd, git_tx);
    if let Some(options) =
        initial_catalog.filter(|options| catalog_refresh_needed(options, &app.catalog_snapshot))
    {
        spawn_catalog_refresh(options, catalog_tx.clone(), CatalogRefreshReason::Startup);
    }
    app.draw(&mut terminal).map_err(|error| error.to_string())?;

    let mut input = EventStream::new();
    // Fast while something on screen animates, slow while idle so an open TUI
    // does not wake 62 times a second doing nothing.
    const FAST_TICK: Duration = Duration::from_millis(16);
    const IDLE_TICK: Duration = Duration::from_millis(250);
    let mut next_tick = tokio::time::Instant::now() + FAST_TICK;

    while !app.quit {
        tokio::select! {
            signal = signals.recv() => {
                restore_terminal();
                app.deny_pending();
                app.handle.shutdown();
                tokio::select! {
                    _ = app.handle.shutdown_and_wait(Duration::from_millis(500)) => {}
                    _ = signals.recv() => {}
                }
                std::process::exit(128 + signal);
            }
            maybe_event = input.next() => {
                match maybe_event {
                    Some(Ok(event)) => {
                        app.on_input(event);
                        if let Some(request) = app.take_auth_request() {
                            spawn_auth_request(request, auth_tx.clone());
                        }
                        if let Some(auth) = app.take_plan_usage_request() {
                            spawn_plan_usage(auth, plan_tx.clone());
                        }
                        if app.take_clipboard_request() {
                            spawn_clipboard_read(clipboard_tx.clone());
                        }
                        for text in app.take_paste_requests() {
                            spawn_paste_attachment(text, paste_tx.clone());
                        }
                        if let Some(text) = app.pending_copy.take() {
                            spawn_clipboard_copy(text, clipboard_tx.clone());
                        }
                        if let Some(view) = app.diff_request.take() {
                            spawn_diff(view, diff_tx.clone());
                        }
                        if app.take_sessions_request() {
                            let current = app.session_path.clone();
                            let tx = sessions_tx.clone();
                            tokio::task::spawn_blocking(move || {
                                let items = session_palette_items(current.as_deref());
                                let _ = tx.send(items);
                            });
                        }
                        if let Some(request) = app.take_shell_request() {
                            spawn_shell(request, shell_tx.clone());
                        }
                        if let Some(updater) = app.take_update_request() {
                            spawn_update(updater, update_tx.clone());
                        }
                        if let Some(reason) = app.take_catalog_refresh_request() {
                            if let Some(options) = app.catalog.clone() {
                                spawn_catalog_refresh(options, catalog_tx.clone(), reason);
                            }
                        }
                        app.commit_pending();
                        // Draw on the keystroke instead of waiting for the 16 ms
                        // ticker so input echo is not quantized to the frame rate.
                        if app.dirty {
                            app.draw(&mut terminal).map_err(|error| error.to_string())?;
                        }
                    }
                    Some(Err(error)) => return Err(error.to_string()),
                    None => break,
                }
            }
            maybe_agent = events.recv() => {
                match maybe_agent {
                    Some(event) => {
                        // Streaming deltas arrive per token; let the 16 ms ticker
                        // batch them instead of drawing once per token. Every
                        // other event is rare and gets an immediate frame.
                        let streaming = matches!(
                            event,
                            AgentEvent::MessageDelta { .. }
                                | AgentEvent::ReasoningDelta { .. }
                                | AgentEvent::ToolProgress { .. }
                        );
                        app.on_event(event);
                        app.commit_pending();
                        if let Some((title, body)) = app.take_notification() {
                            notifier.send(&title, &body);
                        }
                        if app.dirty && !streaming {
                            app.draw(&mut terminal).map_err(|error| error.to_string())?;
                        }
                    }
                    None => break,
                }
            }
            approval = async {
                match approvals.as_mut() {
                    Some(receiver) => receiver.recv().await,
                    None => future::pending::<Option<ApprovalPrompt>>().await,
                }
            } => {
                if let Some(prompt) = approval {
                    app.on_approval(prompt);
                    app.draw(&mut terminal).map_err(|error| error.to_string())?;
                }
            }
            Some(outcome) = auth_rx.recv() => {
                app.on_auth_outcome(outcome);
                if let Some(reason) = app.take_catalog_refresh_request() {
                    if let Some(options) = app.catalog.clone() {
                        spawn_catalog_refresh(options, catalog_tx.clone(), reason);
                    }
                }
                app.commit_pending();
            }
            Some(outcome) = clipboard_rx.recv() => {
                app.on_clipboard_outcome(outcome);
                app.commit_pending();
            }
            Some(outcome) = paste_rx.recv() => {
                app.on_paste_outcome(outcome);
                app.commit_pending();
            }
            Some(outcome) = shell_rx.recv() => {
                app.on_shell_event(outcome);
                app.commit_pending();
            }
            Some(outcome) = catalog_rx.recv() => {
                app.on_catalog_outcome(outcome);
                app.commit_pending();
            }
            Some(usage) = plan_rx.recv() => {
                app.on_plan_usage(usage);
            }
            Some(files) = files_rx.recv() => {
                app.on_workspace_files(files);
            }
            Some(outcome) = diff_rx.recv() => {
                app.on_diff_outcome(outcome);
                app.commit_pending();
            }
            Some(info) = git_rx.recv() => {
                app.on_git_info(info);
            }
            Some(items) = sessions_rx.recv() => {
                app.on_session_palette_items(items);
                app.commit_pending();
            }
            Some(result) = mcp_rx.recv() => {
                match result {
                    Ok(message) => app.push_local(&message),
                    Err(error) => app.push_local(&format!("mcp reconnect failed: {error}")),
                }
                app.commit_pending();
            }
            Some(outcome) = update_rx.recv() => {
                app.on_update_outcome(outcome);
                app.commit_pending();
            }
            _ = tokio::time::sleep_until(next_tick) => {
                app.expire_toast();
                app.expire_typing_guard();
                let jobs_changed = app.sync_jobs_running();
                let tasks_changed = app.sync_tasks_running();
                if jobs_changed || tasks_changed {
                    app.dirty = true;
                }
                if app.advance_session_filter() || app.advance_spinner() {
                    app.dirty = true;
                }
                if std::mem::take(&mut app.files_request) {
                    let files_tx = files_tx.clone();
                    tokio::task::spawn_blocking(move || {
                        let _ = files_tx.send(workspace_files());
                    });
                }
                if let Some(target) = app.mcp_reconnect_request.take() {
                    match app.mcp.clone() {
                        Some(runtime) => {
                            let mcp_tx = mcp_tx.clone();
                            tokio::spawn(async move {
                                let result = runtime.reconnect(target.as_deref()).await;
                                let _ = mcp_tx.send(result);
                            });
                        }
                        None => app.push_local("MCP is unavailable in this session"),
                    }
                }
                if app.dirty {
                    app.draw(&mut terminal).map_err(|error| error.to_string())?;
                }
                let period = if app.needs_fast_tick() {
                    FAST_TICK
                } else {
                    IDLE_TICK
                };
                let now = tokio::time::Instant::now();
                // Advance from the scheduled deadline, not from `now`, so a
                // slow frame does not push every later tick back.
                next_tick = (next_tick + period).max(now + Duration::from_millis(1));
            }
        }
        // A state change can make the screen animate while the loop is parked
        // on the idle tick; pull the next frame in instead of waiting it out.
        if app.needs_fast_tick() {
            next_tick = next_tick.min(tokio::time::Instant::now() + FAST_TICK);
        }
    }

    app.deny_pending();
    let _ = app
        .handle
        .shutdown_and_wait(Duration::from_millis(500))
        .await;
    terminal.show_cursor().map_err(|error| error.to_string())?;
    Ok(match app.restart_from {
        Some(from) => TuiExit::Restart {
            from,
            session: app.session_path,
        },
        None => TuiExit::Quit,
    })
}

impl App {
    fn new(handle: AgentHandle, config: TuiConfig) -> Self {
        let theme_choice = theme::parse_theme_name(&config.theme).unwrap_or("auto");
        theme::set_theme(theme_choice);
        let provider_endpoints = config
            .auth
            .as_ref()
            .map(|auth| {
                BTreeMap::from([(
                    auth.provider.clone(),
                    (auth.base_url.clone(), auth.env_var.clone()),
                )])
            })
            .unwrap_or_default();
        Self {
            handle,
            model: config.model,
            variant: config.variant.clone(),
            last_thinking_variant: config.thinking_variant.clone().or_else(|| {
                config
                    .variant
                    .clone()
                    .filter(|variant| variant != tilde_core::VARIANT_OFF)
            }),
            show_reasoning: config.show_reasoning,
            notify: config.notify,
            interrupt_on_steer: config.interrupt_on_steer,
            edit_diff_style: config.edit_diff_style,
            provider: config.provider,
            mode: config.mode,
            mode_state: config.mode_state,
            mode_editable: config.mode_editable,
            previous_mode: None,
            diff_hunks: Vec::new(),
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            sandbox: config.sandbox,
            tool_output_tokens: config.tool_output_tokens,
            tasks: config.tasks,
            subagents: config.subagents,
            grants: config.grants,
            rules: config.rules,
            blocked: config.blocked,
            auto_review: config.auto_review,
            session_path: config.session,
            session_title: None,
            goal: None,
            todos: Vec::new(),
            todo_panel: false,
            loop_label: None,
            config_path: config.config_path,
            selection: None,
            screen_rows: Vec::new(),
            screen_copy: Vec::new(),
            transcript_area: Rect::new(0, 0, 0, 0),
            follow_hint_area: Rect::new(0, 0, 0, 0),
            follow_hint_pointer: None,
            follow_hint_pressed: false,
            toast: None,
            pending_inputs: VecDeque::new(),
            pending_input_seq: 0,
            pending_row_areas: Vec::new(),
            restored_follow_up: false,
            input: String::new(),
            cursor: 0,
            composer_scroll: 0,
            composer_rows_cache: None,
            pasted_texts: Vec::new(),
            paste_seq: 0,
            draft_attachments: Vec::new(),
            pending_clipboard: false,
            pending_pastes: Vec::new(),
            pending_copy: None,
            diff_request: None,
            sessions_request: false,
            undo: Vec::new(),
            kill_ring: Vec::new(),
            input_history: InputHistory::default(),
            history_search: None,
            files: None,
            files_stale: true,
            files_scanning: false,
            files_request: false,
            live: String::new(),
            live_reasoning: String::new(),
            live_markdown_cache: markdown::StreamingMarkdown::new(),
            live_reasoning_cache: markdown::StreamingMarkdown::new(),
            palette: None,
            tasks_modal: None,
            stashed_drafts: Vec::new(),
            plan_modal: None,
            usage_modal: None,
            plan_usage: None,
            plan_usage_requested: false,
            btw_modal: None,
            btw_seq: 0,
            btw_body_area: Rect::new(0, 0, 0, 0),
            btw_screen_rows: Vec::new(),
            btw_screen_copy: Vec::new(),
            pending: Vec::new(),
            history: HistoryWindow::new(),
            live_cells: Vec::new(),
            live_cache: CellChunkCache::new(),
            transcript_scroll: TranscriptScroll::new(),
            tail_hold: None,
            live_tail_cache: None,
            live_revision: 0,
            hyperlinks: false,
            scroll_unseen: false,
            pending_live_commit: None,
            expanded_tools: false,
            tool_verbosity: ToolVerbosity::Quiet,
            tool_entries: Vec::new(),
            mcp: config.mcp,
            mcp_reconnect_request: None,
            theme_choice,
            tool_usage: BTreeMap::new(),
            last_committed_blank: None,
            last_assistant_text: String::new(),
            pending_approvals: VecDeque::new(),
            auth: config.auth,
            auth_modal: None,
            auth_statuses_cache: None,
            provider_endpoints,
            model_scope_provider: None,
            catalog: config.catalog,
            catalog_snapshot: tilde_core::catalog_snapshot(),
            catalog_refresh_request: None,
            recent_models: config.recent_models,
            usage: Usage::default(),
            session_usage: Usage::default(),
            prefix_previous: None,
            prefix_current: None,
            prefix_compacted: false,
            cache_events: Vec::new(),
            message_count: 0,
            last_compaction: None,
            context_window: config.context_window,
            context_window_pinned: config.context_window_pinned,
            compact_threshold: config.compact_threshold,
            max_cost_usd: config.max_cost_usd,
            max_wall_seconds: config.max_wall_seconds,
            jobs: config.jobs,
            jobs_running: 0,
            update: config.update,
            update_requested: false,
            update_in_progress: false,
            restart_from: None,
            restart_pending: None,
            shell_modal: None,
            shell_seq: 0,
            shell_request: None,
            pending_notification: None,
            tasks_running: 0,
            turn: 0,
            active: false,
            started_at: None,
            spinner_epoch: Instant::now(),
            last_spinner_frame: 0,
            quit: false,
            quit_armed: false,
            last_typed_at: None,
            typing_guard_until: None,
            dirty: true,
            width: 80,
            state: "ready",
            git: None,
        }
    }

    /// Provider credential statuses, read once and reused until this session
    /// changes a credential: each OS keyring read is a subprocess on macOS, so
    /// re-reading on every `/models`, `/auth` or `/doctor` open is visible lag.
    pub(crate) fn provider_statuses_cached(&mut self) -> Result<Vec<ProviderStatus>, String> {
        if let Some(cached) = &self.auth_statuses_cache {
            return Ok(cached.clone());
        }
        let Some(auth) = self.auth.as_ref() else {
            return Ok(Vec::new());
        };
        let statuses = provider_statuses_configured(
            Some(&auth.provider),
            Some(&auth.env_var),
            auth.store_mode,
            auth.helper.as_deref(),
        )?;
        self.auth_statuses_cache = Some(statuses.clone());
        Ok(statuses)
    }

    /// Drops the cached credential statuses after this session saves, removes
    /// or switches a credential.
    pub(crate) fn invalidate_auth_statuses(&mut self) {
        self.auth_statuses_cache = None;
    }

    /// Background jobs run outside the event stream, so the status bar polls the
    /// live count and redraws when a job starts or exits.
    fn sync_jobs_running(&mut self) -> bool {
        let running = self.jobs.running_len();
        if running == self.jobs_running {
            return false;
        }
        self.jobs_running = running;
        true
    }

    fn sync_tasks_running(&mut self) -> bool {
        let running = self.tasks.running_count();
        if running == self.tasks_running {
            return false;
        }
        self.tasks_running = running;
        true
    }

    /// Applies a background git probe; redraws only when the context changed.
    fn on_git_info(&mut self, info: GitInfo) {
        if self.git.as_ref() != Some(&info) {
            self.git = Some(info);
            self.dirty = true;
        }
    }

    /// Local command output: lands in the transcript and resets the composer.
    fn push_local(&mut self, output: &str) {
        self.clear_input();
        self.palette = None;
        self.push_notice(output);
    }

    /// Asynchronous or agent-side notice: keeps whatever the user is typing or
    /// browsing open.
    fn push_notice(&mut self, output: &str) {
        self.ensure_blank();
        self.pending.push(TranscriptCell::Notice {
            text: output.to_string(),
            style: theme::accent(),
            wrap: true,
        });
        self.dirty = true;
    }

    fn push_user_message(&mut self, text: &str, attachments: &[AttachmentBlock]) {
        self.ensure_blank();
        self.pending.push(TranscriptCell::User {
            text: text.to_string(),
            attachments: attachments.to_vec(),
        });
    }

    fn on_user_prompt_delivered(
        &mut self,
        submission_id: Option<u64>,
        text: String,
        attachments: Vec<AttachmentBlock>,
    ) {
        if let Some(id) = submission_id {
            if let Some(index) = self
                .pending_inputs
                .iter()
                .position(|pending| pending.submission_id == id)
            {
                self.pending_inputs.remove(index);
            }
        } else if let Some(index) = self.pending_inputs.iter().position(|pending| {
            pending.text == text && pending.attachment_count == attachments.len()
        }) {
            self.pending_inputs.remove(index);
        }
        if text.starts_with("[background-task-result]")
            || text.starts_with("[background-job-result]")
        {
            // The host emits the compact completion notice before delivering
            // the synthetic prompt; don't echo the raw internal payload.
        } else {
            self.push_user_message(&text, &attachments);
        }
        self.dirty = true;
    }

    fn on_prompt_dequeued(
        &mut self,
        submission_id: Option<u64>,
        kind: UserPromptKind,
        text: String,
        attachments: Vec<AttachmentBlock>,
    ) {
        let mut removed = false;
        if let Some(id) = submission_id {
            if let Some(index) = self
                .pending_inputs
                .iter()
                .position(|pending| pending.submission_id == id)
            {
                self.pending_inputs.remove(index);
                removed = true;
            }
        } else if let Some(index) = self.pending_inputs.iter().position(|pending| {
            pending.text == text && pending.attachment_count == attachments.len()
        }) {
            self.pending_inputs.remove(index);
            removed = true;
        }
        if removed {
            self.message_count = self.message_count.saturating_sub(1);
        }
        let mut restored = text;
        if !self.input.is_empty() {
            if !restored.is_empty() {
                restored.push_str("\n\n");
            }
            restored.push_str(&self.input);
        }
        self.input = restored;
        self.cursor = self.input.len();
        self.composer_scroll = 0;
        let mut combined = attachments;
        combined.extend(std::mem::take(&mut self.draft_attachments));
        self.draft_attachments = combined;
        self.restored_follow_up = kind == UserPromptKind::Prompt;
        self.show_toast(if self.restored_follow_up {
            "restored follow-up · Enter queues it after the run".to_string()
        } else {
            "restored steering message".to_string()
        });
        self.dirty = true;
    }

    /// Puts a prompt removed by `/undo` back into the composer so it can be
    /// edited and resubmitted.
    fn on_prompt_restored(&mut self, text: String, attachments: Vec<AttachmentBlock>) {
        let mut restored = text;
        if !self.input.is_empty() {
            if !restored.is_empty() {
                restored.push_str("\n\n");
            }
            restored.push_str(&self.input);
        }
        self.input = restored;
        self.cursor = self.input.len();
        self.composer_scroll = 0;
        let mut combined = attachments;
        combined.extend(std::mem::take(&mut self.draft_attachments));
        self.draft_attachments = combined;
        self.restored_follow_up = false;
        self.show_toast("restored last message".to_string());
        self.dirty = true;
    }

    fn on_queue_cleared(&mut self, submission_ids: &[u64]) {
        let before = self.pending_inputs.len();
        self.pending_inputs
            .retain(|pending| !submission_ids.contains(&pending.submission_id));
        let cleared = before.saturating_sub(self.pending_inputs.len());
        if cleared > 0 {
            self.message_count = self.message_count.saturating_sub(cleared);
            self.show_toast(format!("cleared {cleared} queued message(s)"));
        } else {
            self.show_toast("no queued messages to clear".to_string());
        }
        self.dirty = true;
    }

    fn push_attachment_error(&mut self, message: String) {
        self.ensure_blank();
        self.pending.push(TranscriptCell::Notice {
            text: message,
            style: theme::error(),
            wrap: true,
        });
        self.dirty = true;
    }

    fn request_clipboard_paste(&mut self) {
        self.pending_clipboard = true;
        self.dirty = true;
    }

    fn take_clipboard_request(&mut self) -> bool {
        std::mem::take(&mut self.pending_clipboard)
    }

    fn take_notification(&mut self) -> Option<(String, String)> {
        self.pending_notification.take()
    }
}

#[cfg(test)]
mod tests;

// Tests for the TUI app state machine and rendering.
use super::*;
use crate::catalog::{model_list_items, model_scope_items};
use serde_json::Value;
use tilde_core::{ReviewContext, ReviewOutcome};
use tilde_providers::catalog::{CatalogRefreshOutcome, CatalogRefreshReport};
use tokio_util::sync::CancellationToken;

fn request(tier: ToolTier) -> ApprovalRequest {
    ApprovalRequest {
        tool: "test".to_string(),
        tier,
        args: Value::Null,
        summary: "test summary".to_string(),
        risk: tilde_core::RiskLevel::Confirm,
        protected: false,
        context: None,
    }
}

fn bash_request(command: &str) -> ApprovalRequest {
    let mut request = request(ToolTier::Exec);
    request.tool = "bash".to_string();
    request.args = serde_json::json!({ "command": command });
    request.summary = format!("bash: {command}");
    request.risk = RiskLevel::Confirm;
    request
}

/// Opens a permission card that has been on screen long enough to answer.
fn open_settled_approval(app: &mut App, prompt: ApprovalPrompt) {
    app.on_approval(prompt);
    app.typing_guard_until = None;
}

/// Draws the composer the way `render_composer` does and returns the screen rows.
fn composer_screen(input: &str, area: Rect, scroll: usize) -> Vec<String> {
    use ratatui::backend::TestBackend;

    let width = composer_text_width(area.width);
    let visible = (area.height.saturating_sub(2) as usize).max(1);
    let lines = composer_lines(input, width, scroll, visible);
    let backend = TestBackend::new(area.width, area.height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            let block = Block::default().borders(Borders::ALL);
            frame.render_widget(Paragraph::new(Text::from(lines)).block(block), area);
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    buffer
        .content
        .chunks(buffer.area.width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect()
}

fn history_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tilde-tui-history-{label}-{}-{}",
        std::process::id(),
        tilde_core::storage::random_token()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn test_provider_status(id: &str, env_set: bool, stored: Option<&str>) -> ProviderStatus {
    use tilde_providers::auth::AuthSource;
    let spec = auth_spec(id).unwrap();
    let stored_masked = stored.map(mask_key);
    let source = if env_set {
        AuthSource::Env
    } else if stored.is_some() {
        AuthSource::Stored
    } else {
        AuthSource::None
    };
    ProviderStatus {
        spec,
        env_var: spec.env_var.to_string(),
        env_set,
        helper_set: false,
        stored: stored.is_some(),
        stored_masked,
        stored_account: stored.map(|_| "default".to_string()),
        stored_account_count: usize::from(stored.is_some()),
        source,
        overridden_stored: env_set && stored.is_some(),
    }
}

fn test_host(provider: Arc<dyn tilde_core::Provider>) -> tilde_host::AgentHandle {
    struct TestTempDir(PathBuf);
    impl TestTempDir {
        fn new() -> Self {
            static NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            loop {
                let nonce = NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("tilde-tui-test-{}-{nonce}", std::process::id()));
                match std::fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("test temp dir: {error}"),
                }
            }
        }
    }
    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    thread_local! {
        static TEST_TEMP_DIRS: std::cell::RefCell<Vec<TestTempDir>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    let dir = TestTempDir::new();
    let workspace = dir.0.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let blob_dir = dir.0.join("blobs");
    TEST_TEMP_DIRS.with(|dirs| dirs.borrow_mut().push(dir));
    let context = tilde_core::ToolContext::new_with_blob_dir(&workspace, &[], &blob_dir).unwrap();
    let (handle, _events) = tilde_host::LocalHost::spawn_with(
        provider,
        tilde_core::AgentConfig::default(),
        Arc::new(tilde_core::ToolRegistry::new()),
        Arc::new(tilde_core::ApprovalPolicy::DenyAll),
        context,
        None,
        Vec::new(),
    );
    handle
}

fn test_tui_config(auth: Option<TuiAuthConfig>) -> TuiConfig {
    TuiConfig {
        model: "mock-model".to_string(),
        variant: None,
        thinking_variant: None,
        provider: auth
            .as_ref()
            .map(|auth| auth.provider.clone())
            .unwrap_or_else(|| "mock".to_string()),
        mode: "manual".to_string(),
        show_reasoning: true,
        notify: true,
        interrupt_on_steer: false,
        edit_diff_style: tilde_core::EditDiffStyle::GutterInline,
        mode_state: ModeState::new(ApprovalMode::Manual),
        mode_editable: false,
        sandbox: "none".to_string(),
        tool_output_tokens: tilde_core::DEFAULT_TOOL_OUTPUT_TOKENS,
        tasks: Arc::new(SubagentManager::new()),
        subagents: true,
        grants: SessionGrants::default(),
        rules: RuleStore::default(),
        blocked: BlockedActions::default(),
        auto_review: false,
        session: None,
        config_path: None,
        context_window: 200_000,
        context_window_pinned: false,
        compact_threshold: 0.8,
        max_cost_usd: None,
        max_wall_seconds: None,
        jobs: Arc::new(JobManager::new(None)),
        auth,
        catalog: None,
        recent_models: Vec::new(),
        mcp: None,
        theme: "dark".to_string(),
        update_notice: None,
        update: None,
    }
}

fn auth_test_app(auth: Option<TuiAuthConfig>) -> App {
    let provider: Arc<dyn tilde_core::Provider> =
        Arc::new(tilde_providers::MockProvider::new("ok"));
    let handle = test_host(provider);
    App::new(handle, test_tui_config(auth))
}

fn deepseek_test_auth() -> TuiAuthConfig {
    TuiAuthConfig {
        slot: tilde_core::ProviderSlot::new(Arc::new(tilde_providers::MockProvider::new("ok"))),
        provider: "deepseek".to_string(),
        base_url: "http://127.0.0.1:1/v1".to_string(),
        env_var: "TILDE_TEST_UNUSED_ENV".to_string(),
        hot_swap: true,
        store_mode: AuthStoreMode::File,
        helper: None,
    }
}

fn test_session_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tilde-sessions-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn palette_screen(palette: &mut Palette, width: u16, height: u16) -> String {
    use ratatui::backend::TestBackend;
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| render_palette(frame, Rect::new(0, 0, width, height), palette))
        .unwrap();
    let buffer = terminal.backend().buffer();
    buffer
        .content
        .chunks(buffer.area.width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn permission_modal_screen(
    request: &ApprovalRequest,
    selected: ApprovalChoice,
    width: u16,
    height: u16,
) -> String {
    use ratatui::backend::TestBackend;
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            render_permission_modal(
                frame,
                Rect::new(0, 0, width, height),
                request,
                selected,
                &mut 0,
            );
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    buffer
        .content
        .chunks(buffer.area.width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_entry(name: &str, label: &str) -> ToolEntry {
    ToolEntry {
        id: label.to_string(),
        name: name.to_string(),
        label: label.to_string(),
        command: None,
        exploration: batch_tool(name),
        ui: None,
        result: None,
        output: None,
        detail: None,
        omitted_attachment: None,
        started_at: Instant::now(),
    }
}

fn finished_tool(name: &str, label: &str, ok: bool, summary: &str, output: &str) -> ToolEntry {
    let mut tool = tool_entry(name, label);
    tool.result = Some(ToolResultInfo {
        ok,
        summary: summary.to_string(),
        duration_ms: 0,
    });
    tool.output = Some(output.to_string());
    tool
}

fn lines_text(lines: &[StoredLine]) -> String {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn markdown_cell(text: &str) -> TranscriptCell {
    TranscriptCell::Markdown {
        text: text.to_string(),
        dim: false,
    }
}

fn notice_cell(text: &str) -> TranscriptCell {
    TranscriptCell::Notice {
        text: text.to_string(),
        style: Style::default().fg(Color::Cyan),
        wrap: false,
    }
}

fn render_cells(cells: &[TranscriptCell], width: usize) -> String {
    lines_text(&transcript_lines(
        cells,
        width,
        false,
        ToolVerbosity::Quiet,
        true,
    ))
}

fn press(app: &mut App, code: KeyCode) {
    app.on_input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
}

fn last_notice_text(app: &App) -> Option<String> {
    fn from_cells(cells: &[TranscriptCell]) -> Option<String> {
        cells.iter().rev().find_map(|cell| match cell {
            TranscriptCell::Notice { text, .. } => Some(text.clone()),
            TranscriptCell::Group(inner) => from_cells(inner),
            _ => None,
        })
    }
    app.pending
        .iter()
        .rev()
        .find_map(|cell| match cell {
            TranscriptCell::Notice { text, .. } => Some(text.clone()),
            TranscriptCell::Group(inner) => from_cells(inner),
            _ => None,
        })
        .or_else(|| from_cells(&app.history.cells))
        .or_else(|| from_cells(&app.live_cells))
}

fn modal_text(lines: &[Line<'_>]) -> String {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

struct RecordingLauncher {
    launched: Arc<std::sync::Mutex<Vec<(u64, String)>>>,
}

impl tilde_tools::subagents::ResumeLauncher for RecordingLauncher {
    fn launch(&self, id: u64, prompt: String) -> Result<(), String> {
        self.launched.lock().unwrap().push((id, prompt));
        Ok(())
    }
}

fn palette_model(provider: &str, id: &str, name: &str) -> tilde_core::ModelInfo {
    let pricing = tilde_core::ModelPricing {
        input: 1.0,
        cached_input: 0.1,
        output: 2.0,
    };
    tilde_core::ModelInfo {
        provider: provider.to_string(),
        id: id.to_string(),
        name: name.to_string(),
        context_window: 128_000,
        max_output_tokens: 8_000,
        supports_tools: true,
        off_peak: pricing,
        peak: pricing,
        source: "test".to_string(),
        ..tilde_core::ModelInfo::default()
    }
}

fn unauthenticated_scope_palette(provider: &str, item: PaletteItem) -> Palette {
    let items = vec![
        PaletteItem {
            label: "  All models".to_string(),
            detail: "0 models · 0 providers".to_string(),
            value: String::new(),
            header: false,
        },
        PaletteItem::header("Not configured"),
        item,
    ];
    let mut palette = Palette::new(PaletteKind::ModelScopes, "Models", items, 2);
    palette.model_auth = BTreeMap::from([(provider.to_string(), false)]);
    palette
}

fn with_context(mut request: ApprovalRequest) -> ApprovalRequest {
    request.context = Some(Arc::new(ReviewContext {
        user_messages: vec!["run the test".to_string()],
        recent_actions: Vec::new(),
        project: None,
        cwd: PathBuf::from("/tmp/workspace"),
    }));
    request
}

struct ReplyReviewer {
    outcome: ReviewOutcome,
    delay: Duration,
}

#[async_trait]
impl ActionReviewer for ReplyReviewer {
    async fn review(
        &self,
        _request: &ApprovalRequest,
        _cancel: CancellationToken,
    ) -> ReviewOutcome {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        self.outcome.clone()
    }
}

fn reviewer(outcome: ReviewOutcome, delay: Duration) -> Arc<dyn ActionReviewer> {
    Arc::new(ReplyReviewer { outcome, delay })
}

const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

fn tiny_attachment(name: &str) -> AttachmentBlock {
    tilde_media::normalize_image(TINY_PNG, Some(name))
        .expect("valid tiny png")
        .block
}

fn image_test_app(provider: &str, model: &str) -> App {
    let mock: Arc<dyn tilde_core::Provider> = Arc::new(tilde_providers::MockProvider::new("ok"));
    let handle = test_host(mock);
    App::new(
        handle,
        TuiConfig {
            model: model.to_string(),
            variant: None,
            thinking_variant: None,
            provider: provider.to_string(),
            mode: "manual".to_string(),
            show_reasoning: true,
            notify: true,
            interrupt_on_steer: false,
            edit_diff_style: tilde_core::EditDiffStyle::Classic,
            mode_state: ModeState::new(ApprovalMode::Manual),
            mode_editable: false,
            sandbox: "none".to_string(),
            tool_output_tokens: tilde_core::DEFAULT_TOOL_OUTPUT_TOKENS,
            tasks: Arc::new(SubagentManager::new()),
            subagents: true,
            grants: SessionGrants::default(),
            rules: RuleStore::default(),
            blocked: BlockedActions::default(),
            auto_review: false,
            session: None,
            config_path: None,
            context_window: 200_000,
            context_window_pinned: false,
            compact_threshold: 0.8,
            max_cost_usd: None,
            max_wall_seconds: None,
            jobs: Arc::new(JobManager::new(None)),
            auth: None,
            catalog: None,
            recent_models: Vec::new(),
            mcp: None,
            theme: "dark".to_string(),
            update_notice: None,
            update: None,
        },
    )
}

fn temp_pdf(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tilde-tui-pdf-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, b"%PDF-1.7\n").unwrap();
    path
}

fn temp_png(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tilde-tui-media-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, TINY_PNG).unwrap();
    path
}

async fn offline_test_app() -> App {
    let app = auth_test_app(None);
    app.handle.shutdown();
    tokio::time::sleep(Duration::from_millis(25)).await;
    app
}

fn cells_contain_text(cells: &[TranscriptCell], needle: &str) -> bool {
    cells.iter().any(|cell| match cell {
        TranscriptCell::User { text, .. }
        | TranscriptCell::Markdown { text, .. }
        | TranscriptCell::Notice { text, .. } => text.contains(needle),
        TranscriptCell::Group(inner) => cells_contain_text(inner, needle),
        _ => false,
    })
}

fn first_user_cell(cells: &[TranscriptCell]) -> Option<(String, Vec<AttachmentBlock>)> {
    for cell in cells {
        match cell {
            TranscriptCell::User { text, attachments } => {
                return Some((text.clone(), attachments.clone()))
            }
            TranscriptCell::Group(inner) => {
                if let Some(found) = first_user_cell(inner) {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

/// Renders the full app frame and returns the screen rows.
fn render_screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
    use ratatui::backend::TestBackend;

    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.render_frame(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    buffer
        .content
        .chunks(buffer.area.width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect()
}

/// Transcript rows of an already rendered screen.
fn transcript_rows(app: &App, screen: &[String]) -> Vec<String> {
    let area = app.transcript_area;
    let start = (area.y as usize).min(screen.len());
    let end = (start + area.height as usize).min(screen.len());
    screen[start..end].to_vec()
}

fn page_up() -> Event {
    Event::Key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE))
}

fn stream_text(app: &mut App, text: &str) {
    app.on_event(AgentEvent::MessageDelta {
        delta: Arc::from(text),
    });
}

fn deliver_prompt(app: &mut App, text: &str, attachments: Vec<AttachmentBlock>) {
    app.on_event(AgentEvent::UserPromptDelivered {
        submission_id: None,
        kind: tilde_core::UserPromptKind::Prompt,
        text: text.to_string(),
        attachments,
    });
    app.commit_pending();
}

fn temp_config_file(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tilde-tui-config-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("config.toml")
}

mod app;
mod approval;
mod attachments;
mod auth;
mod btw;
mod composer;
mod diagnostics;
mod palette;
mod plan;
mod render;
mod review;
mod session;
mod settings;
mod shell;
mod tasks;
mod transcript;
mod update;

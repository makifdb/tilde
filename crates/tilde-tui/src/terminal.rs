//! Terminal backend tracking, raw-mode guard and restore hooks.

use super::*;

/// Crossterm backend that answers cursor-position queries from tracked state
/// instead of emitting a CPR request and reading stdin. `EventStream` keeps a
/// blocking reader on stdin, so a runtime CPR query can deadlock.
pub(crate) struct TrackedBackend {
    pub(crate) inner: CrosstermBackend<Stdout>,
    pub(crate) cursor: Position,
}

impl TrackedBackend {
    pub(crate) fn new(cursor: Position) -> Self {
        Self {
            inner: CrosstermBackend::new(io::stdout()),
            cursor,
        }
    }
}

impl Backend for TrackedBackend {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut last = self.cursor;
        let result = self.inner.draw(content.inspect(|item| {
            last = Position::new(item.0, item.1);
        }));
        self.cursor = last;
        result
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.inner.append_lines(n)?;
        let height = self.inner.size()?.height;
        self.cursor.y = self
            .cursor
            .y
            .saturating_add(n)
            .min(height.saturating_sub(1));
        Ok(())
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        // The real terminal clamps the cursor when it shrinks; keep the tracked
        // position inside the new screen bounds.
        let size = self.inner.size()?;
        self.cursor.x = self.cursor.x.min(size.width.saturating_sub(1));
        self.cursor.y = self.cursor.y.min(size.height.saturating_sub(1));
        Ok(self.cursor)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let position = position.into();
        self.inner.set_cursor_position(position)?;
        self.cursor = position;
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        self.inner.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.inner)
    }

    fn scroll_region_up(
        &mut self,
        region: std::ops::Range<u16>,
        line_count: u16,
    ) -> io::Result<()> {
        self.inner.scroll_region_up(region, line_count)
    }

    fn scroll_region_down(
        &mut self,
        region: std::ops::Range<u16>,
        line_count: u16,
    ) -> io::Result<()> {
        self.inner.scroll_region_down(region, line_count)
    }
}

pub(crate) type Term = Terminal<TrackedBackend>;

pub(crate) struct TerminalGuard;

pub(crate) const TERMINAL_KEYBOARD_ENHANCED: u8 = 1;
pub(crate) const TERMINAL_MODIFY_OTHER_KEYS: u8 = 2;
pub(crate) const TERMINAL_BRACKETED_PASTE: u8 = 4;
pub(crate) const TERMINAL_MOUSE_CAPTURE: u8 = 8;

pub(crate) static TERMINAL_FLAGS: AtomicU8 = AtomicU8::new(0);
pub(crate) static TERMINAL_RESTORED: AtomicBool = AtomicBool::new(false);
pub(crate) static PANIC_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Restores the terminal once. Safe to call from a panic hook, a signal
/// handler, and `Drop`; repeated calls after the first are no-ops.
pub fn restore_terminal() {
    if TERMINAL_RESTORED.swap(true, Ordering::SeqCst) {
        return;
    }
    let flags = TERMINAL_FLAGS.swap(0, Ordering::SeqCst);
    let mut stdout = io::stdout();
    if flags & TERMINAL_MOUSE_CAPTURE != 0 {
        let _ = execute!(stdout, DisableMouseCapture);
    }
    if flags & TERMINAL_BRACKETED_PASTE != 0 {
        let _ = execute!(stdout, DisableBracketedPaste);
    }
    if flags & TERMINAL_MODIFY_OTHER_KEYS != 0 {
        let _ = execute!(stdout, Print("\x1b[>4;0m"));
    }
    if flags & TERMINAL_KEYBOARD_ENHANCED != 0 {
        let _ = execute!(stdout, PopKeyboardEnhancementFlags);
    }
    let _ = disable_raw_mode();
    let _ = execute!(stdout, Show);
    let _ = execute!(stdout, LeaveAlternateScreen);
    let _ = stdout.flush();
}

/// Restores the terminal before the previous panic hook runs, so a panic
/// unwinding out of the TUI never leaves raw mode or the alternate screen on.
pub fn set_panic_hook() {
    if PANIC_HOOK_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        previous(info);
    }));
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

#[cfg(unix)]
pub(crate) struct TerminationSignals {
    pub(crate) interrupt: tokio::signal::unix::Signal,
    pub(crate) terminate: tokio::signal::unix::Signal,
    pub(crate) hangup: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl TerminationSignals {
    pub(crate) fn new() -> io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    pub(crate) async fn recv(&mut self) -> i32 {
        tokio::select! {
            _ = self.interrupt.recv() => 2,
            _ = self.terminate.recv() => 15,
            _ = self.hangup.recv() => 1,
        }
    }
}

#[cfg(not(unix))]
pub(crate) struct TerminationSignals;

#[cfg(not(unix))]
impl TerminationSignals {
    pub(crate) fn new() -> io::Result<Self> {
        Ok(Self)
    }

    pub(crate) async fn recv(&mut self) -> i32 {
        std::future::pending().await
    }
}

/// Whether the terminal renders OSC 8 hyperlinks. Conservative: unknown
/// terminals keep the visible ` (url)` link suffix instead of a label-only link
/// that would swallow the URL.
pub(crate) fn hyperlinks_supported() -> bool {
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHE.get_or_init(detect_hyperlinks)
}

fn detect_hyperlinks() -> bool {
    if let Ok(value) = std::env::var("TILDE_HYPERLINKS") {
        match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => return true,
            "0" | "false" | "no" | "off" => return false,
            _ => {}
        }
    }
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let term = env("TERM").unwrap_or_default().to_ascii_lowercase();
    if env("TMUX").is_some() || term.starts_with("tmux") {
        return tmux_forwards_hyperlinks();
    }
    if term.starts_with("screen") {
        return false;
    }
    let program = env("TERM_PROGRAM").unwrap_or_default().to_ascii_lowercase();
    if matches!(
        program.as_str(),
        "kitty"
            | "ghostty"
            | "wezterm"
            | "warpterminal"
            | "iterm.app"
            | "vscode"
            | "zed"
            | "alacritty"
            | "herdr"
            | "rex"
    ) {
        return true;
    }
    if env("KITTY_WINDOW_ID").is_some()
        || env("GHOSTTY_RESOURCES_DIR").is_some()
        || env("WEZTERM_PANE").is_some()
        || env("WARP_SESSION_ID").is_some()
        || env("ITERM_SESSION_ID").is_some()
        || env("WT_SESSION").is_some()
        || env("ALACRITTY_WINDOW_ID").is_some()
        || env("KONSOLE_VERSION").is_some()
    {
        return true;
    }
    if term.contains("kitty")
        || term.contains("ghostty")
        || term.contains("wezterm")
        || term.contains("alacritty")
    {
        return true;
    }
    if env("VTE_VERSION")
        .and_then(|value| value.parse::<u32>().ok())
        .is_some_and(|version| version >= 5000)
    {
        return true;
    }
    false
}

fn tmux_forwards_hyperlinks() -> bool {
    let Ok(output) = Command::new("tmux")
        .args(["display-message", "-p", "#{client_termfeatures}"])
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&output.stdout)
        .split(',')
        .any(|feature| feature.trim() == "hyperlinks")
}

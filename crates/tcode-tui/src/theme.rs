//! Semantic color palette for the TUI.

use ratatui::style::{Color, Style};

/// Accent for interactive chrome: prompt marker, active spinner, tool labels
/// and bold headings.
pub const ACCENT: Color = Color::Cyan;
/// Bright variant of [`ACCENT`] for modal titles.
pub const ACCENT_BRIGHT: Color = Color::LightCyan;
/// Successful outcome.
pub const OK: Color = Color::Green;
/// Warnings, partial states and scroll indicators.
pub const WARN: Color = Color::Yellow;
/// Failures and errors.
pub const ERR: Color = Color::Red;
/// Secondary text: hints, tool output, captions and separators.
pub const MUTED: Color = Color::DarkGray;
/// Readable secondary content such as tool targets.
pub const SUBTLE: Color = Color::Gray;
/// Primary body text.
pub const TEXT: Color = Color::White;
/// Link spans inside markdown.
pub const LINK: Color = Color::LightBlue;
/// Foreground of inline code spans drawn on [`INLINE_CODE_BG`].
pub const INLINE_CODE_FG: Color = Color::Yellow;
/// Foreground drawn on accent- and warning-coloured highlights.
pub const ON_ACCENT: Color = Color::Black;

/// Surface behind the user's message block.
pub const USER_BG: Color = Color::Indexed(236);
/// Surface behind fenced code blocks.
pub const CODE_BG: Color = Color::Indexed(235);
/// Surface behind inline code spans.
pub const INLINE_CODE_BG: Color = Color::Indexed(236);
/// Elevated surface and foreground of the `/btw` modal.
pub const OVERLAY_BG: Color = Color::Indexed(237);
pub const OVERLAY_FG: Color = Color::Indexed(252);
/// Background of a selected transcript range.
pub const SELECTION_BG: Color = Color::Rgb(200, 200, 200);

pub fn accent() -> Style {
    Style::default().fg(ACCENT)
}

pub fn accent_bright() -> Style {
    Style::default().fg(ACCENT_BRIGHT)
}

pub fn ok() -> Style {
    Style::default().fg(OK)
}

pub fn warn() -> Style {
    Style::default().fg(WARN)
}

pub fn error() -> Style {
    Style::default().fg(ERR)
}

pub fn muted() -> Style {
    Style::default().fg(MUTED)
}

pub fn subtle() -> Style {
    Style::default().fg(SUBTLE)
}

pub fn text() -> Style {
    Style::default().fg(TEXT)
}

/// Selected row, active button or transient toast: dark text on accent.
pub fn selected() -> Style {
    Style::default().fg(ON_ACCENT).bg(ACCENT)
}

/// Hovered follow hint: dark text on warning colour.
pub fn selected_warn() -> Style {
    Style::default().fg(ON_ACCENT).bg(WARN)
}

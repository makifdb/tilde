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
/// Subtle background tint for added diff rows.
pub const DIFF_ADD_BG: Color = Color::Indexed(22);
/// Subtle background tint for removed diff rows.
pub const DIFF_DEL_BG: Color = Color::Indexed(52);
/// Foreground for added diff text and its gutter sign.
pub const DIFF_ADD_FG: Color = Color::LightGreen;
/// Foreground for removed diff text and its gutter sign.
pub const DIFF_DEL_FG: Color = Color::LightRed;
/// Syntax colors for fenced code blocks and highlighted diffs.
pub const SYNTAX_KEYWORD: Color = Color::Magenta;
pub const SYNTAX_STRING: Color = Color::Yellow;
pub const SYNTAX_FUNCTION: Color = Color::LightGreen;
pub const SYNTAX_TYPE: Color = Color::LightBlue;
pub const SYNTAX_NUMBER: Color = Color::LightYellow;
pub const SYNTAX_CONSTANT: Color = Color::LightMagenta;
pub const SYNTAX_ATTRIBUTE: Color = Color::LightCyan;
pub const SYNTAX_OPERATOR: Color = Color::LightRed;
pub const SYNTAX_PROPERTY: Color = Color::Cyan;
pub const SYNTAX_PUNCTUATION: Color = Color::Gray;
pub const SYNTAX_LABEL: Color = Color::LightCyan;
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

pub fn diff_add() -> Style {
    Style::default().fg(DIFF_ADD_FG)
}

pub fn diff_del() -> Style {
    Style::default().fg(DIFF_DEL_FG)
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

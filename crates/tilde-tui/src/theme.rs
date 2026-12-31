//! Semantic color palettes for the TUI.
//!
//! The active palette is per-thread state: the TUI renders on its own thread
//! and unit tests each run on their own thread, so `/theme` can switch colors
//! without cross-test interference.

use std::cell::{Cell, RefCell};

use ratatui::style::{Color, Style};

/// Every semantic color slot used by the TUI. The default dark palette keeps
/// the original tilde colors; light and contrast palettes override the same
/// slots and syntax colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub accent: Color,
    pub accent_bright: Color,
    pub ok: Color,
    pub warn: Color,
    pub err: Color,
    pub muted: Color,
    pub subtle: Color,
    pub text: Color,
    pub link: Color,
    pub inline_code_fg: Color,
    pub on_accent: Color,
    pub user_bg: Color,
    pub code_bg: Color,
    pub inline_code_bg: Color,
    pub diff_add_bg: Color,
    pub diff_del_bg: Color,
    pub diff_emphasis_add_bg: Color,
    pub diff_emphasis_del_bg: Color,
    pub diff_add_fg: Color,
    pub diff_del_fg: Color,
    pub syntax_keyword: Color,
    pub syntax_string: Color,
    pub syntax_function: Color,
    pub syntax_type: Color,
    pub syntax_number: Color,
    pub syntax_constant: Color,
    pub syntax_attribute: Color,
    pub syntax_operator: Color,
    pub syntax_property: Color,
    pub syntax_punctuation: Color,
    pub syntax_label: Color,
    pub overlay_bg: Color,
    pub overlay_fg: Color,
    pub selection_bg: Color,
}

/// Built-in theme names shown by `/theme` and accepted in config.
pub const THEME_NAMES: &[(&str, &str)] = &[
    (
        "auto",
        "Match the terminal background (COLORFGBG; dark fallback)",
    ),
    ("dark", "Default dark palette"),
    ("light", "Light terminal palette"),
    ("contrast", "High-contrast dark palette"),
];

const DARK: Palette = Palette {
    accent: Color::Cyan,
    accent_bright: Color::LightCyan,
    ok: Color::Green,
    warn: Color::Yellow,
    err: Color::Red,
    muted: Color::DarkGray,
    subtle: Color::Gray,
    text: Color::White,
    link: Color::LightBlue,
    inline_code_fg: Color::Yellow,
    on_accent: Color::Black,
    user_bg: Color::Indexed(236),
    code_bg: Color::Indexed(235),
    inline_code_bg: Color::Indexed(236),
    diff_add_bg: Color::Indexed(22),
    diff_del_bg: Color::Indexed(52),
    diff_emphasis_add_bg: Color::Indexed(28),
    diff_emphasis_del_bg: Color::Indexed(124),
    diff_add_fg: Color::LightGreen,
    diff_del_fg: Color::LightRed,
    syntax_keyword: Color::Magenta,
    syntax_string: Color::Yellow,
    syntax_function: Color::LightGreen,
    syntax_type: Color::LightBlue,
    syntax_number: Color::LightYellow,
    syntax_constant: Color::LightMagenta,
    syntax_attribute: Color::LightCyan,
    syntax_operator: Color::LightRed,
    syntax_property: Color::Cyan,
    syntax_punctuation: Color::Gray,
    syntax_label: Color::LightCyan,
    overlay_bg: Color::Indexed(237),
    overlay_fg: Color::Indexed(252),
    selection_bg: Color::Rgb(200, 200, 200),
};

const LIGHT: Palette = Palette {
    accent: Color::Blue,
    accent_bright: Color::Indexed(26),
    ok: Color::Indexed(28),
    warn: Color::Indexed(130),
    err: Color::Red,
    muted: Color::Indexed(243),
    subtle: Color::Indexed(240),
    text: Color::Black,
    link: Color::Blue,
    inline_code_fg: Color::Indexed(130),
    on_accent: Color::White,
    user_bg: Color::Indexed(254),
    code_bg: Color::Indexed(253),
    inline_code_bg: Color::Indexed(254),
    diff_add_bg: Color::Indexed(194),
    diff_del_bg: Color::Indexed(224),
    diff_emphasis_add_bg: Color::Indexed(157),
    diff_emphasis_del_bg: Color::Indexed(217),
    diff_add_fg: Color::Indexed(22),
    diff_del_fg: Color::Indexed(88),
    syntax_keyword: Color::Magenta,
    syntax_string: Color::Indexed(28),
    syntax_function: Color::Blue,
    syntax_type: Color::Indexed(25),
    syntax_number: Color::Indexed(130),
    syntax_constant: Color::Indexed(90),
    syntax_attribute: Color::Indexed(31),
    syntax_operator: Color::Indexed(160),
    syntax_property: Color::Indexed(24),
    syntax_punctuation: Color::Indexed(242),
    syntax_label: Color::Indexed(31),
    overlay_bg: Color::Indexed(255),
    overlay_fg: Color::Indexed(235),
    selection_bg: Color::Rgb(180, 200, 230),
};

const CONTRAST: Palette = Palette {
    accent: Color::LightCyan,
    accent_bright: Color::White,
    ok: Color::LightGreen,
    warn: Color::LightYellow,
    err: Color::LightRed,
    muted: Color::Gray,
    subtle: Color::Indexed(250),
    text: Color::White,
    link: Color::LightBlue,
    inline_code_fg: Color::LightYellow,
    on_accent: Color::Black,
    user_bg: Color::Indexed(234),
    code_bg: Color::Indexed(233),
    inline_code_bg: Color::Indexed(234),
    diff_add_bg: Color::Indexed(22),
    diff_del_bg: Color::Indexed(52),
    diff_emphasis_add_bg: Color::Indexed(28),
    diff_emphasis_del_bg: Color::Indexed(124),
    diff_add_fg: Color::LightGreen,
    diff_del_fg: Color::LightRed,
    syntax_keyword: Color::LightMagenta,
    syntax_string: Color::LightYellow,
    syntax_function: Color::LightGreen,
    syntax_type: Color::LightBlue,
    syntax_number: Color::LightYellow,
    syntax_constant: Color::LightMagenta,
    syntax_attribute: Color::LightCyan,
    syntax_operator: Color::LightRed,
    syntax_property: Color::LightCyan,
    syntax_punctuation: Color::White,
    syntax_label: Color::LightCyan,
    overlay_bg: Color::Indexed(235),
    overlay_fg: Color::White,
    selection_bg: Color::Rgb(255, 255, 255),
};

thread_local! {
    static CURRENT: Cell<&'static Palette> = const { Cell::new(&DARK) };
    static CURRENT_NAME: RefCell<&'static str> = const { RefCell::new("dark") };
    static GENERATION: Cell<u64> = const { Cell::new(0) };
}

fn palette() -> &'static Palette {
    CURRENT.with(Cell::get)
}

/// Canonical theme name accepted by config and `/theme`.
pub fn parse_theme_name(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto" => Some("auto"),
        "dark" => Some("dark"),
        "light" => Some("light"),
        "contrast" | "high-contrast" | "high_contrast" => Some("contrast"),
        _ => None,
    }
}

fn terminal_prefers_light() -> bool {
    if let Ok(value) = std::env::var("COLORFGBG") {
        if let Some(background) = value
            .rsplit(';')
            .next()
            .and_then(|part| part.trim().parse::<u8>().ok())
        {
            return background >= 7;
        }
    }
    false
}

/// Resolves `auto` against the terminal background (`COLORFGBG`, dark
/// fallback). Returns the concrete palette name (`dark`, `light`, `contrast`).
pub fn resolve_theme_name(name: &str) -> &'static str {
    match parse_theme_name(name).unwrap_or("dark") {
        "light" => "light",
        "contrast" => "contrast",
        "auto" if terminal_prefers_light() => "light",
        _ => "dark",
    }
}

/// Applies a theme on the current thread and returns the concrete palette
/// name. Increments [`generation`] whenever the active palette changes so
/// syntax-highlighting and layout caches can invalidate.
pub fn set_theme(name: &str) -> &'static str {
    let resolved = resolve_theme_name(name);
    let next: &'static Palette = match resolved {
        "light" => &LIGHT,
        "contrast" => &CONTRAST,
        _ => &DARK,
    };
    let changed = CURRENT.with(|cell| {
        let previous = cell.get();
        cell.set(next);
        !std::ptr::eq(previous, next)
    });
    CURRENT_NAME.with(|current| *current.borrow_mut() = resolved);
    if changed {
        GENERATION.with(|generation| generation.set(generation.get().wrapping_add(1)));
    }
    resolved
}

/// Concrete palette name currently applied on this thread.
pub fn current_theme_name() -> &'static str {
    CURRENT_NAME.with(|current| *current.borrow())
}

/// Monotonic counter bumped whenever the active palette changes.
pub fn generation() -> u64 {
    GENERATION.with(Cell::get)
}

pub fn accent() -> Style {
    Style::default().fg(accent_color())
}

pub fn accent_bright() -> Style {
    Style::default().fg(accent_bright_color())
}

pub fn ok() -> Style {
    Style::default().fg(ok_color())
}

pub fn warn() -> Style {
    Style::default().fg(warn_color())
}

pub fn error() -> Style {
    Style::default().fg(error_color())
}

pub fn diff_add() -> Style {
    Style::default().fg(diff_add_fg())
}

pub fn diff_del() -> Style {
    Style::default().fg(diff_del_fg())
}

pub fn muted() -> Style {
    Style::default().fg(muted_color())
}

pub fn subtle() -> Style {
    Style::default().fg(subtle_color())
}

pub fn text() -> Style {
    Style::default().fg(text_color())
}

/// Selected row, active button or transient toast: dark text on accent.
pub fn selected() -> Style {
    Style::default().fg(on_accent()).bg(accent_color())
}

/// Hovered follow hint: dark text on warning colour.
pub fn selected_warn() -> Style {
    Style::default().fg(on_accent()).bg(warn_color())
}

pub fn accent_color() -> Color {
    palette().accent
}
pub fn accent_bright_color() -> Color {
    palette().accent_bright
}
pub fn ok_color() -> Color {
    palette().ok
}
pub fn warn_color() -> Color {
    palette().warn
}
pub fn error_color() -> Color {
    palette().err
}
pub fn muted_color() -> Color {
    palette().muted
}
pub fn subtle_color() -> Color {
    palette().subtle
}
pub fn text_color() -> Color {
    palette().text
}
pub fn link_color() -> Color {
    palette().link
}
pub fn inline_code_fg() -> Color {
    palette().inline_code_fg
}
pub fn on_accent() -> Color {
    palette().on_accent
}
pub fn user_bg() -> Color {
    palette().user_bg
}
pub fn code_bg() -> Color {
    palette().code_bg
}
pub fn inline_code_bg() -> Color {
    palette().inline_code_bg
}
pub fn diff_add_bg() -> Color {
    palette().diff_add_bg
}
pub fn diff_del_bg() -> Color {
    palette().diff_del_bg
}
pub fn diff_emphasis_add_bg() -> Color {
    palette().diff_emphasis_add_bg
}
pub fn diff_emphasis_del_bg() -> Color {
    palette().diff_emphasis_del_bg
}
pub fn diff_add_fg() -> Color {
    palette().diff_add_fg
}
pub fn diff_del_fg() -> Color {
    palette().diff_del_fg
}
pub fn syntax_keyword() -> Color {
    palette().syntax_keyword
}
pub fn syntax_string() -> Color {
    palette().syntax_string
}
pub fn syntax_function() -> Color {
    palette().syntax_function
}
pub fn syntax_type() -> Color {
    palette().syntax_type
}
pub fn syntax_number() -> Color {
    palette().syntax_number
}
pub fn syntax_constant() -> Color {
    palette().syntax_constant
}
pub fn syntax_attribute() -> Color {
    palette().syntax_attribute
}
pub fn syntax_operator() -> Color {
    palette().syntax_operator
}
pub fn syntax_property() -> Color {
    palette().syntax_property
}
pub fn syntax_punctuation() -> Color {
    palette().syntax_punctuation
}
pub fn syntax_label() -> Color {
    palette().syntax_label
}
pub fn overlay_bg() -> Color {
    palette().overlay_bg
}
pub fn overlay_fg() -> Color {
    palette().overlay_fg
}
pub fn selection_bg() -> Color {
    palette().selection_bg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_palettes_are_distinct_and_parseable() {
        assert_eq!(parse_theme_name("auto"), Some("auto"));
        assert_eq!(parse_theme_name("light"), Some("light"));
        assert_eq!(parse_theme_name("high-contrast"), Some("contrast"));
        assert_eq!(parse_theme_name("bogus"), None);

        let dark = set_theme("dark");
        assert_eq!(dark, "dark");
        assert_eq!(accent_color(), Color::Cyan);
        assert_eq!(user_bg(), Color::Indexed(236));
        let initial_generation = generation();

        let light = set_theme("light");
        assert_eq!(light, "light");
        assert_eq!(current_theme_name(), "light");
        assert_eq!(accent_color(), Color::Blue);
        assert_ne!(user_bg(), Color::Indexed(236));
        assert!(generation() > initial_generation);

        let contrast = set_theme("contrast");
        assert_eq!(contrast, "contrast");
        assert_eq!(syntax_keyword(), Color::LightMagenta);
        let unchanged = generation();
        set_theme("contrast");
        assert_eq!(generation(), unchanged);

        set_theme("dark");
        assert_eq!(syntax_keyword(), Color::Magenta);
    }
}

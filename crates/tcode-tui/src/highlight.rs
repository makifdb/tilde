//! Syntax highlighting for fenced code blocks and diff rows.
//!
//! Uses syntect's TextMate/Sublime grammars (the same model as `bat`, and the
//! Rust counterpart to Pi's highlight.js setup): every syntax emits standard
//! scopes and one shared scope-to-palette table maps them to the TUI theme.
//! Unknown languages and oversized blocks fall back to plain text.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::sync::OnceLock;

use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use syntect::easy::HighlightLines;
use syntect::highlighting::{
    Color as SyntectColor, ScopeSelectors, Style as SyntectStyle, StyleModifier, Theme, ThemeItem,
    ThemeSettings,
};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

use crate::diff::{DiffHunk, DiffKind};
use crate::theme;

/// Blocks larger than this are left unstyled so streaming stays responsive.
const MAX_BYTES: usize = 16 * 1024;
const MAX_LINES: usize = 400;

/// Palette slots encoded as sentinel RGB values in the syntect theme. Scope
/// matching stays entirely inside syntect; only the final palette lookup is
/// ours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Palette {
    Default = 0,
    Comment = 1,
    String = 2,
    Special = 3,
    Escape = 4,
    Keyword = 5,
    Function = 6,
    Type = 7,
    Property = 8,
    Number = 9,
    Constant = 10,
    Attribute = 11,
    Operator = 12,
    Punctuation = 13,
    Label = 14,
}

/// Shared scope-to-palette table, modeled on the highlight.js class list Pi
/// maps to its theme. Syntect resolves the most specific matching scope, so
/// narrow entries (`keyword.operator`, `constant.character.escape`) win over
/// broad prefixes (`keyword`, `constant`).
const SCOPE_RULES: &[(&str, Palette)] = &[
    ("comment, punctuation.definition.comment", Palette::Comment),
    (
        "string.regexp, string.special, constant.other.color, support.constant.color",
        Palette::Special,
    ),
    ("string, punctuation.definition.string", Palette::String),
    ("constant.character.escape", Palette::Escape),
    (
        "constant.numeric, constant.language, constant.character.numeric",
        Palette::Number,
    ),
    ("constant, support.constant", Palette::Constant),
    ("variable.language", Palette::Constant),
    (
        "variable.other.property, variable.other.member, variable.other.object.property, variable.other.enummember, variable.other.key, support.type.property-name, support.type.vendored.property-name, meta.object-literal.key",
        Palette::Property,
    ),
    (
        "meta.mapping.key string, meta.mapping.key punctuation.definition.string",
        Palette::Property,
    ),
    (
        "entity.other.attribute-name, meta.attribute, entity.other.attribute",
        Palette::Attribute,
    ),
    ("entity.name.tag, support.class.component", Palette::Type),
    (
        "entity.name.function, support.function, variable.function, entity.name.function-call, meta.function-call.generic",
        Palette::Function,
    ),
    (
        "entity.name.type, entity.name.class, entity.name.struct, entity.name.enum, entity.name.interface, entity.name.trait, entity.name.impl, entity.other.inherited-class, support.type, support.class, entity.name.namespace, entity.name.module, storage.type.primitive",
        Palette::Type,
    ),
    (
        "keyword, storage, keyword.control, keyword.declaration",
        Palette::Keyword,
    ),
    (
        "keyword.operator, keyword.operator.assignment, keyword.operator.arithmetic, keyword.operator.logical",
        Palette::Operator,
    ),
    (
        "entity.name.label, constant.other.label, entity.other.label, storage.modifier.lifetime",
        Palette::Label,
    ),
    (
        "meta.preprocessor, meta.import, meta.include",
        Palette::Keyword,
    ),
    (
        "punctuation, meta.brace, meta.delimiter",
        Palette::Punctuation,
    ),
];

impl Palette {
    fn from_color(color: SyntectColor) -> Self {
        match color.r {
            1 => Self::Comment,
            2 => Self::String,
            3 => Self::Special,
            4 => Self::Escape,
            5 => Self::Keyword,
            6 => Self::Function,
            7 => Self::Type,
            8 => Self::Property,
            9 => Self::Number,
            10 => Self::Constant,
            11 => Self::Attribute,
            12 => Self::Operator,
            13 => Self::Punctuation,
            14 => Self::Label,
            _ => Self::Default,
        }
    }

    fn color(self) -> SyntectColor {
        SyntectColor {
            r: self as u8,
            g: 0,
            b: 0,
            a: 255,
        }
    }

    fn style(self) -> Style {
        match self {
            Self::Default => Style::default(),
            Self::Comment => Style::default()
                .fg(theme::muted_color())
                .add_modifier(Modifier::ITALIC),
            Self::String => Style::default().fg(theme::syntax_string()),
            Self::Special => Style::default().fg(theme::syntax_attribute()),
            Self::Escape | Self::Label => Style::default().fg(theme::syntax_label()),
            Self::Keyword => Style::default().fg(theme::syntax_keyword()),
            Self::Function => Style::default().fg(theme::syntax_function()),
            Self::Type => Style::default().fg(theme::syntax_type()),
            Self::Property => Style::default().fg(theme::syntax_property()),
            Self::Number => Style::default().fg(theme::syntax_number()),
            Self::Constant => Style::default().fg(theme::syntax_constant()),
            Self::Attribute => Style::default().fg(theme::syntax_attribute()),
            Self::Operator => Style::default().fg(theme::syntax_operator()),
            Self::Punctuation => Style::default().fg(theme::syntax_punctuation()),
        }
    }
}

fn syntax_set() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(two_face::syntax::extra_newlines)
}

fn highlight_theme() -> &'static Theme {
    static THEME: OnceLock<Theme> = OnceLock::new();
    THEME.get_or_init(|| {
        let scopes = SCOPE_RULES
            .iter()
            .map(|(selectors, palette)| ThemeItem {
                scope: selectors
                    .parse::<ScopeSelectors>()
                    .expect("valid highlight scope selectors"),
                style: StyleModifier {
                    foreground: Some(palette.color()),
                    background: None,
                    font_style: None,
                },
            })
            .collect();
        Theme {
            name: Some("tcode".to_string()),
            author: None,
            settings: ThemeSettings {
                foreground: Some(Palette::Default.color()),
                background: Some(Palette::Default.color()),
                ..ThemeSettings::default()
            },
            scopes,
        }
    })
}

fn syntax_token(word: &str) -> &str {
    match word {
        "rs" => "rust",
        "py" => "python",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "ts" | "tsx" => "typescript",
        "golang" => "go",
        "sh" | "zsh" | "shell" => "bash",
        "jsonc" | "json5" => "json",
        "htm" | "xhtml" => "html",
        "yml" => "yaml",
        "md" => "markdown",
        "c++" => "cpp",
        "c#" | "csharp" => "cs",
        "rb" => "ruby",
        "kt" => "kotlin",
        "proto" => "protobuf",
        "tf" => "terraform",
        "make" => "makefile",
        _ => word,
    }
}

/// Resolves a fence language token or a file path to a bundled syntax.
fn resolve(spec: &str) -> Option<&'static SyntaxReference> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let set = syntax_set();
    let token = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let lower = token.to_ascii_lowercase();
    let first = lower.split_whitespace().next().unwrap_or("");
    if let Some(syntax) = set.find_syntax_by_token(syntax_token(first)) {
        return Some(syntax);
    }
    let extension = lower.rsplit('.').next()?;
    if extension != lower {
        return set.find_syntax_by_token(syntax_token(extension));
    }
    None
}

fn map_style(style: SyntectStyle) -> Style {
    Palette::from_color(style.foreground).style()
}

fn push_span(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut() {
        if last.style == style {
            last.content.to_mut().push_str(text);
            return;
        }
    }
    spans.push(Span::styled(text.to_string(), style));
}

fn run_highlight(syntax: &SyntaxReference, text: &str) -> Option<Vec<Vec<Span<'static>>>> {
    let set = syntax_set();
    let theme = highlight_theme();
    let mut highlighter = HighlightLines::new(syntax, theme);
    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    for line in LinesWithEndings::from(text) {
        let ranges = highlighter.highlight_line(line, set).ok()?;
        for (style, piece) in ranges {
            let style = map_style(style);
            let mut parts = piece.split('\n');
            if let Some(first) = parts.next() {
                push_span(&mut current, first, style);
            }
            for part in parts {
                lines.push(std::mem::take(&mut current));
                push_span(&mut current, part, style);
            }
        }
    }
    lines.push(current);
    Some(lines)
}

const CACHE_CAPACITY: usize = 32;

struct HighlightEntry {
    hash: u64,
    language: String,
    text: String,
    lines: Vec<Vec<Span<'static>>>,
}

type HighlightCache = RefCell<VecDeque<HighlightEntry>>;

thread_local! {
    /// Small per-thread LRU of highlighted blocks keyed by language + source.
    /// Resize, scroll and repeated frames then reuse the syntax work.
    static HIGHLIGHT_CACHE: HighlightCache = const { RefCell::new(VecDeque::new()) };
}

fn cache_hash(language: &str, text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    theme::generation().hash(&mut hasher);
    language.hash(&mut hasher);
    text.hash(&mut hasher);
    hasher.finish()
}

fn cache_lookup(hash: u64, language: &str, text: &str) -> Option<Vec<Vec<Span<'static>>>> {
    HIGHLIGHT_CACHE.with(|cell| {
        let cache = cell.borrow();
        cache
            .iter()
            .find(|entry| entry.hash == hash && entry.language == language && entry.text == text)
            .map(|entry| entry.lines.clone())
    })
}

fn cache_store(hash: u64, language: &str, text: &str, lines: &[Vec<Span<'static>>]) {
    HIGHLIGHT_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(position) = cache.iter().position(|entry| {
            entry.hash == hash && entry.language == language && entry.text == text
        }) {
            cache.remove(position);
        }
        while cache.len() >= CACHE_CAPACITY {
            cache.pop_back();
        }
        cache.push_front(HighlightEntry {
            hash,
            language: language.to_string(),
            text: text.to_string(),
            lines: lines.to_vec(),
        });
    });
}

/// Highlights `text` and returns one styled span list per source line.
/// Returns `None` when the language is unsupported or the block is too large.
pub(crate) fn highlight_lines(
    text: &str,
    language: Option<&str>,
) -> Option<Vec<Vec<Span<'static>>>> {
    let syntax = language.and_then(resolve)?;
    if text.len() > MAX_BYTES || text.lines().count() > MAX_LINES {
        return None;
    }
    run_highlight(syntax, text)
}

/// Like [`highlight_lines`] but never gives up on a large block: the prefix
/// within the size/line budget is highlighted (and cached), the remainder is
/// returned as plain spans so long streamed code blocks still get some color.
pub(crate) fn highlight_code_lines(
    text: &str,
    language: Option<&str>,
) -> Option<Vec<Vec<Span<'static>>>> {
    let syntax = language.and_then(resolve)?;
    let normalized = language.unwrap_or("").trim().to_ascii_lowercase();
    let all_lines: Vec<&str> = text.split('\n').collect();
    let mut take = all_lines.len().min(MAX_LINES);
    let mut bytes = 0usize;
    for (index, line) in all_lines.iter().take(take).enumerate() {
        let line_bytes = line.len() + usize::from(index > 0);
        if bytes + line_bytes > MAX_BYTES {
            take = index.max(1).min(take);
            break;
        }
        bytes += line_bytes;
    }
    let prefix = all_lines[..take].join("\n");
    let hash = cache_hash(&normalized, &prefix);
    let mut lines = match cache_lookup(hash, &normalized, &prefix) {
        Some(lines) => lines,
        None => {
            let lines = run_highlight(syntax, &prefix)?;
            if lines.len() != take {
                return None;
            }
            cache_store(hash, &normalized, &prefix, &lines);
            lines
        }
    };
    for raw in all_lines.iter().skip(take) {
        if raw.is_empty() {
            lines.push(Vec::new());
        } else {
            lines.push(vec![Span::raw((*raw).to_string())]);
        }
    }
    Some(lines)
}

/// Highlights all rows of a diff hunk together so multi-line strings and
/// block comments keep their parser state. Falls back to plain spans.
///
/// Removed rows describe the pre-edit file and added rows the post-edit file,
/// so they are highlighted as two streams: sharing one stream lets an
/// unterminated token on a removed line bleed into every added line after it.
pub(crate) fn highlight_hunk(hunk: &DiffHunk, language: Option<&str>) -> Vec<Vec<Span<'static>>> {
    let plain = || {
        hunk.rows
            .iter()
            .map(|row| vec![Span::raw(row.text.clone())])
            .collect::<Vec<_>>()
    };
    let Some(language) = language else {
        return plain();
    };
    let mut old_source = String::new();
    let mut old_rows: Vec<usize> = Vec::new();
    let mut new_source = String::new();
    let mut new_rows: Vec<usize> = Vec::new();
    for (index, row) in hunk.rows.iter().enumerate() {
        if row.kind != DiffKind::Added {
            if !old_rows.is_empty() {
                old_source.push('\n');
            }
            old_source.push_str(&row.text);
            old_rows.push(index);
        }
        if row.kind != DiffKind::Removed {
            if !new_rows.is_empty() {
                new_source.push('\n');
            }
            new_source.push_str(&row.text);
            new_rows.push(index);
        }
    }
    let mut out = plain();
    for (source, rows) in [(&old_source, &old_rows), (&new_source, &new_rows)] {
        let Some(lines) = highlight_lines(source, Some(language)) else {
            continue;
        };
        if lines.len() != rows.len() {
            continue;
        }
        for (line, &row_index) in lines.into_iter().zip(rows) {
            out[row_index] = line;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{parse_detail, ParsedDetail};

    fn span_color(lines: &[Vec<Span<'static>>], token: &str) -> Option<ratatui::style::Color> {
        lines
            .iter()
            .flatten()
            .find(|span| span.content.contains(token))
            .and_then(|span| span.style.fg)
    }

    #[test]
    fn highlights_rust_keywords_and_strings() {
        let lines = highlight_lines("fn main() {\n    let s = \"hi\";\n}", Some("rust"))
            .expect("highlight");
        assert_eq!(lines.len(), 3);
        assert_eq!(span_color(&lines, "fn"), Some(theme::syntax_keyword()));
        assert_eq!(span_color(&lines, "let"), Some(theme::syntax_keyword()));
        assert_eq!(span_color(&lines, "\"hi\""), Some(theme::syntax_string()));
    }

    #[test]
    fn resolves_extensions_and_fence_tokens() {
        let name = |spec: &str| resolve(spec).map(|syntax| syntax.name.as_str());
        assert_eq!(name("rust"), Some("Rust"));
        assert_eq!(name("crates/x/src/lib.rs"), Some("Rust"));
        assert_eq!(name("src/app.tsx"), Some("TypeScript"));
        assert_eq!(name("bash"), Some("Bourne Again Shell (bash)"));
        assert_eq!(name("Cargo.toml"), Some("TOML"));
        assert_eq!(name("package.json"), Some("JSON"));
        assert_eq!(name("index.html"), Some("HTML"));
        assert_eq!(name("styles.css"), Some("CSS"));
        assert_eq!(name("config.yml"), Some("YAML"));
        assert_eq!(name("unknown-lang"), None);
    }

    #[test]
    fn every_supported_language_highlights() {
        for (token, source) in [
            ("rust", "fn main() {}"),
            ("python", "def f():\n    return 1"),
            ("javascript", "function f() { return 1; }"),
            ("jsx", "const x = <div>hi</div>;"),
            ("typescript", "function f(x: number): number { return x; }"),
            ("tsx", "const x = <div>hi</div>;"),
            ("go", "func main() {}"),
            ("bash", "echo hi"),
            ("json", "{\"a\": 1}"),
            ("toml", "name = \"x\""),
            ("html", "<div class=\"x\">hi</div>"),
            ("css", "a { color: red; }"),
            ("yaml", "name: value\nitems:\n  - one"),
            ("markdown", "# Title\n\n**bold**"),
            ("sql", "SELECT id FROM users WHERE id = 1;"),
            ("java", "class A { int f() { return 1; } }"),
            ("c", "int main(void) { return 0; }"),
            ("cpp", "int main() { return 0; }"),
            ("csharp", "class A { int F() => 1; }"),
            ("ruby", "def f\n  1\nend"),
            ("php", "<?php echo \"hi\";"),
            ("dockerfile", "FROM alpine\nRUN echo hi"),
        ] {
            let lines = highlight_lines(source, Some(token))
                .unwrap_or_else(|| panic!("missing highlighter for {token}"));
            assert!(!lines.is_empty(), "{token}");
        }
    }

    #[test]
    fn unknown_language_and_oversized_blocks_fall_back() {
        assert!(highlight_lines("fn main() {}", Some("nope")).is_none());
        let huge = "a".repeat(MAX_BYTES + 1);
        assert!(highlight_lines(&huge, Some("rust")).is_none());
    }

    #[test]
    fn highlights_diff_hunks_by_row_and_falls_back_on_mismatch() {
        let detail = "--- before\n+++ after\n@@ -1,1 +1,1 @@\n-fn old() {}\n+fn new() {}\n";
        let ParsedDetail::Diff(diff) = parse_detail(detail) else {
            panic!("expected diff");
        };
        let lines = highlight_hunk(&diff.hunks[0], Some("src/a.rs"));
        assert_eq!(lines.len(), 2);
        assert!(lines[0]
            .iter()
            .any(|span| span.style.fg == Some(theme::syntax_keyword())));
        let plain = highlight_hunk(&diff.hunks[0], None);
        assert_eq!(plain.len(), 2);
        assert!(plain
            .iter()
            .all(|row| row.iter().all(|span| span.style.fg.is_none())));
    }

    #[test]
    fn removed_and_added_rows_highlight_as_separate_streams() {
        // An unterminated string on a removed line must not bleed into the
        // added lines that follow it.
        let detail =
            "--- before\n+++ after\n@@ -1,3 +1,3 @@\n-let s = \"oops;\n+let t = 1;\n let u = 2;\n";
        let ParsedDetail::Diff(diff) = parse_detail(detail) else {
            panic!("expected diff");
        };
        let lines = highlight_hunk(&diff.hunks[0], Some("src/a.rs"));
        assert_eq!(lines.len(), 3);
        let color = |row: usize, needle: &str| {
            lines[row]
                .iter()
                .find(|span| span.content.contains(needle))
                .and_then(|span| span.style.fg)
        };
        // The removed line's string is colored; the added line's number is a
        // number, not still-inside-a-string.
        assert_eq!(color(0, "\"oops;"), Some(theme::syntax_string()));
        assert_eq!(color(1, "1"), Some(theme::syntax_number()));
        assert_eq!(color(2, "2"), Some(theme::syntax_number()));
    }

    #[test]
    fn code_lines_highlight_a_long_prefix_and_cache_repeats() {
        let source = (0..450)
            .map(|index| format!("let x{index} = {index};"))
            .collect::<Vec<_>>()
            .join("\n");
        let first = highlight_code_lines(&source, Some("rust")).expect("highlight");
        assert_eq!(first.len(), 450);
        assert!(first[0]
            .iter()
            .any(|span| span.content.contains("let")
                && span.style.fg == Some(theme::syntax_keyword())));
        assert!(first[449].iter().all(|span| span.style.fg.is_none()));
        let cached = highlight_code_lines(&source, Some("rust")).expect("cached");
        assert_eq!(cached, first);
    }

    #[test]
    fn styles_operators_punctuation_properties_and_labels() {
        let source = "fn f<'a>(s: &'a S) -> i32 {\n    let x = s.field + 1;\n    x\n}";
        let lines = highlight_lines(source, Some("rust")).expect("highlight");
        let color = |token: &str| {
            lines
                .iter()
                .flatten()
                .find(|span| span.content == token)
                .and_then(|span| span.style.fg)
                .unwrap_or_else(|| panic!("missing token {token:?}"))
        };
        assert_eq!(color("fn"), theme::syntax_keyword());
        assert_eq!(color("f"), theme::syntax_function());
        assert_eq!(color("'a"), theme::syntax_label());
        assert_eq!(color("+"), theme::syntax_operator());
        assert_eq!(color("="), theme::syntax_operator());
        assert_eq!(color("{"), theme::syntax_punctuation());
        assert_eq!(color("1"), theme::syntax_number());
    }

    #[test]
    fn typescript_highlights_js_constructs() {
        let lines = highlight_lines(
            "const total: number = 1 + 2; // note\nconst s = \"hi\";",
            Some("typescript"),
        )
        .expect("highlight");
        let find = |token: &str| {
            lines
                .iter()
                .flatten()
                .find(|span| span.content.contains(token))
                .unwrap_or_else(|| panic!("missing token {token:?}"))
        };
        assert_eq!(find("const").style.fg, Some(theme::syntax_keyword()));
        assert_eq!(find("=").style.fg, Some(theme::syntax_operator()));
        assert_eq!(find("1").style.fg, Some(theme::syntax_number()));
        assert_eq!(find("\"hi\"").style.fg, Some(theme::syntax_string()));
        assert_eq!(find("// note").style.fg, Some(theme::muted_color()));
    }

    #[test]
    fn json_styles_keys_values_and_punctuation() {
        let lines =
            highlight_lines("{\"key\": \"value\", \"n\": 1}", Some("json")).expect("highlight");
        let find = |needle: &str| {
            lines
                .iter()
                .flatten()
                .find(|span| span.content.contains(needle))
                .unwrap_or_else(|| panic!("missing token {needle:?}"))
        };
        assert_eq!(find("\"key\"").style.fg, Some(theme::syntax_property()));
        assert_eq!(find("\"value\"").style.fg, Some(theme::syntax_string()));
        assert_eq!(find("{").style.fg, Some(theme::syntax_punctuation()));
        assert_eq!(find("1").style.fg, Some(theme::syntax_number()));
    }

    #[test]
    fn css_and_html_use_semantic_scopes() {
        let css = highlight_lines("a.x { color: red; margin: 2px; }", Some("css"))
            .expect("css highlight");
        let color = |token: &str| {
            css.iter()
                .flatten()
                .find(|span| span.content.contains(token))
                .and_then(|span| span.style.fg)
                .unwrap_or_else(|| panic!("missing css token {token:?}"))
        };
        assert_eq!(color("a"), theme::syntax_type());
        assert_eq!(color("x"), theme::syntax_attribute());
        assert_eq!(color("color"), theme::syntax_property());
        assert_eq!(color("2"), theme::syntax_number());

        let html =
            highlight_lines("<div class=\"x\">hi</div>", Some("html")).expect("html highlight");
        let color = |token: &str| {
            html.iter()
                .flatten()
                .find(|span| span.content.contains(token))
                .and_then(|span| span.style.fg)
                .unwrap_or_else(|| panic!("missing html token {token:?}"))
        };
        assert_eq!(color("div"), theme::syntax_type());
        assert_eq!(color("class"), theme::syntax_attribute());
        assert_eq!(color("x"), theme::syntax_string());
    }
}

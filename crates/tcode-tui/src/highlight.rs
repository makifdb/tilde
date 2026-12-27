//! Tree-sitter syntax highlighting for fenced code blocks and diff rows.
//!
//! Uses the grammar crates already linked by `tcode-tools`; unknown languages
//! and oversized blocks fall back to plain text.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::sync::OnceLock;

use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use tree_sitter::Language;
use tree_sitter_highlight::{Highlight, HighlightConfiguration, HighlightEvent, Highlighter};

use crate::diff::DiffHunk;
use crate::theme;

/// Blocks larger than this are left unstyled so streaming stays responsive.
const MAX_BYTES: usize = 16 * 1024;
const MAX_LINES: usize = 400;

/// Recognized capture names, in the order `Highlight` indexes refer to.
const CAPTURE_NAMES: &[&str] = &[
    "comment",
    "string",
    "escape",
    "keyword",
    "function",
    "type",
    "constructor",
    "module",
    "number",
    "boolean",
    "constant",
    "attribute",
    "tag",
    "property",
    "operator",
    "punctuation",
    "variable",
];

fn capture_style(name: &str) -> Style {
    match name {
        "comment" => Style::default()
            .fg(theme::MUTED)
            .add_modifier(Modifier::ITALIC),
        "string" => Style::default().fg(theme::SYNTAX_STRING),
        "escape" => Style::default().fg(theme::SYNTAX_NUMBER),
        "keyword" => Style::default().fg(theme::SYNTAX_KEYWORD),
        "function" => Style::default().fg(theme::SYNTAX_FUNCTION),
        "type" | "constructor" | "module" | "property" => Style::default().fg(theme::SYNTAX_TYPE),
        "number" | "boolean" => Style::default().fg(theme::SYNTAX_NUMBER),
        "constant" => Style::default().fg(theme::SYNTAX_CONSTANT),
        "attribute" | "tag" => Style::default().fg(theme::SYNTAX_ATTRIBUTE),
        _ => Style::default(),
    }
}

fn style_for_capture(index: usize) -> Style {
    CAPTURE_NAMES
        .get(index)
        .copied()
        .map(capture_style)
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LanguageId {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Tsx,
    Go,
    Bash,
}

fn language_word(word: &str) -> Option<LanguageId> {
    match word {
        "rs" | "rust" => Some(LanguageId::Rust),
        "py" | "python" => Some(LanguageId::Python),
        "js" | "javascript" | "jsx" | "mjs" | "cjs" => Some(LanguageId::JavaScript),
        "ts" | "typescript" => Some(LanguageId::TypeScript),
        "tsx" => Some(LanguageId::Tsx),
        "go" | "golang" => Some(LanguageId::Go),
        "sh" | "bash" | "zsh" | "shell" => Some(LanguageId::Bash),
        _ => None,
    }
}

/// Resolves a fence language token or a file path to a supported grammar.
fn resolve(spec: &str) -> Option<LanguageId> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let token = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let lower = token.to_ascii_lowercase();
    if let Some(id) = lower.split_whitespace().next().and_then(language_word) {
        return Some(id);
    }
    let extension = lower.rsplit('.').next()?;
    language_word(extension)
}

fn build(language: Language, name: &str, query: &str) -> Option<HighlightConfiguration> {
    let mut config = HighlightConfiguration::new(language, name, query, "", "").ok()?;
    config.configure(CAPTURE_NAMES);
    Some(config)
}

macro_rules! language_config {
    ($language:expr, $name:expr, $query:expr) => {{
        static CONFIG: OnceLock<Option<HighlightConfiguration>> = OnceLock::new();
        CONFIG
            .get_or_init(|| build($language, $name, $query))
            .as_ref()
    }};
}

impl LanguageId {
    fn config(self) -> Option<&'static HighlightConfiguration> {
        match self {
            Self::Rust => language_config!(
                tree_sitter_rust::LANGUAGE.into(),
                "rust",
                tree_sitter_rust::HIGHLIGHTS_QUERY
            ),
            Self::Python => language_config!(
                tree_sitter_python::LANGUAGE.into(),
                "python",
                tree_sitter_python::HIGHLIGHTS_QUERY
            ),
            Self::JavaScript => language_config!(
                tree_sitter_javascript::LANGUAGE.into(),
                "javascript",
                tree_sitter_javascript::HIGHLIGHT_QUERY
            ),
            Self::TypeScript => language_config!(
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                "typescript",
                tree_sitter_typescript::HIGHLIGHTS_QUERY
            ),
            Self::Tsx => language_config!(
                tree_sitter_typescript::LANGUAGE_TSX.into(),
                "tsx",
                tree_sitter_typescript::HIGHLIGHTS_QUERY
            ),
            Self::Go => language_config!(
                tree_sitter_go::LANGUAGE.into(),
                "go",
                tree_sitter_go::HIGHLIGHTS_QUERY
            ),
            Self::Bash => language_config!(
                tree_sitter_bash::LANGUAGE.into(),
                "bash",
                tree_sitter_bash::HIGHLIGHT_QUERY
            ),
        }
    }
}

thread_local! {
    static HIGHLIGHTER: RefCell<Highlighter> = RefCell::new(Highlighter::new());
}

const CACHE_CAPACITY: usize = 32;

type HighlightCache = RefCell<VecDeque<(u64, String, Vec<Vec<Span<'static>>>)>>;

thread_local! {
    /// Small per-thread LRU of highlighted blocks keyed by language + source.
    /// Resize, scroll and repeated frames then reuse the tree-sitter work.
    static HIGHLIGHT_CACHE: HighlightCache = const { RefCell::new(VecDeque::new()) };
}

fn cache_key(language: &str, text: &str) -> (u64, String) {
    let key = format!("{language}\0{text}");
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    (hasher.finish(), key)
}

fn cache_lookup(hash: u64, key: &str) -> Option<Vec<Vec<Span<'static>>>> {
    HIGHLIGHT_CACHE.with(|cell| {
        let cache = cell.borrow();
        cache
            .iter()
            .find(|(cached_hash, cached_key, _)| *cached_hash == hash && cached_key == key)
            .map(|(_, _, lines)| lines.clone())
    })
}

fn cache_store(hash: u64, key: String, lines: &[Vec<Span<'static>>]) {
    HIGHLIGHT_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(position) = cache
            .iter()
            .position(|(cached_hash, cached_key, _)| *cached_hash == hash && cached_key == &key)
        {
            cache.remove(position);
        }
        while cache.len() >= CACHE_CAPACITY {
            cache.pop_back();
        }
        cache.push_front((hash, key, lines.to_vec()));
    });
}

fn run_highlight(config: &HighlightConfiguration, text: &str) -> Option<Vec<Vec<Span<'static>>>> {
    HIGHLIGHTER.with(|cell| {
        let mut highlighter = cell.borrow_mut();
        let events = highlighter
            .highlight(config, text.as_bytes(), None, |_| None)
            .ok()?;
        let mut lines: Vec<Vec<Span<'static>>> = vec![Vec::new()];
        let mut stack: Vec<Style> = Vec::new();
        for event in events {
            match event.ok()? {
                HighlightEvent::HighlightStart(Highlight(index)) => {
                    stack.push(style_for_capture(index));
                }
                HighlightEvent::HighlightEnd => {
                    stack.pop();
                }
                HighlightEvent::Source { start, end } => {
                    let source = text.get(start..end)?;
                    let style = stack.last().copied().unwrap_or_default();
                    let mut parts = source.split('\n');
                    if let Some(first) = parts.next() {
                        if !first.is_empty() {
                            lines
                                .last_mut()
                                .expect("lines is never empty")
                                .push(Span::styled(first.to_string(), style));
                        }
                    }
                    for part in parts {
                        lines.push(Vec::new());
                        if !part.is_empty() {
                            lines
                                .last_mut()
                                .expect("lines is never empty")
                                .push(Span::styled(part.to_string(), style));
                        }
                    }
                }
            }
        }
        Some(lines)
    })
}

/// Highlights `text` and returns one styled span list per source line.
/// Returns `None` when the language is unsupported or the block is too large.
pub(crate) fn highlight_lines(
    text: &str,
    language: Option<&str>,
) -> Option<Vec<Vec<Span<'static>>>> {
    let config = language.and_then(resolve).and_then(LanguageId::config)?;
    if text.len() > MAX_BYTES || text.lines().count() > MAX_LINES {
        return None;
    }
    run_highlight(config, text)
}

/// Like [`highlight_lines`] but never gives up on a large block: the prefix
/// within the size/line budget is highlighted (and cached), the remainder is
/// returned as plain spans so long streamed code blocks still get some color.
pub(crate) fn highlight_code_lines(
    text: &str,
    language: Option<&str>,
) -> Option<Vec<Vec<Span<'static>>>> {
    let config = language.and_then(resolve).and_then(LanguageId::config)?;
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
    let (hash, key) = cache_key(&normalized, &prefix);
    let mut lines = match cache_lookup(hash, &key) {
        Some(lines) => lines,
        None => {
            let lines = run_highlight(config, &prefix)?;
            if lines.len() != take {
                return None;
            }
            cache_store(hash, key, &lines);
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
    let mut source = String::new();
    for (index, row) in hunk.rows.iter().enumerate() {
        if index > 0 {
            source.push('\n');
        }
        source.push_str(&row.text);
    }
    match highlight_lines(&source, Some(language)) {
        Some(lines) if lines.len() == hunk.rows.len() => lines,
        _ => plain(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{parse_detail, ParsedDetail};

    #[test]
    fn highlights_rust_keywords_and_strings() {
        let lines = highlight_lines("fn main() {\n    let s = \"hi\";\n}", Some("rust"))
            .expect("highlight");
        assert_eq!(lines.len(), 3);
        let fg = |line: usize, needle: &str| {
            lines[line]
                .iter()
                .find(|span| span.content.contains(needle))
                .and_then(|span| span.style.fg)
        };
        assert_eq!(fg(0, "fn"), Some(theme::SYNTAX_KEYWORD));
        assert_eq!(fg(1, "let"), Some(theme::SYNTAX_KEYWORD));
        assert_eq!(fg(1, "\"hi\""), Some(theme::SYNTAX_STRING));
    }

    #[test]
    fn resolves_extensions_and_fence_tokens() {
        assert_eq!(resolve("rust"), Some(LanguageId::Rust));
        assert_eq!(resolve("crates/x/src/lib.rs"), Some(LanguageId::Rust));
        assert_eq!(resolve("src/app.tsx"), Some(LanguageId::Tsx));
        assert_eq!(resolve("bash"), Some(LanguageId::Bash));
        assert_eq!(resolve("unknown-lang"), None);
    }

    #[test]
    fn every_supported_language_builds_a_config() {
        for (token, source) in [
            ("rust", "fn main() {}"),
            ("python", "def f():\n    return 1"),
            ("javascript", "function f() { return 1; }"),
            ("typescript", "function f(x: number): number { return x; }"),
            ("tsx", "const x = <div>hi</div>;"),
            ("go", "func main() {}"),
            ("bash", "echo hi"),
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
            .any(|span| span.style.fg == Some(theme::SYNTAX_KEYWORD)));
        let plain = highlight_hunk(&diff.hunks[0], None);
        assert_eq!(plain.len(), 2);
        assert!(plain
            .iter()
            .all(|row| row.iter().all(|span| span.style.fg.is_none())));
    }

    #[test]
    fn code_lines_highlight_a_long_prefix_and_cache_repeats() {
        let source = (0..450)
            .map(|index| format!("let x{index} = {index};"))
            .collect::<Vec<_>>()
            .join("\n");
        let first = highlight_code_lines(&source, Some("rust")).expect("highlight");
        assert_eq!(first.len(), 450);
        assert!(first[0].iter().any(
            |span| span.content.contains("let") && span.style.fg == Some(theme::SYNTAX_KEYWORD)
        ));
        assert!(first[449].iter().all(|span| span.style.fg.is_none()));
        let cached = highlight_code_lines(&source, Some("rust")).expect("cached");
        assert_eq!(cached, first);
    }
}

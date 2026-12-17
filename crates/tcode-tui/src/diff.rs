//! Parses the unified-diff detail attached to `edit`/`write` tool output and
//! renders it as compact, line-numbered transcript rows.

use ratatui::style::Style;
use ratatui::text::Span;

use crate::markdown::wrap_spans_from;
use crate::theme;
use crate::StoredLine;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffKind {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffRow {
    pub kind: DiffKind,
    pub number: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffHunk {
    pub rows: Vec<DiffRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedDiff {
    pub hunks: Vec<DiffHunk>,
    pub added: usize,
    pub removed: usize,
}

impl ParsedDiff {
    pub(crate) fn row_count(&self) -> usize {
        self.hunks.iter().map(|hunk| hunk.rows.len()).sum()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParsedDetail {
    Diff(ParsedDiff),
    Omitted(String),
    Plain,
}

/// Classifies the detail text of an `edit`/`write` result.
pub(crate) fn parse_detail(detail: &str) -> ParsedDetail {
    if let Some(diff) = parse_diff(detail) {
        return ParsedDetail::Diff(diff);
    }
    if let Some(line) = detail.lines().find(|line| line.contains("(diff omitted)")) {
        let note = line.replace("(diff omitted)", "");
        let note = note.trim();
        return ParsedDetail::Omitted(if note.is_empty() {
            "diff omitted".to_string()
        } else {
            note.to_string()
        });
    }
    ParsedDetail::Plain
}

/// Parses hunk headers like `@@ -11,6 +11,8 @@` into
/// `(old_start, old_count, new_start, new_count)`.
fn parse_hunk_header(line: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let (old_part, rest) = rest.split_once(" +")?;
    let (new_part, _) = rest.split_once(" @@")?;
    let range = |part: &str| -> Option<(usize, usize)> {
        let mut pieces = part.splitn(2, ',');
        let start = pieces.next()?.parse().ok()?;
        let count = match pieces.next() {
            Some(count) => count.parse().ok()?,
            None => 1,
        };
        Some((start, count))
    };
    let (old_start, old_count) = range(old_part)?;
    let (new_start, new_count) = range(new_part)?;
    Some((old_start, old_count, new_start, new_count))
}

fn parse_diff(detail: &str) -> Option<ParsedDiff> {
    let lines: Vec<&str> = detail
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .collect();
    let mut hunks = Vec::new();
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut index = 0usize;
    let mut started = false;
    loop {
        if started {
            while index < lines.len()
                && (lines[index].trim().is_empty() || lines[index].starts_with('\\'))
            {
                index += 1;
            }
            if index >= lines.len() || !lines[index].starts_with("@@") {
                break;
            }
        } else {
            while index < lines.len() && !lines[index].starts_with("@@") {
                index += 1;
            }
            if index >= lines.len() {
                break;
            }
        }
        let Some((mut old_line, mut old_left, mut new_line, mut new_left)) =
            parse_hunk_header(lines[index].trim_end())
        else {
            if started {
                break;
            }
            index += 1;
            continue;
        };
        started = true;
        index += 1;
        let mut rows = Vec::new();
        while index < lines.len() && (old_left > 0 || new_left > 0) {
            let line = lines[index];
            if line.starts_with('\\') {
                index += 1;
                continue;
            }
            let (kind, number, text) = if let Some(text) = line.strip_prefix('+') {
                if new_left == 0 {
                    break;
                }
                new_left -= 1;
                let number = new_line;
                new_line += 1;
                added += 1;
                (DiffKind::Added, number, text.to_string())
            } else if let Some(text) = line.strip_prefix('-') {
                if old_left == 0 {
                    break;
                }
                old_left -= 1;
                let number = old_line;
                old_line += 1;
                removed += 1;
                (DiffKind::Removed, number, text.to_string())
            } else if let Some(text) = line.strip_prefix(' ') {
                if old_left == 0 || new_left == 0 {
                    break;
                }
                old_left -= 1;
                new_left -= 1;
                let number = new_line;
                old_line += 1;
                new_line += 1;
                (DiffKind::Context, number, text.to_string())
            } else if line.is_empty() {
                if old_left == 0 || new_left == 0 {
                    break;
                }
                old_left -= 1;
                new_left -= 1;
                let number = new_line;
                old_line += 1;
                new_line += 1;
                (DiffKind::Context, number, String::new())
            } else {
                break;
            };
            rows.push(DiffRow { kind, number, text });
            index += 1;
        }
        if !rows.is_empty() {
            hunks.push(DiffHunk { rows });
        }
    }
    if hunks.is_empty() {
        None
    } else {
        Some(ParsedDiff {
            hunks,
            added,
            removed,
        })
    }
}

/// Chooses which diff rows survive a collapsed preview. Changed rows always
/// win; the remaining budget goes to context rows nearest to a change.
fn select_rows(diff: &ParsedDiff, max_rows: Option<usize>) -> (Vec<Vec<bool>>, usize) {
    let total = diff.row_count();
    let all = || {
        diff.hunks
            .iter()
            .map(|hunk| vec![true; hunk.rows.len()])
            .collect::<Vec<_>>()
    };
    let Some(budget) = max_rows else {
        return (all(), 0);
    };
    if total <= budget {
        return (all(), 0);
    }
    let changed = diff
        .hunks
        .iter()
        .flat_map(|hunk| &hunk.rows)
        .filter(|row| row.kind != DiffKind::Context)
        .count();
    let mut keep = diff
        .hunks
        .iter()
        .map(|hunk| vec![false; hunk.rows.len()])
        .collect::<Vec<_>>();
    if changed >= budget {
        let mut left = budget;
        'outer: for (hunk_index, hunk) in diff.hunks.iter().enumerate() {
            for (row_index, row) in hunk.rows.iter().enumerate() {
                if row.kind == DiffKind::Context {
                    continue;
                }
                if left == 0 {
                    break 'outer;
                }
                keep[hunk_index][row_index] = true;
                left -= 1;
            }
        }
    } else {
        for (hunk_index, hunk) in diff.hunks.iter().enumerate() {
            for (row_index, row) in hunk.rows.iter().enumerate() {
                if row.kind != DiffKind::Context {
                    keep[hunk_index][row_index] = true;
                }
            }
        }
        let mut candidates: Vec<(usize, usize, usize)> = Vec::new();
        for (hunk_index, hunk) in diff.hunks.iter().enumerate() {
            for (row_index, row) in hunk.rows.iter().enumerate() {
                if row.kind != DiffKind::Context {
                    continue;
                }
                let distance = hunk
                    .rows
                    .iter()
                    .enumerate()
                    .filter(|(_, other)| other.kind != DiffKind::Context)
                    .map(|(other_index, _)| other_index.abs_diff(row_index))
                    .min()
                    .unwrap_or(usize::MAX);
                candidates.push((distance, hunk_index, row_index));
            }
        }
        candidates
            .sort_by_key(|(distance, hunk_index, row_index)| (*distance, *hunk_index, *row_index));
        for (_, hunk_index, row_index) in candidates.into_iter().take(budget - changed) {
            keep[hunk_index][row_index] = true;
        }
    }
    let kept: usize = keep
        .iter()
        .map(|hunk| hunk.iter().filter(|kept| **kept).count())
        .sum();
    (keep, total - kept)
}

fn number_width(diff: &ParsedDiff) -> usize {
    diff.hunks
        .iter()
        .flat_map(|hunk| &hunk.rows)
        .map(|row| row.number.to_string().len())
        .max()
        .unwrap_or(1)
        .max(2)
}

fn row_content_spans(hunk: &DiffHunk, language: Option<&str>) -> Vec<Vec<Span<'static>>> {
    crate::highlight::highlight_hunk(hunk, language)
}

/// Renders a parsed diff as transcript rows. `max_rows` trims collapsed
/// previews by keeping changed rows first and nearest context rows second.
pub(crate) fn render_diff(
    diff: &ParsedDiff,
    width: usize,
    max_rows: Option<usize>,
    with_hint: bool,
    language: Option<&str>,
) -> Vec<StoredLine> {
    let width = width.max(8);
    let number_width = number_width(diff);
    let prefix_width = number_width + 2;
    let content_width = width.saturating_sub(prefix_width).max(1);
    let (keep, hidden) = select_rows(diff, max_rows);
    let mut out = Vec::new();
    let mut rendered_any = false;
    for (hunk_index, hunk) in diff.hunks.iter().enumerate() {
        let explained = row_content_spans(hunk, language);
        let mut previous: Option<usize> = None;
        for (row_index, row) in hunk.rows.iter().enumerate() {
            if !keep[hunk_index][row_index] {
                continue;
            }
            let contiguous = previous.is_some_and(|previous| previous + 1 == row_index);
            if rendered_any && !contiguous {
                out.push(StoredLine::plain(
                    format!("{}⋮", " ".repeat(number_width + 1)),
                    theme::muted(),
                ));
            }
            previous = Some(row_index);
            rendered_any = true;
            let (fg, bg, sign) = match row.kind {
                DiffKind::Added => (theme::DIFF_ADD_FG, Some(theme::DIFF_ADD_BG), "+"),
                DiffKind::Removed => (theme::DIFF_DEL_FG, Some(theme::DIFF_DEL_BG), "-"),
                DiffKind::Context => (theme::SUBTLE, None, " "),
            };
            let spans = explained
                .get(row_index)
                .cloned()
                .unwrap_or_else(|| vec![Span::raw(row.text.clone())]);
            let wrapped = if spans.is_empty() {
                vec![Vec::new()]
            } else {
                wrap_spans_from(&spans, content_width, prefix_width)
            };
            let total_lines = wrapped.len();
            for (line_index, mut content) in wrapped.into_iter().enumerate() {
                let mut spans = Vec::new();
                if line_index == 0 {
                    spans.push(Span::styled(
                        format!("{:>number_width$} ", row.number),
                        Style::default().fg(theme::MUTED),
                    ));
                    spans.push(Span::styled(sign.to_string(), Style::default().fg(fg)));
                } else {
                    spans.push(Span::raw(" ".repeat(prefix_width)));
                }
                for span in &mut content {
                    let mut style = span.style;
                    if style.fg.is_none() {
                        style = style.fg(fg);
                    }
                    if let Some(bg) = bg {
                        style = style.bg(bg);
                    }
                    span.style = style;
                }
                spans.extend(content);
                if line_index + 1 < total_lines {
                    // Wrapped continuations have no trailing content; nothing else to add.
                }
                out.push(StoredLine { spans, bg });
            }
        }
    }
    if hidden > 0 {
        let hint = if with_hint {
            format!("  … +{hidden} more lines · Ctrl+O")
        } else {
            format!("  … +{hidden} more lines")
        };
        out.push(StoredLine::plain(hint, theme::muted()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(line: &StoredLine) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn all_text(lines: &[StoredLine]) -> String {
        lines.iter().map(text_of).collect::<Vec<_>>().join("\n")
    }

    fn sample_detail() -> String {
        [
            "applied 1 edit(s) to src/a.rs",
            "",
            "--- before",
            "+++ after",
            "@@ -10,4 +10,4 @@",
            " fn main() {",
            "-    let x = 1;",
            "+    let x = 2;",
            "     println!(\"{x}\");",
            " }",
            "",
            "LSP diagnostics (rust): no issues",
        ]
        .join("\n")
    }

    #[test]
    fn parses_hunks_with_line_numbers_and_stats() {
        let ParsedDetail::Diff(diff) = parse_detail(&sample_detail()) else {
            panic!("expected diff");
        };
        assert_eq!(diff.added, 1);
        assert_eq!(diff.removed, 1);
        assert_eq!(diff.hunks.len(), 1);
        let rows = &diff.hunks[0].rows;
        assert_eq!(rows.len(), 5);
        assert_eq!((rows[0].kind, rows[0].number), (DiffKind::Context, 10));
        assert_eq!((rows[1].kind, rows[1].number), (DiffKind::Removed, 11));
        assert_eq!((rows[2].kind, rows[2].number), (DiffKind::Added, 11));
        assert_eq!((rows[3].kind, rows[3].number), (DiffKind::Context, 12));
        assert_eq!((rows[4].kind, rows[4].number), (DiffKind::Context, 13));
    }

    #[test]
    fn parses_multiple_hunks_and_ignores_trailing_diagnostics() {
        let detail = [
            "applied 1 edit(s) to src/a.rs",
            "",
            "--- before",
            "+++ after",
            "@@ -1,2 +1,2 @@",
            "-a",
            "+b",
            " c",
            "@@ -20,1 +20,2 @@",
            " z",
            "+y",
            "",
            "diagnostics: foo",
            "@@ -99,1 +99,1 @@",
            "-not a diff",
            "+not a diff",
        ]
        .join("\n");
        let ParsedDetail::Diff(diff) = parse_detail(&detail) else {
            panic!("expected diff");
        };
        assert_eq!(diff.hunks.len(), 2);
        assert_eq!(diff.added, 2);
        assert_eq!(diff.removed, 1);
        assert_eq!(diff.hunks[1].rows[0].number, 20);
    }

    #[test]
    fn detects_omitted_and_plain_details() {
        let omitted = parse_detail(
            "applied 1 edit(s) to a.rs\n\nreplaced 200 lines with 1 line (diff omitted)",
        );
        assert_eq!(
            omitted,
            ParsedDetail::Omitted("replaced 200 lines with 1 line".to_string())
        );
        assert_eq!(parse_detail("wrote 12 bytes to a.rs"), ParsedDetail::Plain);
    }

    #[test]
    fn renders_gutter_sign_colors_and_hides_diff_headers() {
        let ParsedDetail::Diff(diff) = parse_detail(&sample_detail()) else {
            panic!("expected diff");
        };
        let lines = render_diff(&diff, 60, None, false, None);
        let text = all_text(&lines);
        assert!(text.contains("10  fn main() {"), "{text}");
        assert!(text.contains("11 -    let x = 1;"), "{text}");
        assert!(text.contains("11 +    let x = 2;"), "{text}");
        assert!(!text.contains("--- before"), "{text}");
        assert!(!text.contains("+++ after"), "{text}");
        assert!(!text.contains("@@"), "{text}");
        assert!(!text.contains("LSP diagnostics"), "{text}");
        let removed = lines
            .iter()
            .find(|line| text_of(line).contains("-    let x"))
            .unwrap();
        assert_eq!(removed.bg, Some(theme::DIFF_DEL_BG));
        assert!(removed
            .spans
            .iter()
            .any(|span| span.style.fg == Some(theme::DIFF_DEL_FG)));
        let added = lines
            .iter()
            .find(|line| text_of(line).contains("+    let x"))
            .unwrap();
        assert_eq!(added.bg, Some(theme::DIFF_ADD_BG));
        assert!(added
            .spans
            .iter()
            .any(|span| span.style.fg == Some(theme::DIFF_ADD_FG)));
    }

    #[test]
    fn collapsed_preview_keeps_changed_rows_and_reports_hidden_lines() {
        let mut detail = String::from(
            "applied 1 edit(s) to src/a.rs\n\n--- before\n+++ after\n@@ -1,20 +1,20 @@\n",
        );
        for index in 1..=20 {
            detail.push_str(&format!("-old {index}\n+new {index}\n"));
        }
        let ParsedDetail::Diff(diff) = parse_detail(&detail) else {
            panic!("expected diff");
        };
        let lines = render_diff(&diff, 60, Some(12), true, None);
        let text = all_text(&lines);
        assert!(text.contains("-old 1"), "{text}");
        assert!(text.contains("+new 1"), "{text}");
        assert!(text.contains("… +28 more lines · Ctrl+O"), "{text}");
        assert!(!text.contains("+new 20"), "{text}");
    }

    #[test]
    fn multiple_hunks_render_a_gap_row_and_keep_nearby_context() {
        let detail = [
            "applied 1 edit(s) to src/a.rs",
            "",
            "--- before",
            "+++ after",
            "@@ -1,5 +1,5 @@",
            " a",
            " b",
            "-c",
            "+C",
            " d",
            " e",
            "@@ -10,3 +10,3 @@",
            " x",
            "-y",
            "+Y",
            " z",
        ]
        .join("\n");
        let ParsedDetail::Diff(diff) = parse_detail(&detail) else {
            panic!("expected diff");
        };
        let all = render_diff(&diff, 60, None, false, None);
        let text = all_text(&all);
        assert!(text.contains("⋮"), "{text}");
        assert!(text.contains("-c"), "{text}");
        assert!(text.contains("+Y"), "{text}");

        let collapsed = render_diff(&diff, 60, Some(4), true, None);
        let text = all_text(&collapsed);
        assert!(text.contains("-c"), "{text}");
        assert!(text.contains("+Y"), "{text}");
        assert!(text.contains("⋮"), "{text}");
        assert!(text.contains("more lines"), "{text}");
        assert!(!text.contains(" a\n"), "{text}");
    }

    #[test]
    fn wraps_long_diff_lines_with_a_hanging_gutter() {
        let long = "x".repeat(80);
        let detail = format!(
            "applied 1 edit(s) to a.rs\n\n--- before\n+++ after\n@@ -1,1 +1,1 @@\n-old\n+{long}"
        );
        let ParsedDetail::Diff(diff) = parse_detail(&detail) else {
            panic!("expected diff");
        };
        let lines = render_diff(&diff, 40, None, false, None);
        assert!(lines.len() > 2, "{}", all_text(&lines));
        for line in &lines {
            let used: usize = line
                .spans
                .iter()
                .map(|span| unicode_width::UnicodeWidthStr::width(span.content.as_ref()))
                .sum();
            assert!(used <= 40, "line too wide: {used} {:?}", text_of(line));
        }
        assert!(
            text_of(&lines[1]).starts_with(" 1 +"),
            "{}",
            text_of(&lines[1])
        );
        assert!(
            text_of(&lines[2]).starts_with("    "),
            "{}",
            text_of(&lines[2])
        );
    }
}

//! Parses the unified-diff detail attached to `edit`/`write` tool output and
//! renders it as compact, line-numbered transcript rows.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use tcode_core::EditDiffStyle;
use unicode_width::UnicodeWidthStr;

use crate::markdown::wrap_spans_from;
use crate::theme;
use crate::StoredLine;

/// Below this transcript width the side-by-side layout wraps too aggressively
/// and falls back to the unified classic style.
const SIDE_BY_SIDE_MIN_WIDTH: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffKind {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffRow {
    pub kind: DiffKind,
    /// Context uses the new line number, removals the old one, additions the new one.
    pub number: usize,
    pub old_number: Option<usize>,
    pub new_number: Option<usize>,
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
            let (kind, number, old_number, new_number, text) =
                if let Some(text) = line.strip_prefix('+') {
                    if new_left == 0 {
                        break;
                    }
                    new_left -= 1;
                    let number = new_line;
                    let new_number = Some(new_line);
                    new_line += 1;
                    added += 1;
                    (DiffKind::Added, number, None, new_number, text.to_string())
                } else if let Some(text) = line.strip_prefix('-') {
                    if old_left == 0 {
                        break;
                    }
                    old_left -= 1;
                    let number = old_line;
                    let old_number = Some(old_line);
                    old_line += 1;
                    removed += 1;
                    (
                        DiffKind::Removed,
                        number,
                        old_number,
                        None,
                        text.to_string(),
                    )
                } else if let Some(text) = line.strip_prefix(' ') {
                    if old_left == 0 || new_left == 0 {
                        break;
                    }
                    old_left -= 1;
                    new_left -= 1;
                    let number = new_line;
                    let old_number = Some(old_line);
                    let new_number = Some(new_line);
                    old_line += 1;
                    new_line += 1;
                    (
                        DiffKind::Context,
                        number,
                        old_number,
                        new_number,
                        text.to_string(),
                    )
                } else if line.is_empty() {
                    if old_left == 0 || new_left == 0 {
                        break;
                    }
                    old_left -= 1;
                    new_left -= 1;
                    let number = new_line;
                    let old_number = Some(old_line);
                    let new_number = Some(new_line);
                    old_line += 1;
                    new_line += 1;
                    (
                        DiffKind::Context,
                        number,
                        old_number,
                        new_number,
                        String::new(),
                    )
                } else {
                    break;
                };
            rows.push(DiffRow {
                kind,
                number,
                old_number,
                new_number,
                text,
            });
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
/// win, kept as consecutive removed/added runs so a full rewrite shows both
/// sides instead of a wall of deletions; the remaining budget goes to context
/// rows nearest to a change.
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
    let mut keep = diff
        .hunks
        .iter()
        .map(|hunk| vec![false; hunk.rows.len()])
        .collect::<Vec<_>>();
    let mut left = budget;
    for (hunk_index, hunk) in diff.hunks.iter().enumerate() {
        let mut row_index = 0;
        while row_index < hunk.rows.len() {
            if hunk.rows[row_index].kind == DiffKind::Context {
                row_index += 1;
                continue;
            }
            // Collect the same-kind sub-runs inside this changed region: a
            // full rewrite is one region of a removed run followed by an added
            // run with no context between them.
            let start = row_index;
            while row_index < hunk.rows.len() && hunk.rows[row_index].kind != DiffKind::Context {
                row_index += 1;
            }
            let mut runs: Vec<(usize, usize)> = Vec::new();
            let mut scan = start;
            while scan < row_index {
                let kind = hunk.rows[scan].kind;
                let run_start = scan;
                while scan < row_index && hunk.rows[scan].kind == kind {
                    scan += 1;
                }
                runs.push((run_start, scan));
            }
            // Take rows round-robin from each sub-run so a collapsed preview
            // shows matched -/+ pairs from both sides of the change.
            let mut heads: Vec<usize> = runs.iter().map(|(run_start, _)| *run_start).collect();
            loop {
                let mut progressed = false;
                for (run_index, &(_, run_end)) in runs.iter().enumerate() {
                    if left == 0 {
                        break;
                    }
                    let head = heads[run_index];
                    if head < run_end {
                        keep[hunk_index][head] = true;
                        heads[run_index] = head + 1;
                        left -= 1;
                        progressed = true;
                    }
                }
                if !progressed || left == 0 {
                    break;
                }
            }
        }
    }
    if left > 0 {
        let mut candidates: Vec<(usize, usize, usize)> = Vec::new();
        for (hunk_index, hunk) in diff.hunks.iter().enumerate() {
            for (row_index, row) in hunk.rows.iter().enumerate() {
                if row.kind != DiffKind::Context || keep[hunk_index][row_index] {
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
        for (_, hunk_index, row_index) in candidates.into_iter().take(left) {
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

fn dual_number_width(diff: &ParsedDiff) -> usize {
    diff.hunks
        .iter()
        .flat_map(|hunk| &hunk.rows)
        .flat_map(|row| [row.old_number, row.new_number])
        .flatten()
        .map(|number| number.to_string().len())
        .max()
        .unwrap_or(1)
        .max(2)
}

fn row_content_spans(hunk: &DiffHunk, language: Option<&str>) -> Vec<Vec<Span<'static>>> {
    crate::highlight::highlight_hunk(hunk, language)
}

fn kind_fg(kind: DiffKind) -> Color {
    match kind {
        DiffKind::Added => theme::diff_add_fg(),
        DiffKind::Removed => theme::diff_del_fg(),
        DiffKind::Context => theme::subtle_color(),
    }
}

fn kind_bg(kind: DiffKind) -> Option<Color> {
    match kind {
        DiffKind::Added => Some(theme::diff_add_bg()),
        DiffKind::Removed => Some(theme::diff_del_bg()),
        DiffKind::Context => None,
    }
}

fn emphasis_add_bg() -> Color {
    theme::diff_emphasis_add_bg()
}

fn emphasis_del_bg() -> Color {
    theme::diff_emphasis_del_bg()
}

fn kind_sign(kind: DiffKind) -> &'static str {
    match kind {
        DiffKind::Added => "+",
        DiffKind::Removed => "-",
        DiffKind::Context => " ",
    }
}

fn style_code(spans: Vec<Span<'static>>, fg: Color, bg: Option<Color>) -> Vec<Span<'static>> {
    spans
        .into_iter()
        .map(|mut span| {
            if span.style.fg.is_none() {
                span.style = span.style.fg(fg);
            }
            if let Some(bg) = bg {
                span.style = span.style.bg(bg);
            }
            span
        })
        .collect()
}

fn gap_line(indent: usize) -> StoredLine {
    StoredLine::plain(format!("{}⋮", " ".repeat(indent)), theme::muted())
}

fn hint_line(hidden: usize, with_hint: bool) -> StoredLine {
    let hint = if with_hint {
        format!("  … +{hidden} more lines · Ctrl+O")
    } else {
        format!("  … +{hidden} more lines")
    };
    StoredLine::plain(hint, theme::muted())
}

/// Renders a parsed diff as transcript rows. `max_rows` trims collapsed
/// previews by keeping changed rows first and nearest context rows second.
pub(crate) fn render_diff(
    diff: &ParsedDiff,
    width: usize,
    max_rows: Option<usize>,
    with_hint: bool,
    language: Option<&str>,
    style: EditDiffStyle,
) -> Vec<StoredLine> {
    let width = width.max(8);
    let fell_back = style == EditDiffStyle::SideBySide && width < SIDE_BY_SIDE_MIN_WIDTH;
    let style = if fell_back {
        EditDiffStyle::Classic
    } else {
        style
    };
    let mut out = match style {
        EditDiffStyle::GutterInline => {
            render_gutter(diff, width, max_rows, with_hint, language, true)
        }
        EditDiffStyle::InlineEmphasis => {
            render_inline_emphasis(diff, width, max_rows, with_hint, language)
        }
        EditDiffStyle::SideBySide => {
            render_side_by_side(diff, width, max_rows, with_hint, language)
        }
        EditDiffStyle::GutterBar => {
            render_gutter(diff, width, max_rows, with_hint, language, false)
        }
        EditDiffStyle::DualNumbers => {
            render_dual_numbers(diff, width, max_rows, with_hint, language)
        }
        EditDiffStyle::Classic => render_current(diff, width, max_rows, with_hint, language),
    };
    if fell_back {
        out.push(StoredLine::plain(
            format!("  side-by-side needs {SIDE_BY_SIDE_MIN_WIDTH}+ cols · showing classic"),
            theme::muted(),
        ));
    }
    out
}

fn render_current(
    diff: &ParsedDiff,
    width: usize,
    max_rows: Option<usize>,
    with_hint: bool,
    language: Option<&str>,
) -> Vec<StoredLine> {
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
                out.push(gap_line(number_width + 1));
            }
            previous = Some(row_index);
            rendered_any = true;
            let fg = kind_fg(row.kind);
            let bg = kind_bg(row.kind);
            let sign = kind_sign(row.kind);
            let spans = explained
                .get(row_index)
                .cloned()
                .unwrap_or_else(|| vec![Span::raw(row.text.clone())]);
            let wrapped = if spans.is_empty() {
                vec![Vec::new()]
            } else {
                wrap_spans_from(&spans, content_width, prefix_width)
            };
            for (line_index, mut content) in wrapped.into_iter().enumerate() {
                let mut spans = Vec::new();
                if line_index == 0 {
                    spans.push(Span::styled(
                        format!("{:>number_width$} ", row.number),
                        Style::default().fg(theme::muted_color()),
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
                out.push(StoredLine {
                    spans,
                    bg,
                    links: Vec::new(),
                    copy: crate::markdown::CopyMeta::default(),
                });
            }
        }
    }
    if hidden > 0 {
        out.push(hint_line(hidden, with_hint));
    }
    out
}

fn render_gutter(
    diff: &ParsedDiff,
    width: usize,
    max_rows: Option<usize>,
    with_hint: bool,
    language: Option<&str>,
    emphasis: bool,
) -> Vec<StoredLine> {
    let number_width = number_width(diff);
    let prefix_width = number_width + 4;
    let content_width = width.saturating_sub(prefix_width).max(1);
    let (keep, hidden) = select_rows(diff, max_rows);
    let ranges = if emphasis {
        emphasis_ranges(diff)
    } else {
        Vec::new()
    };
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
                out.push(gap_line(number_width + 3));
            }
            previous = Some(row_index);
            rendered_any = true;
            let fg = kind_fg(row.kind);
            let (bar, bar_color) = match row.kind {
                DiffKind::Context => ("│", theme::muted_color()),
                _ => ("▌", fg),
            };
            let spans = explained
                .get(row_index)
                .cloned()
                .unwrap_or_else(|| vec![Span::raw(row.text.clone())]);
            let content = if emphasis {
                emphasized_spans(
                    &spans,
                    &row.text,
                    fg,
                    ranges[hunk_index][row_index],
                    row.kind,
                )
            } else {
                style_code(spans, fg, None)
            };
            let wrapped = if content.is_empty() {
                vec![Vec::new()]
            } else {
                wrap_spans_from(&content, content_width, prefix_width)
            };
            for (line_index, content) in wrapped.into_iter().enumerate() {
                let mut spans = if line_index == 0 {
                    vec![
                        Span::styled(format!("{bar} "), Style::default().fg(bar_color)),
                        Span::styled(
                            format!("{:>number_width$} ", row.number),
                            Style::default().fg(theme::muted_color()),
                        ),
                        Span::styled(kind_sign(row.kind), Style::default().fg(fg)),
                    ]
                } else {
                    vec![Span::raw(" ".repeat(prefix_width))]
                };
                spans.extend(content);
                out.push(StoredLine::spans(spans));
            }
        }
    }
    if hidden > 0 {
        out.push(hint_line(hidden, with_hint));
    }
    out
}

fn render_dual_numbers(
    diff: &ParsedDiff,
    width: usize,
    max_rows: Option<usize>,
    with_hint: bool,
    language: Option<&str>,
) -> Vec<StoredLine> {
    let number_width = dual_number_width(diff);
    // old + " " + new + " " + bar + " " + sign
    let prefix_width = number_width * 2 + 5;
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
                out.push(gap_line(prefix_width.saturating_sub(2)));
            }
            previous = Some(row_index);
            rendered_any = true;
            let fg = kind_fg(row.kind);
            let (bar, bar_color) = match row.kind {
                DiffKind::Context => ("│", theme::muted_color()),
                _ => ("▌", fg),
            };
            let old_style = match row.kind {
                DiffKind::Removed => Style::default().fg(theme::diff_del_fg()),
                _ => Style::default().fg(theme::muted_color()),
            };
            let new_style = match row.kind {
                DiffKind::Added => Style::default().fg(theme::diff_add_fg()),
                _ => Style::default().fg(theme::muted_color()),
            };
            let old_text = row
                .old_number
                .map(|number| format!("{number:>number_width$}"))
                .unwrap_or_else(|| " ".repeat(number_width));
            let new_text = row
                .new_number
                .map(|number| format!("{number:>number_width$}"))
                .unwrap_or_else(|| " ".repeat(number_width));
            let spans = explained
                .get(row_index)
                .cloned()
                .unwrap_or_else(|| vec![Span::raw(row.text.clone())]);
            let content = style_code(spans, fg, None);
            let wrapped = if content.is_empty() {
                vec![Vec::new()]
            } else {
                wrap_spans_from(&content, content_width, prefix_width)
            };
            for (line_index, content) in wrapped.into_iter().enumerate() {
                let mut spans = if line_index == 0 {
                    vec![
                        Span::styled(old_text.clone(), old_style),
                        Span::raw(" "),
                        Span::styled(new_text.clone(), new_style),
                        Span::raw(" "),
                        Span::styled(format!("{bar} "), Style::default().fg(bar_color)),
                        Span::styled(kind_sign(row.kind), Style::default().fg(fg)),
                    ]
                } else {
                    vec![Span::raw(" ".repeat(prefix_width))]
                };
                spans.extend(content);
                out.push(StoredLine::spans(spans));
            }
        }
    }
    if hidden > 0 {
        out.push(hint_line(hidden, with_hint));
    }
    out
}

fn render_inline_emphasis(
    diff: &ParsedDiff,
    width: usize,
    max_rows: Option<usize>,
    with_hint: bool,
    language: Option<&str>,
) -> Vec<StoredLine> {
    let number_width = number_width(diff);
    let prefix_width = number_width + 2;
    let content_width = width.saturating_sub(prefix_width).max(1);
    let (keep, hidden) = select_rows(diff, max_rows);
    let ranges = emphasis_ranges(diff);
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
                out.push(gap_line(number_width + 1));
            }
            previous = Some(row_index);
            rendered_any = true;
            let fg = kind_fg(row.kind);
            let bg = kind_bg(row.kind);
            let spans = explained
                .get(row_index)
                .cloned()
                .unwrap_or_else(|| vec![Span::raw(row.text.clone())]);
            let content = emphasized_spans(
                &spans,
                &row.text,
                fg,
                ranges[hunk_index][row_index],
                row.kind,
            );
            let wrapped = if content.is_empty() {
                vec![Vec::new()]
            } else {
                wrap_spans_from(&content, content_width, prefix_width)
            };
            for (line_index, content) in wrapped.into_iter().enumerate() {
                let mut spans = Vec::new();
                if line_index == 0 {
                    spans.push(Span::styled(
                        format!("{:>number_width$} ", row.number),
                        Style::default().fg(theme::muted_color()),
                    ));
                    spans.push(Span::styled(kind_sign(row.kind), Style::default().fg(fg)));
                } else {
                    spans.push(Span::raw(" ".repeat(prefix_width)));
                }
                spans.extend(content);
                out.push(StoredLine {
                    spans,
                    bg,
                    links: Vec::new(),
                    copy: crate::markdown::CopyMeta::default(),
                });
            }
        }
    }
    if hidden > 0 {
        out.push(hint_line(hidden, with_hint));
    }
    out
}

fn emphasis_ranges(diff: &ParsedDiff) -> Vec<Vec<Option<(usize, usize)>>> {
    let mut out: Vec<Vec<Option<(usize, usize)>>> = diff
        .hunks
        .iter()
        .map(|hunk| vec![None; hunk.rows.len()])
        .collect();
    for (hunk_index, hunk) in diff.hunks.iter().enumerate() {
        let mut index = 0;
        while index < hunk.rows.len() {
            if hunk.rows[index].kind == DiffKind::Context {
                index += 1;
                continue;
            }
            let start = index;
            while index < hunk.rows.len() && hunk.rows[index].kind != DiffKind::Context {
                index += 1;
            }
            let removed: Vec<usize> = (start..index)
                .filter(|&row| hunk.rows[row].kind == DiffKind::Removed)
                .collect();
            let added: Vec<usize> = (start..index)
                .filter(|&row| hunk.rows[row].kind == DiffKind::Added)
                .collect();
            for (&removed_index, &added_index) in removed.iter().zip(added.iter()) {
                let old_row: Vec<char> = hunk.rows[removed_index].text.chars().collect();
                let new_row: Vec<char> = hunk.rows[added_index].text.chars().collect();
                let mut prefix = 0;
                while prefix < old_row.len()
                    && prefix < new_row.len()
                    && old_row[prefix] == new_row[prefix]
                {
                    prefix += 1;
                }
                let mut suffix = 0;
                while suffix < old_row.len() - prefix
                    && suffix < new_row.len() - prefix
                    && old_row[old_row.len() - 1 - suffix] == new_row[new_row.len() - 1 - suffix]
                {
                    suffix += 1;
                }
                let old_boundary = expand_to_token(&old_row, prefix, old_row.len() - suffix);
                let new_boundary = expand_to_token(&new_row, prefix, new_row.len() - suffix);
                if old_boundary.0 < old_boundary.1 {
                    out[hunk_index][removed_index] = Some(old_boundary);
                }
                if new_boundary.0 < new_boundary.1 {
                    out[hunk_index][added_index] = Some(new_boundary);
                }
            }
        }
    }
    out
}

fn expand_to_token(chars: &[char], mut start: usize, mut end: usize) -> (usize, usize) {
    while start > 0
        && chars[start - 1].is_alphanumeric()
        && chars.get(start).is_some_and(|ch| ch.is_alphanumeric())
    {
        start -= 1;
    }
    while end < chars.len()
        && end > 0
        && chars[end - 1].is_alphanumeric()
        && chars[end].is_alphanumeric()
    {
        end += 1;
    }
    (start, end)
}

fn char_to_byte(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map(|(byte, _)| byte)
        .unwrap_or(text.len())
}

fn emphasized_spans(
    spans: &[Span<'static>],
    row_text: &str,
    fg: Color,
    emphasis: Option<(usize, usize)>,
    kind: DiffKind,
) -> Vec<Span<'static>> {
    let base = |mut style: Style| {
        if style.fg.is_none() {
            style = style.fg(fg);
        }
        style
    };
    let Some((start_char, end_char)) = emphasis else {
        return spans
            .iter()
            .map(|span| Span::styled(span.content.clone(), base(span.style)))
            .collect();
    };
    let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
    if text != row_text {
        return spans
            .iter()
            .map(|span| Span::styled(span.content.clone(), base(span.style)))
            .collect();
    }
    let start = char_to_byte(row_text, start_char);
    let end = char_to_byte(row_text, end_char);
    let emphasis_bg = match kind {
        DiffKind::Added => emphasis_add_bg(),
        DiffKind::Removed => emphasis_del_bg(),
        DiffKind::Context => return style_code(spans.to_vec(), fg, None),
    };
    let mut out = Vec::new();
    let mut offset = 0usize;
    for span in spans {
        let content = span.content.as_ref();
        let span_start = offset;
        let span_end = offset + content.len();
        offset = span_end;
        if span_end <= start || span_start >= end {
            out.push(Span::styled(content.to_string(), base(span.style)));
            continue;
        }
        let cut_start = start.saturating_sub(span_start).min(content.len());
        let cut_end = (end - span_start).min(content.len());
        if cut_start > 0 {
            out.push(Span::styled(
                content[..cut_start].to_string(),
                base(span.style),
            ));
        }
        if cut_end > cut_start {
            let style = base(span.style)
                .bg(emphasis_bg)
                .add_modifier(Modifier::BOLD);
            out.push(Span::styled(content[cut_start..cut_end].to_string(), style));
        }
        if cut_end < content.len() {
            out.push(Span::styled(
                content[cut_end..].to_string(),
                base(span.style),
            ));
        }
    }
    out
}

#[derive(Clone, Copy)]
struct SplitCell {
    row_index: usize,
    number: Option<usize>,
    kind: DiffKind,
}

struct SplitRow {
    left: Option<SplitCell>,
    right: Option<SplitCell>,
    gap_before: bool,
}

fn split_hunk_rows(hunk: &DiffHunk, keep: &[bool]) -> Vec<SplitRow> {
    let mut out = Vec::new();
    let mut previous: Option<usize> = None;
    let mut index = 0;
    while index < hunk.rows.len() {
        if !keep[index] {
            index += 1;
            continue;
        }
        let gap_before = previous.is_some_and(|previous| previous + 1 != index);
        let row = &hunk.rows[index];
        if row.kind == DiffKind::Context {
            out.push(SplitRow {
                left: Some(SplitCell {
                    row_index: index,
                    number: row.old_number,
                    kind: DiffKind::Context,
                }),
                right: Some(SplitCell {
                    row_index: index,
                    number: row.new_number,
                    kind: DiffKind::Context,
                }),
                gap_before,
            });
            previous = Some(index);
            index += 1;
            continue;
        }
        let mut removed = Vec::new();
        let mut added = Vec::new();
        while index < hunk.rows.len() && hunk.rows[index].kind != DiffKind::Context {
            if keep[index] {
                let row = &hunk.rows[index];
                match row.kind {
                    DiffKind::Removed => removed.push(SplitCell {
                        row_index: index,
                        number: row.old_number,
                        kind: DiffKind::Removed,
                    }),
                    DiffKind::Added => added.push(SplitCell {
                        row_index: index,
                        number: row.new_number,
                        kind: DiffKind::Added,
                    }),
                    DiffKind::Context => {}
                }
                previous = Some(index);
            }
            index += 1;
        }
        let count = removed.len().max(added.len());
        for pair in 0..count {
            out.push(SplitRow {
                left: removed.get(pair).copied(),
                right: added.get(pair).copied(),
                gap_before: pair == 0 && gap_before,
            });
        }
    }
    out
}

fn old_number_width(diff: &ParsedDiff) -> usize {
    diff.hunks
        .iter()
        .flat_map(|hunk| &hunk.rows)
        .flat_map(|row| row.old_number)
        .map(|number| number.to_string().len())
        .max()
        .unwrap_or(1)
        .max(2)
}

fn new_number_width(diff: &ParsedDiff) -> usize {
    diff.hunks
        .iter()
        .flat_map(|hunk| &hunk.rows)
        .flat_map(|row| row.new_number)
        .map(|number| number.to_string().len())
        .max()
        .unwrap_or(1)
        .max(2)
}

fn render_side_by_side(
    diff: &ParsedDiff,
    width: usize,
    max_rows: Option<usize>,
    with_hint: bool,
    language: Option<&str>,
) -> Vec<StoredLine> {
    let left_number_width = old_number_width(diff);
    let right_number_width = new_number_width(diff);
    let left_width = width.saturating_sub(3) / 2;
    let right_width = width.saturating_sub(3).saturating_sub(left_width);
    let (keep, hidden) = select_rows(diff, max_rows);
    let mut out = Vec::new();
    let mut rendered_any = false;
    for (hunk_index, hunk) in diff.hunks.iter().enumerate() {
        let explained = row_content_spans(hunk, language);
        let rows = split_hunk_rows(hunk, &keep[hunk_index]);
        let mut first_in_hunk = true;
        for row in rows {
            if rendered_any && (first_in_hunk || row.gap_before) {
                out.push(StoredLine::spans(vec![Span::styled(
                    format!("{}⋮", " ".repeat(left_width + 1)),
                    theme::muted(),
                )]));
            }
            first_in_hunk = false;
            rendered_any = true;
            let left = pane_lines(row.left, hunk, &explained, left_number_width, left_width);
            let right = pane_lines(row.right, hunk, &explained, right_number_width, right_width);
            let height = left.len().max(right.len());
            for line_index in 0..height {
                let mut spans = Vec::new();
                match left.get(line_index) {
                    Some(line) => spans.extend(line.clone()),
                    None => spans.push(Span::raw(" ".repeat(left_width))),
                }
                spans.push(Span::styled(" │ ", theme::muted()));
                match right.get(line_index) {
                    Some(line) => spans.extend(line.clone()),
                    None => spans.push(Span::raw(" ".repeat(right_width))),
                }
                out.push(StoredLine::spans(spans));
            }
        }
    }
    if hidden > 0 {
        out.push(hint_line(hidden, with_hint));
    }
    out
}

fn pane_lines(
    cell: Option<SplitCell>,
    hunk: &DiffHunk,
    explained: &[Vec<Span<'static>>],
    number_width: usize,
    pane_width: usize,
) -> Vec<Vec<Span<'static>>> {
    let Some(cell) = cell else {
        return vec![vec![Span::raw(" ".repeat(pane_width))]];
    };
    let row = &hunk.rows[cell.row_index];
    let fg = kind_fg(row.kind);
    let bg = kind_bg(row.kind);
    let prefix_width = number_width + 2;
    let content_width = pane_width.saturating_sub(prefix_width).max(1);
    let spans = explained
        .get(cell.row_index)
        .cloned()
        .unwrap_or_else(|| vec![Span::raw(row.text.clone())]);
    let content = style_code(spans, fg, bg);
    let wrapped = if content.is_empty() {
        vec![Vec::new()]
    } else {
        wrap_spans_from(&content, content_width, prefix_width)
    };
    wrapped
        .into_iter()
        .enumerate()
        .map(|(line_index, content)| {
            let mut out = if line_index == 0 {
                let mut number_style = Style::default().fg(theme::muted_color());
                let mut sign_style = Style::default().fg(fg);
                if let Some(bg) = bg {
                    number_style = number_style.bg(bg);
                    sign_style = sign_style.bg(bg);
                }
                let number = cell
                    .number
                    .map(|number| format!("{number:>number_width$} "))
                    .unwrap_or_else(|| " ".repeat(number_width + 1));
                vec![
                    Span::styled(number, number_style),
                    Span::styled(kind_sign(cell.kind), sign_style),
                ]
            } else {
                let mut style = Style::default();
                if let Some(bg) = bg {
                    style = style.bg(bg);
                }
                vec![Span::styled(" ".repeat(prefix_width), style)]
            };
            out.extend(content);
            let used: usize = out
                .iter()
                .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
                .sum();
            let pad = pane_width.saturating_sub(used);
            if pad > 0 {
                let mut style = Style::default();
                if let Some(bg) = bg {
                    style = style.bg(bg);
                }
                out.push(Span::styled(" ".repeat(pad), style));
            }
            out
        })
        .collect()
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
        assert_eq!(rows[0].old_number, Some(10));
        assert_eq!(rows[0].new_number, Some(10));
        assert_eq!(rows[1].old_number, Some(11));
        assert_eq!(rows[1].new_number, None);
        assert_eq!(rows[2].old_number, None);
        assert_eq!(rows[2].new_number, Some(11));
        assert_eq!(rows[3].old_number, Some(12));
        assert_eq!(rows[3].new_number, Some(12));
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
        let lines = render_diff(&diff, 60, None, false, None, EditDiffStyle::Classic);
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
        assert_eq!(removed.bg, Some(theme::diff_del_bg()));
        assert!(removed
            .spans
            .iter()
            .any(|span| span.style.fg == Some(theme::diff_del_fg())));
        let added = lines
            .iter()
            .find(|line| text_of(line).contains("+    let x"))
            .unwrap();
        assert_eq!(added.bg, Some(theme::diff_add_bg()));
        assert!(added
            .spans
            .iter()
            .any(|span| span.style.fg == Some(theme::diff_add_fg())));
    }

    #[test]
    fn collapsed_preview_keeps_both_sides_of_a_full_rewrite() {
        // diffy emits one removed run followed by one added run; the collapsed
        // preview must show both sides, not a wall of deletions.
        let mut detail =
            String::from("applied 1 edit(s) to a.rs\n\n--- before\n+++ after\n@@ -1,20 +1,20 @@\n");
        for index in 1..=20 {
            detail.push_str(&format!("-old {index}\n"));
        }
        for index in 1..=20 {
            detail.push_str(&format!("+new {index}\n"));
        }
        let ParsedDetail::Diff(diff) = parse_detail(&detail) else {
            panic!("expected diff");
        };
        for style in EditDiffStyle::ALL {
            let lines = render_diff(&diff, 60, Some(8), true, None, style);
            let text = all_text(&lines);
            assert!(text.contains("-old 1"), "{style:?}: {text}");
            assert!(text.contains("+new 1"), "{style:?}: {text}");
            assert!(text.contains("-old 4"), "{style:?}: {text}");
            assert!(text.contains("+new 4"), "{style:?}: {text}");
            assert!(!text.contains("-old 5"), "{style:?}: {text}");
            assert!(text.contains("… +32 more lines"), "{style:?}: {text}");
        }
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
        let lines = render_diff(&diff, 60, Some(12), true, None, EditDiffStyle::Classic);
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
        let all = render_diff(&diff, 60, None, false, None, EditDiffStyle::Classic);
        let text = all_text(&all);
        assert!(text.contains("⋮"), "{text}");
        assert!(text.contains("-c"), "{text}");
        assert!(text.contains("+Y"), "{text}");

        let collapsed = render_diff(&diff, 60, Some(4), true, None, EditDiffStyle::Classic);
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
        let lines = render_diff(&diff, 40, None, false, None, EditDiffStyle::Classic);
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

    #[test]
    fn gutter_bar_style_drops_row_background_and_uses_a_bar() {
        let ParsedDetail::Diff(diff) = parse_detail(&sample_detail()) else {
            panic!("expected diff");
        };
        let lines = render_diff(&diff, 60, None, false, None, EditDiffStyle::GutterBar);
        let text = all_text(&lines);
        assert!(text.contains("│ 10  fn main() {"), "{text}");
        assert!(text.contains("▌ 11 -    let x = 1;"), "{text}");
        assert!(text.contains("▌ 11 +    let x = 2;"), "{text}");
        let removed = lines
            .iter()
            .find(|line| text_of(line).contains("-    let x"))
            .unwrap();
        assert_eq!(removed.bg, None);
        assert!(removed
            .spans
            .iter()
            .any(|span| span.style.fg == Some(theme::diff_del_fg())));
    }

    #[test]
    fn dual_number_style_shows_old_and_new_columns() {
        let ParsedDetail::Diff(diff) = parse_detail(&sample_detail()) else {
            panic!("expected diff");
        };
        let lines = render_diff(&diff, 60, None, false, None, EditDiffStyle::DualNumbers);
        let text = all_text(&lines);
        assert!(text.contains("10 10 │  fn main() {"), "{text}");
        assert!(text.contains("11    ▌ -    let x = 1;"), "{text}");
        assert!(text.contains("   11 ▌ +    let x = 2;"), "{text}");
        let removed = lines
            .iter()
            .find(|line| text_of(line).contains("-    let x"))
            .unwrap();
        assert_eq!(removed.bg, None);
    }

    #[test]
    fn dual_number_continuation_lines_align_with_the_sign_column() {
        let long = "y".repeat(60);
        let detail = format!("x\n\n--- before\n+++ after\n@@ -1,1 +1,1 @@\n-old\n+{long}");
        let ParsedDetail::Diff(diff) = parse_detail(&detail) else {
            panic!("expected diff");
        };
        let lines = render_diff(&diff, 40, None, false, None, EditDiffStyle::DualNumbers);
        let column = |line: &StoredLine| text_of(line).chars().position(|ch| ch == 'y');
        let first = lines
            .iter()
            .find(|line| text_of(line).contains("+yyy"))
            .expect("first wrapped line");
        let continuation = lines
            .iter()
            .find(|line| text_of(line).starts_with(' ') && text_of(line).contains('y'))
            .expect("continuation line");
        assert_eq!(
            column(continuation),
            column(first),
            "{} vs {}",
            text_of(continuation),
            text_of(first)
        );
    }

    #[test]
    fn emphasis_colors_come_from_the_active_theme() {
        crate::theme::set_theme("light");
        let detail =
            "x\n\n--- before\n+++ after\n@@ -1,1 +1,1 @@\n-let s = \"hello\";\n+let s = \"world\";";
        let ParsedDetail::Diff(diff) = parse_detail(detail) else {
            panic!("expected diff");
        };
        let lines = render_diff(
            &diff,
            60,
            None,
            false,
            Some("a.rs"),
            EditDiffStyle::InlineEmphasis,
        );
        let emphasized = lines
            .iter()
            .flat_map(|line| &line.spans)
            .filter(|span| span.style.add_modifier.contains(Modifier::BOLD))
            .collect::<Vec<_>>();
        assert!(!emphasized.is_empty());
        for span in emphasized {
            assert_ne!(
                span.style.fg, span.style.bg,
                "emphasis bg must contrast with the token fg: {:?}",
                span.content
            );
        }
        assert_eq!(
            theme::diff_emphasis_add_bg(),
            crate::theme::diff_emphasis_add_bg()
        );
        crate::theme::set_theme("dark");
    }

    #[test]
    fn inline_emphasis_highlights_the_changed_token() {
        let ParsedDetail::Diff(diff) = parse_detail(&sample_detail()) else {
            panic!("expected diff");
        };
        let lines = render_diff(&diff, 60, None, false, None, EditDiffStyle::InlineEmphasis);
        let removed = lines
            .iter()
            .find(|line| text_of(line).contains("-    let x"))
            .unwrap();
        assert_eq!(removed.bg, Some(theme::diff_del_bg()));
        let emphasized = removed
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "1")
            .expect("changed token span");
        assert_eq!(emphasized.style.bg, Some(emphasis_del_bg()));
        assert!(emphasized.style.add_modifier.contains(Modifier::BOLD));
        let added = lines
            .iter()
            .find(|line| text_of(line).contains("+    let x"))
            .unwrap();
        let emphasized = added
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "2")
            .expect("changed token span");
        assert_eq!(emphasized.style.bg, Some(emphasis_add_bg()));
    }

    #[test]
    fn gutter_inline_style_highlights_tokens_without_row_background() {
        let ParsedDetail::Diff(diff) = parse_detail(&sample_detail()) else {
            panic!("expected diff");
        };
        let lines = render_diff(&diff, 60, None, false, None, EditDiffStyle::GutterInline);
        let text = all_text(&lines);
        assert!(text.contains("▌ 11 -    let x = 1;"), "{text}");
        let removed = lines
            .iter()
            .find(|line| text_of(line).contains("-    let x"))
            .unwrap();
        assert_eq!(removed.bg, None);
        assert!(removed
            .spans
            .iter()
            .any(|span| span.style.bg == Some(emphasis_del_bg())));
    }

    #[test]
    fn side_by_side_style_renders_panes_and_falls_back_when_narrow() {
        let ParsedDetail::Diff(diff) = parse_detail(&sample_detail()) else {
            panic!("expected diff");
        };
        let wide = render_diff(&diff, 120, None, false, None, EditDiffStyle::SideBySide);
        let text = all_text(&wide);
        assert!(text.contains(" │ "), "{text}");
        assert!(text.contains("-    let x = 1;"), "{text}");
        assert!(text.contains("+    let x = 2;"), "{text}");
        let narrow = render_diff(&diff, 80, None, false, None, EditDiffStyle::SideBySide);
        let text = all_text(&narrow);
        assert!(text.contains("side-by-side needs 100+ cols"), "{text}");
        let classic = render_diff(&diff, 80, None, false, None, EditDiffStyle::Classic);
        assert!(text.starts_with(&all_text(&classic)));
    }

    #[test]
    fn side_by_side_panes_size_their_own_number_columns() {
        // Old numbers are 3 digits (line 100) while new numbers are 2 digits
        // (line 99): each pane must size its own number column, not borrow the
        // other side's width.
        let detail = "x\n\n--- before\n+++ after\n@@ -100,1 +99,1 @@\n-old\n+new";
        let ParsedDetail::Diff(diff) = parse_detail(detail) else {
            panic!("expected diff");
        };
        assert_eq!(old_number_width(&diff), 3);
        assert_eq!(new_number_width(&diff), 2);
        let lines = render_diff(&diff, 110, None, false, None, EditDiffStyle::SideBySide);
        let text = all_text(&lines);
        let row = text.lines().next().expect("row");
        let (left, right) = row.split_once('│').expect("separator");
        assert!(left.contains("100 -old"), "{text}");
        assert!(right.contains("99 +new"), "{text}");
    }

    #[test]
    fn all_styles_fit_width_and_collapse_with_a_hint() {
        let long = "x".repeat(160);
        let detail = format!(
            "applied 1 edit(s) to a.rs\n\n--- before\n+++ after\n@@ -1,1 +1,1 @@\n-old\n+{long}"
        );
        let ParsedDetail::Diff(diff) = parse_detail(&detail) else {
            panic!("expected diff");
        };
        for style in EditDiffStyle::ALL {
            for width in [50usize, 110] {
                let lines = render_diff(&diff, width, None, false, None, style);
                assert!(!lines.is_empty(), "{style:?}");
                for line in &lines {
                    let used: usize = line
                        .spans
                        .iter()
                        .map(|span| unicode_width::UnicodeWidthStr::width(span.content.as_ref()))
                        .sum();
                    assert!(
                        used <= width,
                        "{style:?} at width {width}: {used} {:?}",
                        text_of(line)
                    );
                }
            }
        }

        let mut multi =
            String::from("applied 1 edit(s) to a.rs\n\n--- before\n+++ after\n@@ -1,20 +1,20 @@\n");
        for index in 1..=20 {
            multi.push_str(&format!("-old {index}\n+new {index}\n"));
        }
        let ParsedDetail::Diff(diff) = parse_detail(&multi) else {
            panic!("expected diff");
        };
        for style in EditDiffStyle::ALL {
            let lines = render_diff(&diff, 120, Some(12), true, None, style);
            let text = all_text(&lines);
            assert!(text.contains("-old 1"), "{style:?}: {text}");
            assert!(text.contains("+new 1"), "{style:?}: {text}");
            assert!(
                text.contains("… +28 more lines · Ctrl+O"),
                "{style:?}: {text}"
            );
        }
    }
}

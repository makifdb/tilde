//! Interactive catalog of edit-card diff styles.
//!
//! Run the catalog:
//! `cargo run -p tcode-tui --example edit_styles`
//!
//! Static dump of every style:
//! `cargo run -p tcode-tui --example edit_styles -- --print`
//! `cargo run -p tcode-tui --example edit_styles -- --print --width 100`

#![allow(dead_code)]

#[path = "../src/diff.rs"]
mod diff;
#[path = "../src/highlight.rs"]
mod highlight;
#[path = "../src/markdown.rs"]
mod markdown;
#[path = "../src/theme.rs"]
mod theme;
#[path = "../src/wrap.rs"]
mod wrap;

use std::io::{self, IsTerminal, Stdout};

use crossterm::cursor::{Hide, Show};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::{Frame, Terminal};
use unicode_width::UnicodeWidthStr;

use diff::{DiffHunk, DiffKind, DiffRow, ParsedDetail, ParsedDiff};
use theme::*;

const SMALL_DETAIL: &str = r#"applied 1 edit(s) to src/main.rs

--- before
+++ after
@@ -11,3 +11,4 @@
 fn main() {
     let cfg = Config::load()?;
-    let timeout = 30;
+    let timeout = 60;
+    let retries = 3;
@@ -40,2 +41,2 @@
     if quiet {
-        log("done");
+        log("finished");
"#;

const LONG_DETAIL: &str = r#"applied 1 edit(s) to src/main.rs

--- before
+++ after
@@ -20,3 +20,3 @@
 fn render(config: &Config, width: usize) -> Vec<Line> {
-    let timeout = config.timeout.unwrap_or(DEFAULT_TIMEOUT_MS).max(MIN_TIMEOUT_MS);
+    let timeout = config.timeout.unwrap_or(DEFAULT_TIMEOUT_MS).max(MIN_TIMEOUT_MS) + 1;
     let retries = config.retries.unwrap_or(3);
"#;

const WRITE_DETAIL: &str = r#"wrote 210 bytes to src/config.rs

--- before
+++ after
@@ -0,0 +1,5 @@
+pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
+
+pub const MIN_TIMEOUT_MS: u64 = 5_000;
+pub const MAX_RETRIES: usize = 3;
+pub const BACKOFF_MS: u64 = 250;
"#;

const EMPH_ADD_BG: Color = Color::Indexed(28);
const EMPH_DEL_BG: Color = Color::Indexed(124);

struct Sample {
    name: &'static str,
    label: &'static str,
    detail: &'static str,
}

const SAMPLES: &[Sample] = &[
    Sample {
        name: "Small edit",
        label: "Edit(src/main.rs)",
        detail: SMALL_DETAIL,
    },
    Sample {
        name: "Long lines",
        label: "Edit(src/main.rs)",
        detail: LONG_DETAIL,
    },
    Sample {
        name: "New file",
        label: "Write(src/config.rs)",
        detail: WRITE_DETAIL,
    },
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum StyleKind {
    Current,
    GutterBar,
    DualNumbers,
    InlineEmphasis,
    SideBySide,
    Combined,
}

struct StyleInfo {
    kind: StyleKind,
    key: &'static str,
    name: &'static str,
    desc: &'static str,
}

const STYLES: &[StyleInfo] = &[
    StyleInfo {
        kind: StyleKind::Current,
        key: "0",
        name: "Current",
        desc: "single line number + sign · full-row tint",
    },
    StyleInfo {
        kind: StyleKind::GutterBar,
        key: "A",
        name: "Gutter bar",
        desc: "colored bar · no full-width background wash",
    },
    StyleInfo {
        kind: StyleKind::DualNumbers,
        key: "B",
        name: "Dual line numbers",
        desc: "old / new number columns · colored bar",
    },
    StyleInfo {
        kind: StyleKind::InlineEmphasis,
        key: "C",
        name: "Inline emphasis",
        desc: "current layout · changed-token tint",
    },
    StyleInfo {
        kind: StyleKind::SideBySide,
        key: "D",
        name: "Side-by-side",
        desc: "old / new panes · wide terminals",
    },
    StyleInfo {
        kind: StyleKind::Combined,
        key: "E",
        name: "A + C combined",
        desc: "bar gutter · changed-token highlight (recommended)",
    },
];

#[derive(Clone, Debug)]
pub(crate) struct StoredLine {
    pub spans: Vec<Span<'static>>,
    pub bg: Option<Color>,
}

impl StoredLine {
    fn plain(text: impl Into<String>, style: Style) -> Self {
        Self {
            bg: style.bg,
            spans: vec![Span::styled(text.into(), style)],
        }
    }

    fn spans(spans: Vec<Span<'static>>) -> Self {
        Self { spans, bg: None }
    }
}

struct Options {
    print: bool,
    width: Option<usize>,
}

fn parse_args() -> Options {
    let mut options = Options {
        print: false,
        width: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--print" {
            options.print = true;
        } else if let Some(value) = arg.strip_prefix("--width=") {
            options.width = value.parse().ok();
        } else if arg == "--width" {
            options.width = args.next().and_then(|value| value.parse().ok());
        }
    }
    options
}

fn main() -> io::Result<()> {
    let options = parse_args();
    if options.print || !io::stdout().is_terminal() {
        print_static(options.width.unwrap_or(80));
        return Ok(());
    }
    match run_interactive(options.width)? {
        Some(index) => {
            let style = &STYLES[index];
            println!("selected: {} · {} — {}", style.key, style.name, style.desc);
        }
        None => println!("no style selected"),
    }
    Ok(())
}

fn parse_sample(sample: &Sample) -> ParsedDiff {
    match diff::parse_detail(sample.detail) {
        ParsedDetail::Diff(parsed) => parsed,
        _ => panic!("sample detail did not parse as a diff"),
    }
}

fn render_style(
    kind: StyleKind,
    parsed: &ParsedDiff,
    width: usize,
    numbers: &[Vec<(Option<usize>, Option<usize>)>],
) -> Vec<StoredLine> {
    match kind {
        StyleKind::Current => diff::render_diff(
            parsed,
            width,
            None,
            false,
            Some("src/main.rs"),
            tcode_core::EditDiffStyle::Current,
        ),
        StyleKind::GutterBar => render_gutter_bar(parsed, width),
        StyleKind::DualNumbers => render_dual_numbers(parsed, width, numbers),
        StyleKind::InlineEmphasis => render_inline_emphasis(parsed, width),
        StyleKind::SideBySide => render_side_by_side(parsed, width, numbers),
        StyleKind::Combined => render_gutter_emphasis(parsed, width),
    }
}

fn print_static(width: usize) {
    let width = width.max(40);
    let sample = &SAMPLES[0];
    let parsed = parse_sample(sample);
    let numbers = row_numbers(sample.detail);
    let header = header_lines(sample.label, parsed.added, parsed.removed);

    println!(
        "{}tcode edit diff styles{}  width={width}",
        ansi_fg(Color::Cyan, true),
        RESET
    );
    for style in STYLES {
        let mut lines = header.clone();
        lines.extend(render_style(style.kind, &parsed, width, &numbers));
        println!();
        println!(
            "{}── {} · {} ──{RESET} {}",
            ansi_fg(Color::Cyan, true),
            style.key,
            style.name,
            ansi_fg(Color::DarkGray, false) + style.desc + RESET
        );
        for line in &lines {
            print_line(line, width);
        }
    }
}

struct AppState {
    style: usize,
    sample: usize,
    width: Option<usize>,
}

impl AppState {
    fn next_width(&mut self) {
        self.width = match self.width {
            None => Some(80),
            Some(80) => Some(100),
            Some(100) => Some(120),
            Some(120) => Some(60),
            Some(_) => None,
        };
    }
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
    }
}

fn run_interactive(initial_width: Option<usize>) -> io::Result<Option<usize>> {
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen, Hide)?;
    let guard = TerminalGuard;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;
    let result = event_loop(&mut terminal, initial_width);
    drop(terminal);
    drop(guard);
    result
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    initial_width: Option<usize>,
) -> io::Result<Option<usize>> {
    let mut state = AppState {
        style: 0,
        sample: 0,
        width: initial_width,
    };
    loop {
        terminal.draw(|frame| draw_ui(frame, &state))?;
        let event = event::read()?;
        let Event::Key(key) = event else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Ok(None),
            KeyCode::Char('q') | KeyCode::Esc => return Ok(None),
            KeyCode::Up | KeyCode::Char('k') => {
                state.style = (state.style + STYLES.len() - 1) % STYLES.len();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                state.style = (state.style + 1) % STYLES.len();
            }
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('s') => {
                state.sample = (state.sample + 1) % SAMPLES.len();
            }
            KeyCode::BackTab | KeyCode::Left => {
                state.sample = (state.sample + SAMPLES.len() - 1) % SAMPLES.len();
            }
            KeyCode::Char('w') => state.next_width(),
            KeyCode::Enter => return Ok(Some(state.style)),
            _ => {}
        }
    }
}

fn draw_ui(frame: &mut Frame, state: &AppState) {
    let area = frame.area();
    if area.width < 48 || area.height < 14 {
        frame.render_widget(
            Paragraph::new(format!(
                "terminal too small: {}x{} (need 48x14)",
                area.width, area.height
            ))
            .style(theme::muted()),
            area,
        );
        return;
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(STYLES.len() as u16 + 2),
            Constraint::Min(6),
            Constraint::Length(1),
        ])
        .split(area);
    render_catalog(frame, chunks[0], state);
    render_preview(frame, chunks[1], state);
    let hint = " ↑↓/j/k style · Tab/←→ sample · w width · Enter select · q quit ";
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            wrap::clip_line(hint, chunks[2].width as usize),
            theme::muted(),
        ))),
        chunks[2],
    );
}

fn render_catalog(frame: &mut Frame, area: Rect, state: &AppState) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::accent())
        .title(format!(
            " Edit diff styles · {} alternatives ",
            STYLES.len()
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let inner_width = inner.width as usize;
    let mut lines = Vec::new();
    for (index, style) in STYLES.iter().enumerate() {
        let selected = index == state.style;
        let marker = if selected { " › " } else { "   " };
        let name_field = pad_to(&format!("{} {}", style.key, style.name), 22);
        let desc_width = inner_width.saturating_sub(3 + 22 + 1);
        let desc = wrap::clip_line(style.desc, desc_width);
        let row = format!("{marker}{name_field} {desc}");
        if selected {
            lines.push(Line::from(Span::styled(
                pad_to(&row, inner_width),
                theme::selected(),
            )));
        } else {
            lines.push(Line::from(vec![
                Span::raw("   "),
                Span::styled(format!("{} ", style.key), theme::accent()),
                Span::styled(pad_to(style.name, 20), theme::text()),
                Span::styled(format!(" {desc}"), theme::muted()),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), inner);
}

fn render_preview(frame: &mut Frame, area: Rect, state: &AppState) {
    let sample = &SAMPLES[state.sample];
    let parsed = parse_sample(sample);
    let numbers = row_numbers(sample.detail);
    let available = area.width.saturating_sub(2) as usize;
    let width = state
        .width
        .map(|requested| requested.min(available))
        .unwrap_or(available)
        .max(20);
    let style = &STYLES[state.style];
    let width_label = match state.width {
        Some(requested) if requested == width => format!("{width} · fixed"),
        Some(requested) => format!("{width} · requested {requested}"),
        None => format!("{width} · auto"),
    };
    let title = format!(
        " Preview · {} · {} · width {} ",
        style.name, sample.name, width_label
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::muted())
        .title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut lines = header_lines(sample.label, parsed.added, parsed.removed);
    lines.extend(render_style(style.kind, &parsed, width, &numbers));
    let rendered: Vec<Line> = lines
        .iter()
        .map(|line| stored_line_to_line(line, width))
        .collect();
    frame.render_widget(Paragraph::new(Text::from(rendered)), inner);
}

fn stored_line_to_line(line: &StoredLine, width: usize) -> Line<'static> {
    let mut spans = line.spans.clone();
    if let Some(bg) = line.bg {
        let mut used = 0usize;
        for span in &mut spans {
            span.style = span.style.bg(bg);
            used += UnicodeWidthStr::width(span.content.as_ref());
        }
        let pad = width.saturating_sub(used);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), Style::default().bg(bg)));
        }
    }
    Line::from(spans)
}

fn pad_to(text: &str, width: usize) -> String {
    let used = UnicodeWidthStr::width(text);
    if used >= width {
        text.to_string()
    } else {
        format!("{text}{}", " ".repeat(width - used))
    }
}

fn header_lines(label: &str, added: usize, removed: usize) -> Vec<StoredLine> {
    let mut spans = vec![
        Span::styled("✓ ", Style::default().fg(OK)),
        Span::styled(label.to_string(), accent()),
    ];
    if added > 0 {
        spans.push(Span::styled(format!(" +{added}"), diff_add()));
    }
    if removed > 0 {
        spans.push(Span::styled(format!(" -{removed}"), diff_del()));
    }
    vec![StoredLine::spans(spans)]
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

fn kind_fg(kind: DiffKind) -> Color {
    match kind {
        DiffKind::Added => DIFF_ADD_FG,
        DiffKind::Removed => DIFF_DEL_FG,
        DiffKind::Context => SUBTLE,
    }
}

fn kind_bg(kind: DiffKind) -> Option<Color> {
    match kind {
        DiffKind::Added => Some(DIFF_ADD_BG),
        DiffKind::Removed => Some(DIFF_DEL_BG),
        DiffKind::Context => None,
    }
}

fn kind_sign(kind: DiffKind) -> &'static str {
    match kind {
        DiffKind::Added => "+",
        DiffKind::Removed => "-",
        DiffKind::Context => " ",
    }
}

fn gap_line(indent: usize) -> StoredLine {
    StoredLine::plain(format!("{}⋮", " ".repeat(indent)), muted())
}

fn highlight_hunk(hunk: &DiffHunk) -> Vec<Vec<Span<'static>>> {
    highlight::highlight_hunk(hunk, Some("src/main.rs"))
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

fn render_gutter_bar(diff: &ParsedDiff, width: usize) -> Vec<StoredLine> {
    let nw = number_width(diff);
    let prefix_width = nw + 4;
    let content_width = width.saturating_sub(prefix_width).max(1);
    let mut out = Vec::new();
    for (hunk_index, hunk) in diff.hunks.iter().enumerate() {
        if hunk_index > 0 {
            out.push(gap_line(nw + 3));
        }
        let explained = highlight_hunk(hunk);
        for (row_index, row) in hunk.rows.iter().enumerate() {
            let fg = kind_fg(row.kind);
            let (bar, bar_color) = match row.kind {
                DiffKind::Context => ("│", MUTED),
                _ => ("▌", fg),
            };
            let content = style_code(explained[row_index].clone(), fg, None);
            let wrapped = if content.is_empty() {
                vec![Vec::new()]
            } else {
                markdown::wrap_spans_from(&content, content_width, prefix_width)
            };
            for (line_index, content) in wrapped.into_iter().enumerate() {
                let mut spans = if line_index == 0 {
                    vec![
                        Span::styled(format!("{bar} "), Style::default().fg(bar_color)),
                        Span::styled(format!("{:>nw$} ", row.number), Style::default().fg(MUTED)),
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
    out
}

fn render_gutter_emphasis(diff: &ParsedDiff, width: usize) -> Vec<StoredLine> {
    let nw = number_width(diff);
    let prefix_width = nw + 4;
    let content_width = width.saturating_sub(prefix_width).max(1);
    let emphasis = emphasis_ranges(diff);
    let mut out = Vec::new();
    for (hunk_index, hunk) in diff.hunks.iter().enumerate() {
        if hunk_index > 0 {
            out.push(gap_line(nw + 3));
        }
        let explained = highlight_hunk(hunk);
        for (row_index, row) in hunk.rows.iter().enumerate() {
            let fg = kind_fg(row.kind);
            let (bar, bar_color) = match row.kind {
                DiffKind::Context => ("│", MUTED),
                _ => ("▌", fg),
            };
            let content = emphasized_spans(
                &explained[row_index],
                row,
                fg,
                None,
                emphasis[hunk_index][row_index],
                row.kind,
            );
            let wrapped = if content.is_empty() {
                vec![Vec::new()]
            } else {
                markdown::wrap_spans_from(&content, content_width, prefix_width)
            };
            for (line_index, content) in wrapped.into_iter().enumerate() {
                let mut spans = if line_index == 0 {
                    vec![
                        Span::styled(format!("{bar} "), Style::default().fg(bar_color)),
                        Span::styled(format!("{:>nw$} ", row.number), Style::default().fg(MUTED)),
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
    out
}

fn render_dual_numbers(
    diff: &ParsedDiff,
    width: usize,
    numbers: &[Vec<(Option<usize>, Option<usize>)>],
) -> Vec<StoredLine> {
    let nw = number_width(diff);
    let prefix_width = nw * 2 + 6;
    let content_width = width.saturating_sub(prefix_width).max(1);
    let mut out = Vec::new();
    for (hunk_index, hunk) in diff.hunks.iter().enumerate() {
        if hunk_index > 0 {
            out.push(gap_line(prefix_width.saturating_sub(2)));
        }
        let explained = highlight_hunk(hunk);
        for (row_index, row) in hunk.rows.iter().enumerate() {
            let (old, new) = numbers[hunk_index][row_index];
            let fg = kind_fg(row.kind);
            let (bar, bar_color) = match row.kind {
                DiffKind::Context => ("│", MUTED),
                _ => ("▌", fg),
            };
            let old_style = match row.kind {
                DiffKind::Removed => Style::default().fg(DIFF_DEL_FG),
                _ => Style::default().fg(MUTED),
            };
            let new_style = match row.kind {
                DiffKind::Added => Style::default().fg(DIFF_ADD_FG),
                _ => Style::default().fg(MUTED),
            };
            let old_text = old.map(|n| format!("{n:>nw$}")).unwrap_or(" ".repeat(nw));
            let new_text = new.map(|n| format!("{n:>nw$}")).unwrap_or(" ".repeat(nw));
            let content = style_code(explained[row_index].clone(), fg, None);
            let wrapped = if content.is_empty() {
                vec![Vec::new()]
            } else {
                markdown::wrap_spans_from(&content, content_width, prefix_width)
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
    out
}

fn row_numbers(detail: &str) -> Vec<Vec<(Option<usize>, Option<usize>)>> {
    let lines: Vec<&str> = detail
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .collect();
    let mut out = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let Some((old_start, old_count, new_start, new_count)) =
            parse_hunk_header(lines[index].trim_end())
        else {
            index += 1;
            continue;
        };
        let (mut old_left, mut new_left) = (old_count, new_count);
        let (mut old, mut new) = (old_start, new_start);
        let mut rows = Vec::new();
        index += 1;
        while index < lines.len() && (old_left > 0 || new_left > 0) {
            let line = lines[index];
            if line.starts_with('\\') {
                index += 1;
                continue;
            }
            if line.starts_with('+') {
                if new_left == 0 {
                    break;
                }
                rows.push((None, Some(new)));
                new += 1;
                new_left -= 1;
            } else if line.starts_with('-') {
                if old_left == 0 {
                    break;
                }
                rows.push((Some(old), None));
                old += 1;
                old_left -= 1;
            } else if line.starts_with(' ') || line.is_empty() {
                if old_left == 0 || new_left == 0 {
                    break;
                }
                rows.push((Some(old), Some(new)));
                old += 1;
                new += 1;
                old_left -= 1;
                new_left -= 1;
            } else {
                break;
            }
            index += 1;
        }
        if !rows.is_empty() {
            out.push(rows);
        }
    }
    out
}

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

/// Character range (start, end) of the changed middle for paired rows.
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

fn render_inline_emphasis(diff: &ParsedDiff, width: usize) -> Vec<StoredLine> {
    let nw = number_width(diff);
    let prefix_width = nw + 2;
    let content_width = width.saturating_sub(prefix_width).max(1);
    let emphasis = emphasis_ranges(diff);
    let mut out = Vec::new();
    for (hunk_index, hunk) in diff.hunks.iter().enumerate() {
        if hunk_index > 0 {
            out.push(gap_line(nw + 1));
        }
        let explained = highlight_hunk(hunk);
        for (row_index, row) in hunk.rows.iter().enumerate() {
            let fg = kind_fg(row.kind);
            let bg = kind_bg(row.kind);
            let emphasis = emphasis[hunk_index][row_index];
            let content = emphasized_spans(&explained[row_index], row, fg, bg, emphasis, row.kind);
            let wrapped = if content.is_empty() {
                vec![Vec::new()]
            } else {
                markdown::wrap_spans_from(&content, content_width, prefix_width)
            };
            for (line_index, content) in wrapped.into_iter().enumerate() {
                let mut spans = if line_index == 0 {
                    let mut number = Style::default().fg(MUTED);
                    let mut sign = Style::default().fg(fg);
                    if let Some(bg) = bg {
                        number = number.bg(bg);
                        sign = sign.bg(bg);
                    }
                    vec![
                        Span::styled(format!("{:>nw$} ", row.number), number),
                        Span::styled(kind_sign(row.kind), sign),
                    ]
                } else {
                    let mut style = Style::default();
                    if let Some(bg) = bg {
                        style = style.bg(bg);
                    }
                    vec![Span::styled(" ".repeat(prefix_width), style)]
                };
                spans.extend(content);
                if let Some(bg) = bg {
                    let used: usize = spans
                        .iter()
                        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
                        .sum();
                    let pad = width.saturating_sub(used);
                    if pad > 0 {
                        spans.push(Span::styled(" ".repeat(pad), Style::default().bg(bg)));
                    }
                }
                out.push(StoredLine::spans(spans));
            }
        }
    }
    out
}

fn emphasized_spans(
    spans: &[Span<'static>],
    row: &DiffRow,
    fg: Color,
    bg: Option<Color>,
    emphasis: Option<(usize, usize)>,
    kind: DiffKind,
) -> Vec<Span<'static>> {
    let base = |mut style: Style| {
        if style.fg.is_none() {
            style = style.fg(fg);
        }
        if let Some(bg) = bg {
            style = style.bg(bg);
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
    let start = char_to_byte(&row.text, start_char);
    let end = char_to_byte(&row.text, end_char);
    if text != row.text {
        return spans
            .iter()
            .map(|span| Span::styled(span.content.clone(), base(span.style)))
            .collect();
    }
    let emphasis_bg = match kind {
        DiffKind::Added => EMPH_ADD_BG,
        DiffKind::Removed => EMPH_DEL_BG,
        DiffKind::Context => unreachable!(),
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
            let mut style = base(span.style).bg(emphasis_bg);
            style = style.add_modifier(Modifier::BOLD);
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

struct SplitRow {
    left: Option<(usize, Option<usize>, DiffKind)>,
    right: Option<(usize, Option<usize>, DiffKind)>,
}

fn render_side_by_side(
    diff: &ParsedDiff,
    width: usize,
    numbers: &[Vec<(Option<usize>, Option<usize>)>],
) -> Vec<StoredLine> {
    let nw = number_width(diff);
    let left_width = width.saturating_sub(3) / 2;
    let right_width = width.saturating_sub(3).saturating_sub(left_width);
    let mut out = Vec::new();
    for (hunk_index, hunk) in diff.hunks.iter().enumerate() {
        if hunk_index > 0 {
            out.push(StoredLine::spans(vec![
                Span::raw(" ".repeat(left_width)),
                Span::styled(" ⋮", muted()),
            ]));
        }
        let explained = highlight_hunk(hunk);
        let rows = split_rows(hunk, hunk_index, numbers);
        for split in rows {
            let left = split.left.map(|(row_index, number, kind)| {
                pane_lines(&explained[row_index], number, kind, nw, left_width)
            });
            let right = split.right.map(|(row_index, number, kind)| {
                pane_lines(&explained[row_index], number, kind, nw, right_width)
            });
            let left_height = left.as_ref().map(|lines| lines.len()).unwrap_or(0);
            let right_height = right.as_ref().map(|lines| lines.len()).unwrap_or(0);
            let height = left_height.max(right_height).max(1);
            for line_index in 0..height {
                let mut spans = Vec::new();
                match left.as_ref().and_then(|lines| lines.get(line_index)) {
                    Some(line) => spans.extend(line.clone()),
                    None => spans.push(Span::raw(" ".repeat(left_width))),
                }
                spans.push(Span::styled(" │ ", muted()));
                match right.as_ref().and_then(|lines| lines.get(line_index)) {
                    Some(line) => spans.extend(line.clone()),
                    None => spans.push(Span::raw(" ".repeat(right_width))),
                }
                out.push(StoredLine::spans(spans));
            }
        }
    }
    out
}

fn split_rows(
    hunk: &DiffHunk,
    hunk_index: usize,
    numbers: &[Vec<(Option<usize>, Option<usize>)>],
) -> Vec<SplitRow> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < hunk.rows.len() {
        if hunk.rows[index].kind == DiffKind::Context {
            let (old, new) = numbers[hunk_index][index];
            out.push(SplitRow {
                left: Some((index, old, DiffKind::Context)),
                right: Some((index, new, DiffKind::Context)),
            });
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
        let count = removed.len().max(added.len());
        for pair_index in 0..count {
            let left = removed
                .get(pair_index)
                .map(|&row| (row, numbers[hunk_index][row].0, DiffKind::Removed));
            let right = added
                .get(pair_index)
                .map(|&row| (row, numbers[hunk_index][row].1, DiffKind::Added));
            out.push(SplitRow { left, right });
        }
    }
    out
}

fn pane_lines(
    spans: &[Span<'static>],
    number: Option<usize>,
    kind: DiffKind,
    nw: usize,
    pane_width: usize,
) -> Vec<Vec<Span<'static>>> {
    let prefix_width = nw + 2;
    let content_width = pane_width.saturating_sub(prefix_width).max(1);
    let fg = kind_fg(kind);
    let bg = kind_bg(kind);
    let content = style_code(spans.to_vec(), fg, bg);
    let wrapped = if content.is_empty() {
        vec![Vec::new()]
    } else {
        markdown::wrap_spans_from(&content, content_width, prefix_width)
    };
    wrapped
        .into_iter()
        .enumerate()
        .map(|(line_index, content)| {
            let mut out = if line_index == 0 {
                let mut number_style = Style::default().fg(MUTED);
                let mut sign_style = Style::default().fg(fg);
                if let Some(bg) = bg {
                    number_style = number_style.bg(bg);
                    sign_style = sign_style.bg(bg);
                }
                vec![
                    Span::styled(
                        format!(
                            "{:>nw$} ",
                            number.map(|n| n.to_string()).unwrap_or_default()
                        ),
                        number_style,
                    ),
                    Span::styled(kind_sign(kind), sign_style),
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

fn print_line(line: &StoredLine, width: usize) {
    let mut out = String::new();
    let mut used = 0usize;
    for span in &line.spans {
        let mut style = span.style;
        if let Some(bg) = line.bg {
            style = style.bg(bg);
        }
        out.push_str(&sgr(style));
        out.push_str(span.content.as_ref());
        out.push_str(RESET);
        used += UnicodeWidthStr::width(span.content.as_ref());
    }
    if let Some(bg) = line.bg {
        let pad = width.saturating_sub(used);
        if pad > 0 {
            out.push_str(&sgr(Style::default().bg(bg)));
            out.push_str(&" ".repeat(pad));
            out.push_str(RESET);
        }
    }
    println!("{out}");
}

const RESET: &str = "\x1b[0m";

fn ansi_fg(color: Color, bold: bool) -> String {
    let mut codes = Vec::new();
    if bold {
        codes.push("1".to_string());
    }
    codes.push(color_code(color, false));
    format!("\x1b[{}m", codes.join(";"))
}

fn sgr(style: Style) -> String {
    let mut codes = Vec::new();
    if style.add_modifier.contains(Modifier::BOLD) {
        codes.push("1".to_string());
    }
    if style.add_modifier.contains(Modifier::DIM) {
        codes.push("2".to_string());
    }
    if style.add_modifier.contains(Modifier::ITALIC) {
        codes.push("3".to_string());
    }
    if style.add_modifier.contains(Modifier::UNDERLINED) {
        codes.push("4".to_string());
    }
    if style.add_modifier.contains(Modifier::REVERSED) {
        codes.push("7".to_string());
    }
    if style.add_modifier.contains(Modifier::CROSSED_OUT) {
        codes.push("9".to_string());
    }
    if let Some(fg) = style.fg {
        codes.push(color_code(fg, false));
    }
    if let Some(bg) = style.bg {
        codes.push(color_code(bg, true));
    }
    if codes.is_empty() {
        String::new()
    } else {
        format!("\x1b[{}m", codes.join(";"))
    }
}

fn color_code(color: Color, bg: bool) -> String {
    let base = if bg { 40 } else { 30 };
    let bright = if bg { 100 } else { 90 };
    let code = match color {
        Color::Reset => return String::new(),
        Color::Black => base,
        Color::Red => base + 1,
        Color::Green => base + 2,
        Color::Yellow => base + 3,
        Color::Blue => base + 4,
        Color::Magenta => base + 5,
        Color::Cyan => base + 6,
        Color::Gray => base + 7,
        Color::DarkGray => bright,
        Color::LightRed => bright + 1,
        Color::LightGreen => bright + 2,
        Color::LightYellow => bright + 3,
        Color::LightBlue => bright + 4,
        Color::LightMagenta => bright + 5,
        Color::LightCyan => bright + 6,
        Color::White => bright + 7,
        Color::Indexed(index) => {
            return format!("{};5;{}", if bg { 48 } else { 38 }, index);
        }
        Color::Rgb(r, g, b) => {
            return format!("{};2;{};{};{}", if bg { 48 } else { 38 }, r, g, b);
        }
    };
    code.to_string()
}

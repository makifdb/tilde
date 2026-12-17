use pulldown_cmark::{
    Alignment, CodeBlockKind, Event as MdEvent, HeadingLevel, Options, Parser, Tag, TagEnd,
};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

use crate::theme;
use crate::wrap::{display_cells, display_width, wrap_preformatted_from};

const CODE_BG: Color = theme::CODE_BG;
const INLINE_CODE_BG: Color = theme::INLINE_CODE_BG;

#[derive(Debug, Clone, PartialEq)]
pub struct MarkdownLine {
    pub spans: Vec<Span<'static>>,
    pub bg: Option<Color>,
}

impl MarkdownLine {
    pub fn width(&self) -> usize {
        self.spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum()
    }
}

#[derive(Debug, Clone)]
struct Cell {
    text: String,
    width: usize,
    style: Style,
}

impl Cell {
    fn new(text: impl Into<String>, style: Style) -> Self {
        let text = text.into();
        let width = display_width(&text);
        Self { text, width, style }
    }

    fn space(style: Style) -> Self {
        Self {
            text: " ".to_string(),
            width: 1,
            style,
        }
    }

    fn is_whitespace(&self) -> bool {
        self.text.chars().all(char::is_whitespace)
    }
}

#[derive(Debug, Clone)]
struct ListState {
    ordered: bool,
    next: u64,
}

#[derive(Debug, Clone)]
struct ItemState {
    first: Vec<Span<'static>>,
    cont: Vec<Span<'static>>,
    started: bool,
}

#[derive(Debug, Clone)]
struct LinkState {
    dest: String,
    text: String,
    image: bool,
}

#[derive(Debug, Clone)]
struct TableState {
    alignments: Vec<Alignment>,
    rows: Vec<Vec<Vec<Cell>>>,
    header_rows: usize,
    current_row: Vec<Vec<Cell>>,
    current_cell: Vec<Cell>,
    in_cell: bool,
}

/// Per-call Markdown rendering options.
#[derive(Clone, Copy, Debug, Default)]
pub struct MarkdownOptions {
    /// Base style merged into prose spans (thinking blocks use muted italic).
    /// Code blocks and inline code keep their own styling.
    pub prose_style: Style,
    /// Turn single newlines inside paragraphs into line breaks instead of
    /// spaces. Used for thinking blocks, which rely on line structure.
    pub preserve_soft_breaks: bool,
}

struct Renderer {
    width: usize,
    options: MarkdownOptions,
    out: Vec<MarkdownLine>,
    cells: Vec<Cell>,
    prefix: Vec<Span<'static>>,
    cont_prefix: Vec<Span<'static>>,
    quote_depth: usize,
    lists: Vec<ListState>,
    items: Vec<ItemState>,
    heading: Option<HeadingLevel>,
    code: String,
    code_lang: Option<String>,
    in_code: bool,
    bold: usize,
    italic: usize,
    strike: usize,
    link: Option<LinkState>,
    table: Option<TableState>,
}

/// Renders CommonMark/GFM-ish text into display-width wrapped styled lines.
/// Incomplete constructs (for example an open code fence) render from the
/// events parsed so far; callers can re-render as streaming text grows.
pub fn render_markdown(text: &str, width: usize) -> Vec<MarkdownLine> {
    render_markdown_with(text, width, MarkdownOptions::default())
}

/// Like [`render_markdown`] with explicit prose/soft-break options.
pub fn render_markdown_with(
    text: &str,
    width: usize,
    options: MarkdownOptions,
) -> Vec<MarkdownLine> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut parser_options = Options::empty();
    parser_options.insert(Options::ENABLE_STRIKETHROUGH);
    parser_options.insert(Options::ENABLE_TASKLISTS);
    parser_options.insert(Options::ENABLE_TABLES);
    let mut renderer = Renderer::new(width.max(1), options);
    for event in Parser::new_ext(text, parser_options) {
        renderer.event(event);
    }
    renderer.finish()
}

/// Wraps already styled spans without parsing Markdown. Used for styled lines
/// that are already logical (for example diff previews) when a transcript cell
/// is rendered at a new width.
pub fn wrap_spans(spans: &[Span<'static>], width: usize) -> Vec<Vec<Span<'static>>> {
    wrap_spans_from(spans, width, 0)
}

/// Like [`wrap_spans`] for spans that start at display column `start_column`,
/// so tabs expand to the correct stops.
pub fn wrap_spans_from(
    spans: &[Span<'static>],
    width: usize,
    start_column: usize,
) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let mut cells: Vec<Cell> = Vec::new();
    let mut column = start_column;
    for span in spans {
        for cell in display_cells(span.content.as_ref(), column) {
            column += cell.width;
            cells.push(Cell {
                text: cell.text,
                width: cell.width,
                style: span.style,
            });
        }
    }
    wrap_cells_hard(cells, width)
        .into_iter()
        .map(|line| line.spans)
        .collect()
}

impl Renderer {
    fn new(width: usize, options: MarkdownOptions) -> Self {
        Self {
            width,
            options,
            out: Vec::new(),
            cells: Vec::new(),
            prefix: Vec::new(),
            cont_prefix: Vec::new(),
            quote_depth: 0,
            lists: Vec::new(),
            items: Vec::new(),
            heading: None,
            code: String::new(),
            code_lang: None,
            in_code: false,
            bold: 0,
            italic: 0,
            strike: 0,
            link: None,
            table: None,
        }
    }

    fn event(&mut self, event: MdEvent<'_>) {
        match event {
            MdEvent::Start(tag) => self.start(tag),
            MdEvent::End(tag) => self.end(tag),
            MdEvent::Text(text) => {
                if self.in_code {
                    self.code.push_str(&text);
                } else {
                    if let Some(link) = self.link.as_mut() {
                        link.text.push_str(&text);
                    }
                    let style = self.inline_style();
                    self.push_text(&text, style);
                }
            }
            MdEvent::Code(text) => {
                let mut style = self
                    .inline_style()
                    .fg(theme::INLINE_CODE_FG)
                    .bg(INLINE_CODE_BG);
                if self
                    .options
                    .prose_style
                    .add_modifier
                    .contains(Modifier::ITALIC)
                {
                    style = style.remove_modifier(Modifier::ITALIC);
                }
                self.push_text(&text, style);
            }
            MdEvent::SoftBreak => {
                if self.in_table_cell() {
                    self.push_space(self.inline_style());
                } else if self.options.preserve_soft_breaks {
                    self.flush();
                } else if self.cells.last().map(|cell| cell.text.as_str()) != Some(" ") {
                    self.push_text(" ", self.inline_style());
                }
            }
            MdEvent::HardBreak => {
                if self.in_table_cell() {
                    self.push_space(self.inline_style());
                } else {
                    self.flush();
                }
            }
            MdEvent::Rule => {
                self.flush();
                self.blank_line();
                let prefix = self.quote_prefix();
                let used = span_width(&prefix);
                let rule = "─".repeat(self.width.saturating_sub(used).max(1));
                let mut spans = prefix;
                spans.push(Span::styled(rule, theme::muted()));
                self.out.push(MarkdownLine { spans, bg: None });
                self.blank_line();
            }
            MdEvent::TaskListMarker(checked) => {
                let marker = if checked { "☑ " } else { "☐ " };
                self.push_text(marker, self.inline_style().fg(theme::ACCENT));
            }
            MdEvent::InlineHtml(text) => {
                if is_break_tag(&text) {
                    if self.in_table_cell() {
                        self.push_space(self.inline_style());
                    } else {
                        self.flush();
                    }
                } else if self.in_table_cell() {
                    // Raw HTML tags inside table cells are markup; keep the cell text clean.
                } else {
                    self.push_text(&text, theme::muted());
                }
            }
            MdEvent::Html(text) => {
                self.push_text(&text, theme::muted());
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                if let Some(item) = self.items.last_mut() {
                    self.prefix = if item.started {
                        item.cont.clone()
                    } else {
                        item.started = true;
                        item.first.clone()
                    };
                    self.cont_prefix = item.cont.clone();
                } else {
                    self.reset_block_prefix();
                }
            }
            Tag::Heading { level, .. } => {
                self.flush();
                self.heading = Some(level);
                self.reset_block_prefix();
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.blank_line();
                self.quote_depth += 1;
                self.reset_block_prefix();
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                self.in_code = true;
                self.code.clear();
                self.code_lang = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split_whitespace()
                        .next()
                        .map(|lang| lang.trim().to_ascii_lowercase())
                        .filter(|lang| !lang.is_empty()),
                    CodeBlockKind::Indented => None,
                };
            }
            Tag::List(start) => {
                self.flush();
                self.lists.push(ListState {
                    ordered: start.is_some(),
                    next: start.unwrap_or(1),
                });
            }
            Tag::Item => {
                self.flush();
                let (first, cont) = self.item_prefixes();
                self.prefix = first.clone();
                self.cont_prefix = cont.clone();
                self.items.push(ItemState {
                    first,
                    cont,
                    started: false,
                });
            }
            Tag::Strong => self.bold += 1,
            Tag::Emphasis => self.italic += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { dest_url, .. } => {
                self.link = Some(LinkState {
                    dest: dest_url.into_string(),
                    text: String::new(),
                    image: false,
                });
            }
            Tag::Image { dest_url, .. } => {
                self.link = Some(LinkState {
                    dest: dest_url.into_string(),
                    text: String::new(),
                    image: true,
                });
                self.push_text("[image] ", theme::muted());
            }
            Tag::HtmlBlock => {
                self.flush();
                self.blank_line();
                self.reset_block_prefix();
            }
            Tag::Table(alignments) => {
                self.flush();
                self.table = Some(TableState {
                    alignments,
                    rows: Vec::new(),
                    header_rows: 0,
                    current_row: Vec::new(),
                    current_cell: Vec::new(),
                    in_cell: false,
                });
            }
            Tag::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.current_row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    table.current_row.clear();
                }
            }
            Tag::TableCell => {
                if let Some(table) = self.table.as_mut() {
                    table.current_cell.clear();
                    table.in_cell = true;
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                if self.items.is_empty() {
                    self.blank_line();
                } else if let Some(item) = self.items.last() {
                    self.prefix = item.cont.clone();
                    self.cont_prefix = item.cont.clone();
                }
            }
            TagEnd::Heading(_) => {
                self.flush();
                self.heading = None;
                self.blank_line();
                self.reset_block_prefix();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote_depth = self.quote_depth.saturating_sub(1);
                self.blank_line();
                self.reset_block_prefix();
            }
            TagEnd::CodeBlock => {
                self.in_code = false;
                self.emit_code();
                self.code_lang = None;
                self.blank_line();
                self.reset_block_prefix();
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                if self.lists.is_empty() {
                    self.blank_line();
                }
                if let Some(item) = self.items.last() {
                    self.prefix = item.cont.clone();
                    self.cont_prefix = item.cont.clone();
                } else {
                    self.reset_block_prefix();
                }
            }
            TagEnd::Item => {
                self.flush();
                self.items.pop();
                if let Some(item) = self.items.last() {
                    self.prefix = item.cont.clone();
                    self.cont_prefix = item.cont.clone();
                } else {
                    self.reset_block_prefix();
                }
            }
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link | TagEnd::Image => {
                if let Some(link) = self.link.take() {
                    let text = link.text.trim();
                    if self.table.is_none()
                        && !link.dest.is_empty()
                        && (link.image || text != link.dest)
                    {
                        let style = theme::muted();
                        self.push_text(" (", style);
                        self.push_text(&link.dest, style);
                        self.push_text(")", style);
                    }
                }
            }
            TagEnd::HtmlBlock => {
                self.flush();
                self.blank_line();
                self.reset_block_prefix();
            }
            TagEnd::TableCell => {
                if let Some(table) = self.table.as_mut() {
                    table.in_cell = false;
                    let cell = std::mem::take(&mut table.current_cell);
                    table.current_row.push(cell);
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    let row = std::mem::take(&mut table.current_row);
                    table.rows.push(row);
                }
            }
            TagEnd::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    let row = std::mem::take(&mut table.current_row);
                    table.rows.push(row);
                    table.header_rows = table.rows.len();
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.emit_table(table);
                    self.blank_line();
                    self.reset_block_prefix();
                }
            }
            _ => {}
        }
    }

    fn inline_style(&self) -> Style {
        let mut style = self.options.prose_style;
        if self.quote_depth > 0 && style.fg.is_none() {
            style = style.fg(theme::SUBTLE);
        }
        if let Some(level) = self.heading {
            if style.fg.is_none() {
                style = style.fg(heading_color(level));
            }
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.bold > 0 {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.italic > 0 {
            style = style.add_modifier(Modifier::ITALIC);
        }
        if self.strike > 0 {
            style = style.add_modifier(Modifier::CROSSED_OUT);
        }
        if self.link.is_some() {
            style = style.fg(theme::LINK).add_modifier(Modifier::UNDERLINED);
        }
        style
    }

    fn in_table_cell(&self) -> bool {
        self.table.as_ref().map(|t| t.in_cell).unwrap_or(false)
    }

    fn push_space(&mut self, style: Style) {
        let last = if let Some(table) = self.table.as_ref() {
            if table.in_cell {
                table.current_cell.last().map(|cell| cell.text.as_str())
            } else {
                None
            }
        } else {
            self.cells.last().map(|cell| cell.text.as_str())
        };
        if last != Some(" ") {
            self.push_text(" ", style);
        }
    }

    fn push_text(&mut self, text: &str, style: Style) {
        if let Some(table) = self.table.as_mut() {
            if table.in_cell {
                for (index, part) in text.split('\n').enumerate() {
                    if index > 0 {
                        table.current_cell.push(Cell::space(style));
                    }
                    for cell in display_cells(part, 0) {
                        table.current_cell.push(Cell {
                            text: cell.text,
                            width: cell.width,
                            style,
                        });
                    }
                }
            }
            return;
        }
        for (index, part) in text.split('\n').enumerate() {
            if index > 0 {
                self.flush();
            }
            for cell in display_cells(part, 0) {
                self.cells.push(Cell {
                    text: cell.text,
                    width: cell.width,
                    style,
                });
            }
        }
    }

    fn flush(&mut self) {
        if self.cells.is_empty() {
            return;
        }
        let cells = std::mem::take(&mut self.cells);
        let lines = wrap_cells(cells, &self.prefix, &self.cont_prefix, self.width);
        self.out.extend(lines);
        if let Some(item) = self.items.last() {
            self.prefix = item.cont.clone();
            self.cont_prefix = item.cont.clone();
        }
    }

    fn emit_table(&mut self, table: TableState) {
        let prefix = if let Some(item) = self.items.last() {
            item.cont.clone()
        } else {
            self.quote_prefix()
        };
        let prefix_width = span_width(&prefix);
        let available = self.width.saturating_sub(prefix_width);
        let cols = table
            .alignments
            .len()
            .max(table.rows.iter().map(Vec::len).max().unwrap_or(0));
        if cols == 0 {
            return;
        }

        let mut rows: Vec<Vec<Vec<Cell>>> = Vec::with_capacity(table.rows.len());
        let mut natural = vec![1usize; cols];
        for row in table.rows {
            let mut cells = row;
            while cells.len() < cols {
                cells.push(Vec::new());
            }
            cells.truncate(cols);
            for (index, cell) in cells.iter().enumerate() {
                natural[index] = natural[index].max(cells_width(cell));
            }
            rows.push(cells);
        }

        let overhead = cols * 3 + 1;
        let min_grid_width = overhead + cols * 2;
        if available < min_grid_width {
            let header_rows = table.header_rows.min(rows.len());
            self.emit_table_fallback(&rows, header_rows, &prefix, available);
            return;
        }

        let widths = fit_columns(&natural, available - overhead);
        let border = theme::muted();
        let mut out = Vec::new();
        out.push(table_border(&prefix, &widths, "┌", "┬", "┐", border));
        let header_rows = table.header_rows.min(rows.len());
        for row in &rows[..header_rows] {
            out.extend(table_row_lines(
                row,
                &widths,
                &table.alignments,
                true,
                &prefix,
                border,
            ));
        }
        if header_rows > 0 && rows.len() > header_rows {
            out.push(table_border(&prefix, &widths, "├", "┼", "┤", border));
        }
        for row in &rows[header_rows..] {
            out.extend(table_row_lines(
                row,
                &widths,
                &table.alignments,
                false,
                &prefix,
                border,
            ));
        }
        out.push(table_border(&prefix, &widths, "└", "┴", "┘", border));
        self.out.extend(out);
    }

    fn emit_table_fallback(
        &mut self,
        rows: &[Vec<Vec<Cell>>],
        header_rows: usize,
        prefix: &[Span<'static>],
        available: usize,
    ) {
        let border = theme::muted();
        for (index, row) in rows.iter().enumerate() {
            let header = index < header_rows;
            let mut cells = Vec::new();
            for (col, cell) in row.iter().enumerate() {
                if col > 0 {
                    cells.extend([
                        Cell::space(border),
                        Cell::new("│", border),
                        Cell::space(border),
                    ]);
                }
                for cell in cell {
                    let mut cell = cell.clone();
                    if header {
                        cell.style = header_style(cell.style);
                    }
                    cells.push(cell);
                }
            }
            self.out
                .extend(wrap_cells(cells, prefix, prefix, self.width));
            if header && index + 1 == header_rows && header_rows < rows.len() {
                let mut spans = prefix.to_vec();
                spans.push(Span::styled("─".repeat(available.max(1)), border));
                self.out.push(MarkdownLine { spans, bg: None });
            }
        }
    }

    fn emit_code(&mut self) {
        let content = self.code.strip_suffix('\n').unwrap_or(&self.code);
        let lang = self.code_lang.take();
        let highlighted = crate::highlight::highlight_lines(content, lang.as_deref());
        let mut prefix = self.quote_prefix();
        prefix.push(Span::raw("  "));
        let prefix_width = span_width(&prefix);
        let inner = self.width.saturating_sub(prefix_width).max(1);
        if let Some(lang) = lang.as_deref() {
            let mut spans = self.quote_prefix();
            spans.push(Span::raw("  "));
            spans.push(Span::styled(
                lang.to_string(),
                Style::default().fg(theme::MUTED),
            ));
            self.out.push(MarkdownLine { spans, bg: None });
        }
        let lines: Vec<&str> = if content.is_empty() {
            vec![""]
        } else {
            content.split('\n').collect()
        };
        if let Some(styled_lines) = highlighted {
            for (index, raw) in lines.iter().enumerate() {
                let line_spans = styled_lines
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| vec![Span::raw((*raw).to_string())]);
                if line_spans.is_empty() {
                    self.out.push(MarkdownLine {
                        spans: prefix.clone(),
                        bg: Some(CODE_BG),
                    });
                    continue;
                }
                for wrapped in wrap_spans_from(&line_spans, inner, prefix_width) {
                    let mut spans = prefix.clone();
                    spans.extend(wrapped);
                    self.out.push(MarkdownLine {
                        spans,
                        bg: Some(CODE_BG),
                    });
                }
            }
        } else {
            for raw in lines {
                for wrapped in wrap_preformatted_from(raw, inner, prefix_width) {
                    let mut spans = prefix.clone();
                    if !wrapped.is_empty() {
                        spans.push(Span::styled(wrapped, Style::default()));
                    }
                    self.out.push(MarkdownLine {
                        spans,
                        bg: Some(CODE_BG),
                    });
                }
            }
        }
    }

    fn blank_line(&mut self) {
        if self.out.is_empty() {
            return;
        }
        if self
            .out
            .last()
            .map(|line| line.spans.is_empty())
            .unwrap_or(false)
        {
            return;
        }
        self.out.push(MarkdownLine {
            spans: Vec::new(),
            bg: None,
        });
    }

    fn reset_block_prefix(&mut self) {
        let prefix = self.quote_prefix();
        self.prefix = prefix.clone();
        self.cont_prefix = prefix;
    }

    fn quote_prefix(&self) -> Vec<Span<'static>> {
        if self.quote_depth == 0 {
            Vec::new()
        } else {
            vec![Span::styled("│ ".repeat(self.quote_depth), theme::muted())]
        }
    }

    fn item_prefixes(&mut self) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
        let indent = "  ".repeat(self.lists.len().saturating_sub(1));
        let indent_width = UnicodeWidthStr::width(indent.as_str());
        let marker = {
            let Some(list) = self.lists.last_mut() else {
                return (Vec::new(), Vec::new());
            };
            if list.ordered {
                let marker = format!("{}. ", list.next);
                list.next += 1;
                marker
            } else {
                "• ".to_string()
            }
        };
        let marker_width = UnicodeWidthStr::width(marker.as_str());
        let marker_style = if self.options.prose_style.fg.is_some() {
            self.options.prose_style
        } else {
            theme::accent()
        };
        let mut first = self.quote_prefix();
        first.push(Span::raw(indent.clone()));
        first.push(Span::styled(marker, marker_style));
        let mut cont = self.quote_prefix();
        cont.push(Span::raw(" ".repeat(indent_width + marker_width)));
        (first, cont)
    }

    fn finish(mut self) -> Vec<MarkdownLine> {
        self.flush();
        while self
            .out
            .last()
            .map(|line| line.spans.is_empty())
            .unwrap_or(false)
        {
            self.out.pop();
        }
        self.out
    }
}

fn is_break_tag(html: &str) -> bool {
    let tag = html
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim_end_matches('/')
        .trim();
    tag.eq_ignore_ascii_case("br")
}

fn cells_width(cells: &[Cell]) -> usize {
    cells.iter().map(|cell| cell.width).sum()
}

fn header_style(style: Style) -> Style {
    let style = style.add_modifier(Modifier::BOLD);
    if style.fg.is_some() {
        style
    } else {
        style.fg(theme::ACCENT)
    }
}

fn fit_columns(natural: &[usize], budget: usize) -> Vec<usize> {
    let total: usize = natural.iter().sum();
    if total <= budget {
        return natural.to_vec();
    }
    let mut widths = vec![2usize; natural.len()];
    let mut remaining = budget;
    let mut open: Vec<usize> = (0..natural.len()).collect();
    while !open.is_empty() {
        let share = remaining / open.len();
        let mut next = Vec::new();
        let mut fixed_any = false;
        for &index in &open {
            if natural[index] <= share {
                widths[index] = natural[index];
                remaining = remaining.saturating_sub(natural[index]);
                fixed_any = true;
            } else {
                next.push(index);
            }
        }
        if next.is_empty() {
            break;
        }
        if !fixed_any {
            let mut leftover = remaining.saturating_sub(share * next.len());
            for &index in &next {
                let extra = usize::from(leftover > 0);
                widths[index] = share + extra;
                leftover = leftover.saturating_sub(extra);
            }
            break;
        }
        open = next;
    }
    widths
}

fn table_border(
    prefix: &[Span<'static>],
    widths: &[usize],
    left: &str,
    mid: &str,
    right: &str,
    style: Style,
) -> MarkdownLine {
    let mut spans = prefix.to_vec();
    let mut line = String::from(left);
    for (index, width) in widths.iter().enumerate() {
        line.push_str(&"─".repeat(width + 2));
        if index + 1 < widths.len() {
            line.push_str(mid);
        }
    }
    line.push_str(right);
    spans.push(Span::styled(line, style));
    MarkdownLine { spans, bg: None }
}

fn table_row_lines(
    row: &[Vec<Cell>],
    widths: &[usize],
    alignments: &[Alignment],
    header: bool,
    prefix: &[Span<'static>],
    border: Style,
) -> Vec<MarkdownLine> {
    let wrapped: Vec<Vec<MarkdownLine>> = row
        .iter()
        .enumerate()
        .map(|(index, cell)| {
            let mut cells = cell.clone();
            if header {
                for cell in &mut cells {
                    cell.style = header_style(cell.style);
                }
            }
            let mut lines = wrap_cells(cells, &[], &[], widths[index]);
            if lines.is_empty() {
                lines.push(MarkdownLine {
                    spans: Vec::new(),
                    bg: None,
                });
            }
            lines
        })
        .collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
    let mut out = Vec::with_capacity(height);
    for line_index in 0..height {
        let mut spans = prefix.to_vec();
        spans.push(Span::styled("│", border));
        for (index, width) in widths.iter().enumerate() {
            let line = wrapped[index].get(line_index);
            let content_width = line.map(MarkdownLine::width).unwrap_or(0);
            let pad = width.saturating_sub(content_width);
            let (left_pad, right_pad) = match alignments.get(index).copied() {
                Some(Alignment::Right) => (pad, 0),
                Some(Alignment::Center) => (pad / 2, pad - pad / 2),
                _ => (0, pad),
            };
            spans.push(Span::raw(" "));
            if left_pad > 0 {
                spans.push(Span::raw(" ".repeat(left_pad)));
            }
            if let Some(line) = line {
                spans.extend(line.spans.iter().cloned());
            }
            if right_pad > 0 {
                spans.push(Span::raw(" ".repeat(right_pad)));
            }
            spans.push(Span::raw(" "));
            spans.push(Span::styled("│", border));
        }
        out.push(MarkdownLine { spans, bg: None });
    }
    out
}

fn heading_color(level: HeadingLevel) -> Color {
    match level {
        HeadingLevel::H1 | HeadingLevel::H2 => theme::ACCENT,
        HeadingLevel::H3 => theme::TEXT,
        HeadingLevel::H4 | HeadingLevel::H5 | HeadingLevel::H6 => theme::SUBTLE,
    }
}

fn span_width(spans: &[Span<'static>]) -> usize {
    spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum()
}

fn wrap_cells(
    cells: Vec<Cell>,
    first_prefix: &[Span<'static>],
    cont_prefix: &[Span<'static>],
    width: usize,
) -> Vec<MarkdownLine> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut current: Vec<Cell> = Vec::new();
    let mut prefix = first_prefix.to_vec();
    let mut used = span_width(&prefix);
    let mut index = 0usize;
    while index < cells.len() {
        while index < cells.len() && cells[index].is_whitespace() {
            index += 1;
        }
        if index >= cells.len() {
            break;
        }
        let start = index;
        while index < cells.len() && !cells[index].is_whitespace() {
            index += 1;
        }
        let word = &cells[start..index];
        let word_width: usize = word.iter().map(|cell| cell.width).sum();
        if !current.is_empty() && used + 1 + word_width > width {
            out.push(line_from(std::mem::take(&mut current), prefix, None));
            prefix = cont_prefix.to_vec();
            used = span_width(&prefix);
        }
        if !current.is_empty() {
            let style = current.last().map(|cell| cell.style).unwrap_or_default();
            current.push(Cell::space(style));
            used += 1;
        }
        if used + word_width <= width {
            current.extend_from_slice(word);
            used += word_width;
        } else {
            if !current.is_empty() {
                out.push(line_from(std::mem::take(&mut current), prefix, None));
                prefix = cont_prefix.to_vec();
                used = span_width(&prefix);
            }
            for cell in word {
                let cell_width = cell.width;
                if used + cell_width > width && !current.is_empty() {
                    out.push(line_from(std::mem::take(&mut current), prefix, None));
                    prefix = cont_prefix.to_vec();
                    used = span_width(&prefix);
                }
                current.push(cell.clone());
                used += cell_width;
            }
        }
    }
    if !current.is_empty() {
        out.push(line_from(current, prefix, None));
    }
    out
}

fn wrap_cells_hard(cells: Vec<Cell>, width: usize) -> Vec<MarkdownLine> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut current: Vec<Cell> = Vec::new();
    let mut used = 0usize;
    for cell in cells {
        if used > 0 && used + cell.width > width {
            out.push(line_from(std::mem::take(&mut current), Vec::new(), None));
            used = 0;
        }
        used += cell.width;
        current.push(cell);
    }
    if !current.is_empty() {
        out.push(line_from(current, Vec::new(), None));
    }
    out
}

fn line_from(cells: Vec<Cell>, mut spans: Vec<Span<'static>>, bg: Option<Color>) -> MarkdownLine {
    let mut text = String::new();
    let mut style = None;
    for cell in cells {
        if style == Some(cell.style) {
            text.push_str(&cell.text);
        } else {
            if !text.is_empty() {
                spans.push(Span::styled(
                    std::mem::take(&mut text),
                    style.unwrap_or_default(),
                ));
            }
            text.push_str(&cell.text);
            style = Some(cell.style);
        }
    }
    if !text.is_empty() {
        spans.push(Span::styled(text, style.unwrap_or_default()));
    }
    MarkdownLine { spans, bg }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(line: &MarkdownLine) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn all_text(lines: &[MarkdownLine]) -> String {
        lines.iter().map(text_of).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn removes_inline_markers_and_styles_spans() {
        let lines = render_markdown("Hello **bold** and `code`.", 80);
        let text = all_text(&lines);
        assert!(text.contains("Hello bold and code."));
        assert!(!text.contains("**"));
        assert!(!text.contains('`'));
        let bold = lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.trim() == "bold")
            .unwrap_or_else(|| panic!("bold span missing: {lines:?}"));
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        let code = lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.trim() == "code")
            .unwrap_or_else(|| panic!("code span missing: {lines:?}"));
        assert_eq!(code.style.fg, Some(Color::Yellow));
    }

    #[test]
    fn renders_fenced_code_without_markers() {
        let lines = render_markdown("```rust\nfn main() {}\n```", 80);
        let text = all_text(&lines);
        assert!(text.contains("fn main() {}"));
        assert!(!text.contains("```"));
        assert!(lines.iter().any(|line| line.bg == Some(CODE_BG)));
        assert!(lines
            .iter()
            .flat_map(|line| &line.spans)
            .all(|span| span.style.fg != Some(Color::Green)));
    }

    #[test]
    fn unclosed_fence_still_renders_code() {
        let lines = render_markdown("```rust\nlet x = 1;", 80);
        let text = all_text(&lines);
        assert!(text.contains("let x = 1;"));
        assert!(lines.iter().any(|line| line.bg == Some(CODE_BG)));
    }

    #[test]
    fn fenced_blocks_show_a_language_label_and_highlight() {
        let lines = render_markdown("```rust\nfn main() {}\n```", 80);
        let text = all_text(&lines);
        assert!(
            text.lines().any(|line| line.trim() == "rust"),
            "text={text:?}"
        );
        let keyword = lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.as_ref() == "fn")
            .expect("keyword span");
        assert_eq!(keyword.style.fg, Some(theme::SYNTAX_KEYWORD));
    }

    #[test]
    fn prose_style_and_soft_breaks_do_not_style_code() {
        let options = MarkdownOptions {
            prose_style: Style::default()
                .fg(theme::MUTED)
                .add_modifier(Modifier::ITALIC),
            preserve_soft_breaks: true,
        };
        let lines = render_markdown_with(
            "first line\nsecond line\n\n```rust\nlet x = 1;\n```",
            60,
            options,
        );
        let text = all_text(&lines);
        let prose_lines: Vec<&MarkdownLine> = lines
            .iter()
            .filter(|line| {
                let line_text = text_of(line);
                line_text.contains("first line") || line_text.contains("second line")
            })
            .collect();
        assert_eq!(prose_lines.len(), 2, "text={text:?}");
        assert!(prose_lines.iter().all(|line| {
            line.spans.iter().all(|span| {
                span.style.fg == Some(theme::MUTED)
                    && span.style.add_modifier.contains(Modifier::ITALIC)
            })
        }));
        let code = lines
            .iter()
            .find(|line| line.bg == Some(CODE_BG) && text_of(line).contains("let"))
            .expect("code line");
        assert!(code
            .spans
            .iter()
            .all(|span| !span.style.add_modifier.contains(Modifier::ITALIC)));
    }

    #[test]
    fn wraps_long_markdown_and_keeps_styles() {
        let lines = render_markdown("**one two three four five six seven**", 12);
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|line| line.width() <= 12));
        assert!(all_text(&lines).contains("seven"));
        assert!(lines
            .iter()
            .flat_map(|line| &line.spans)
            .all(|span| span.style.add_modifier.contains(Modifier::BOLD)));
    }

    #[test]
    fn renders_headings_lists_and_quotes() {
        let lines = render_markdown("# Title\n\n- one\n- two\n\n> quoted", 40);
        let text = all_text(&lines);
        assert!(text.contains("Title"));
        assert!(!text.contains("# Title"));
        assert!(text.contains("• one"));
        assert!(text.contains("• two"));
        assert!(text.contains("│ quoted"));
        let title = lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.as_ref() == "Title")
            .expect("heading span");
        assert!(title.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn renders_ordered_and_nested_lists() {
        let lines = render_markdown("1. one\n2. two\n   - child", 40);
        let text = all_text(&lines);
        assert!(text.contains("1. one"));
        assert!(text.contains("2. two"));
        assert!(text.contains("• child"));
    }

    #[test]
    fn renders_links_with_destination() {
        let lines = render_markdown("[docs](https://example.com)", 80);
        let text = all_text(&lines);
        assert!(text.contains("docs"));
        assert!(text.contains("https://example.com"));
        assert!(!text.contains("]("));
    }

    #[test]
    fn renders_gfm_tables_with_borders_and_alignment() {
        let md = "| left | right |\n| :--- | ---: |\n| a | 1 |";
        let lines = render_markdown(md, 30);
        let text = all_text(&lines);
        assert!(text.contains("│ left │ right │"), "text={text:?}");
        assert!(text.contains("│ a    │     1 │"), "text={text:?}");
        assert!(text.contains('┌') && text.contains('└'));
        assert!(!text.contains("---"));
        assert!(!text.contains('|'));
        assert!(lines.iter().all(|line| line.width() <= 30));
        let left = lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.trim() == "left")
            .expect("header cell span");
        assert!(left.style.add_modifier.contains(Modifier::BOLD));
        assert!(left.style.fg == Some(Color::Cyan));
    }

    #[test]
    fn wraps_table_cells_to_terminal_width() {
        let md = "| col one | col two |\n| --- | --- |\n| alpha beta gamma | delta epsilon |";
        let lines = render_markdown(md, 24);
        let text = all_text(&lines);
        assert!(lines.len() > 5, "table should wrap: {text:?}");
        assert!(lines.iter().all(|line| line.width() <= 24), "{text:?}");
        for word in [
            "col", "one", "two", "alpha", "beta", "gamma", "delta", "epsilon",
        ] {
            assert!(text.contains(word), "missing {word}: {text:?}");
        }
        assert!(text.contains('┌') && text.contains('└'));
    }

    #[test]
    fn keeps_inline_styles_and_omits_link_targets_in_table_cells() {
        let md = "| name | note |\n| --- | --- |\n| **bold** | `code` [docs](https://example.com/long) |";
        let lines = render_markdown(md, 60);
        let text = all_text(&lines);
        assert!(text.contains("bold"));
        assert!(text.contains("code"));
        assert!(text.contains("docs"));
        assert!(!text.contains("https://example.com"));
        let spans: Vec<&Span> = lines.iter().flat_map(|line| &line.spans).collect();
        assert!(spans.iter().any(|span| span.content.trim() == "bold"
            && span.style.add_modifier.contains(Modifier::BOLD)));
        assert!(spans
            .iter()
            .any(|span| span.content.trim() == "code" && span.style.fg == Some(Color::Yellow)));
    }

    #[test]
    fn renders_tables_inside_quotes_and_lists() {
        let quoted = render_markdown("> | a | b |\n> | --- | --- |\n> | 1 | 2 |", 24);
        let text = all_text(&quoted);
        assert!(text.contains("│ a │ b │"), "text={text:?}");
        assert!(quoted.iter().all(|line| line.width() <= 24));
        let listed = render_markdown("- item\n\n  | a | b |\n  | --- | --- |\n  | 1 | 2 |", 30);
        let text = all_text(&listed);
        assert!(text.contains("│ a │ b │"), "text={text:?}");
        assert!(listed.iter().all(|line| line.width() <= 30));
    }

    #[test]
    fn table_without_body_or_fitting_width_still_renders() {
        let header_only = render_markdown("| a | b |\n| --- | --- |", 30);
        let text = all_text(&header_only);
        assert!(text.contains('┌') && text.contains('└'));
        assert!(text.contains("│ a │ b │"), "text={text:?}");

        let narrow = render_markdown("| a | b |\n| --- | --- |\n| 1 | 2 |", 8);
        let text = all_text(&narrow);
        assert!(narrow.iter().all(|line| line.width() <= 8), "text={text:?}");
        assert!(
            text.contains('a') && text.contains('b') && text.contains('1') && text.contains('2')
        );
    }

    #[test]
    fn table_cells_handle_breaks_and_html_markup() {
        let md = "| name | value |\n| --- | --- |\n| a<br>b | <b>bold</b> |";
        let lines = render_markdown(md, 40);
        let text = all_text(&lines);
        assert!(text.contains("a b"), "text={text:?}");
        assert!(text.contains("bold"), "text={text:?}");
        assert!(!text.contains("<br>"), "text={text:?}");
        assert!(!text.contains("<b>"), "text={text:?}");
    }

    #[test]
    fn preserves_indented_code_blocks_and_projects_tabs() {
        let lines = render_markdown("        deeper\n    indented", 40);
        let text = all_text(&lines);
        assert!(text.contains("      deeper"), "text={text:?}");
        assert!(text.contains("  indented"), "text={text:?}");

        let tabbed = render_markdown("```\n\tx\n```", 20);
        let text = all_text(&tabbed);
        assert!(
            text.lines().any(|line| line == "        x"),
            "text={text:?}"
        );
    }

    #[test]
    fn wraps_styled_spans_for_resize() {
        let spans = vec![Span::styled(
            "one two three four",
            Style::default().add_modifier(Modifier::BOLD),
        )];
        let wrapped = wrap_spans(&spans, 9);
        assert!(wrapped.len() > 1);
        assert!(wrapped.iter().all(|line| {
            line.iter()
                .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
                .sum::<usize>()
                <= 9
        }));
        assert!(wrapped
            .iter()
            .flatten()
            .all(|span| span.style.add_modifier.contains(Modifier::BOLD)));
    }
}

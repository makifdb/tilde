//! Command palette items, model/settings/mode pickers and rendering.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaletteKind {
    Commands,
    ModelScopes,
    Models,
    Variants,
    Modes,
    Files,
    Sessions,
    Diff,
    Settings,
    EditDiffStyles,
    Themes,
}

#[derive(Debug, Clone)]
pub(crate) struct PaletteItem {
    pub(crate) label: String,
    pub(crate) detail: String,
    pub(crate) value: String,
    pub(crate) header: bool,
}

impl PaletteItem {
    pub(crate) fn header(label: &str) -> Self {
        Self {
            label: label.to_string(),
            detail: String::new(),
            value: String::new(),
            header: true,
        }
    }
}

pub(crate) const PALETTE_PREVIEW_ROWS: u16 = 4;
pub(crate) const EDIT_DIFF_STYLE_PREVIEW: &str = "\
applied 1 edit(s) to src/main.rs

--- before
+++ after
@@ -11,3 +11,4 @@
 fn main() {
-    let timeout = 30;
+    let timeout = 60;
+    let retries = 3;
 }
";
pub(crate) const SESSION_FILTER_BATCH: usize = 16384;
pub(crate) const SESSION_FILTER_BUDGET_MS: u64 = 6;

#[derive(Debug, Clone)]
pub(crate) struct SessionFilter {
    pub(crate) base: Vec<PaletteItem>,
    pub(crate) query: String,
    pub(crate) needle: String,
    pub(crate) next_index: usize,
    pub(crate) done: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ModelFilter {
    pub(crate) base: Vec<PaletteItem>,
    pub(crate) query: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Palette {
    pub(crate) kind: PaletteKind,
    pub(crate) title: &'static str,
    pub(crate) subtitle: Option<String>,
    pub(crate) items: Vec<PaletteItem>,
    pub(crate) selected: usize,
    pub(crate) session_filter: Option<SessionFilter>,
    pub(crate) model_filter: Option<ModelFilter>,
    pub(crate) model_auth: BTreeMap<String, bool>,
    pub(crate) preview_texts: Vec<String>,
    pub(crate) delete_armed: Option<String>,
    /// The agent is running, so commands that need it idle are dimmed.
    pub(crate) run_active: bool,
}

impl Palette {
    pub(crate) fn new(
        kind: PaletteKind,
        title: &'static str,
        items: Vec<PaletteItem>,
        selected: usize,
    ) -> Self {
        Self {
            kind,
            title,
            subtitle: None,
            items,
            selected,
            session_filter: None,
            model_filter: None,
            model_auth: BTreeMap::new(),
            preview_texts: Vec::new(),
            delete_armed: None,
            run_active: false,
        }
    }

    /// True for a command the running agent blocks.
    pub(crate) fn blocked(&self, item: &PaletteItem) -> bool {
        self.run_active && self.kind == PaletteKind::Commands && command_needs_idle(&item.value)
    }

    pub(crate) fn with_subtitle(mut self, subtitle: String) -> Self {
        self.subtitle = Some(subtitle);
        self
    }

    pub(crate) fn with_preview_texts(mut self, previews: Vec<String>) -> Self {
        self.preview_texts = previews;
        self
    }

    pub(crate) fn load_visible_items(&mut self, start: usize, end: usize) {
        if self.kind != PaletteKind::Sessions {
            return;
        }
        let end = end.min(self.items.len());
        let start = start.min(end);
        for item in &mut self.items[start..end] {
            if item.label.is_empty() {
                load_session_palette_item(item);
            }
        }
    }

    pub(crate) fn set_session_query(&mut self, query: String) {
        if self.kind != PaletteKind::Sessions {
            return;
        }
        let base = match self.session_filter.take() {
            Some(filter) => filter.base,
            None => std::mem::take(&mut self.items),
        };
        self.selected = 0;
        self.delete_armed = None;
        if query.is_empty() {
            self.items = base;
            return;
        }
        self.items.clear();
        let needle = query.to_lowercase();
        self.session_filter = Some(SessionFilter {
            base,
            query,
            needle,
            next_index: 0,
            done: false,
        });
    }

    pub(crate) fn session_query(&self) -> String {
        self.session_filter
            .as_ref()
            .map(|filter| filter.query.clone())
            .unwrap_or_default()
    }

    pub(crate) fn set_model_query(&mut self, query: String) {
        if !matches!(self.kind, PaletteKind::Models | PaletteKind::ModelScopes) {
            return;
        }
        let base = match self.model_filter.take() {
            Some(filter) => filter.base,
            None => std::mem::take(&mut self.items),
        };
        self.selected = 0;
        self.delete_armed = None;
        let normalized = query.to_lowercase();
        let terms: Vec<&str> = normalized.split_whitespace().collect();
        if terms.is_empty() {
            self.items = base;
            return;
        }
        self.items = base
            .iter()
            .filter(|item| !item.header && item_matches_model_query(item, &terms))
            .cloned()
            .collect();
        self.model_filter = Some(ModelFilter { base, query });
    }

    pub(crate) fn model_query(&self) -> String {
        self.model_filter
            .as_ref()
            .map(|filter| filter.query.clone())
            .unwrap_or_default()
    }

    pub(crate) fn advance_filter(&mut self, max_items: usize) -> bool {
        if self.kind != PaletteKind::Sessions {
            return false;
        }
        let Palette {
            session_filter,
            items,
            ..
        } = self;
        let Some(filter) = session_filter.as_mut() else {
            return false;
        };
        if filter.done {
            return false;
        }
        let started = Instant::now();
        let mut scanned = 0;
        while filter.next_index < filter.base.len() && scanned < max_items {
            let index = filter.next_index;
            let item = &mut filter.base[index];
            if item.label.is_empty() {
                load_session_palette_item(item);
            }
            if item.label.to_lowercase().contains(filter.needle.as_str()) {
                items.push(item.clone());
            }
            filter.next_index += 1;
            scanned += 1;
            if scanned % 64 == 0
                && started.elapsed() >= Duration::from_millis(SESSION_FILTER_BUDGET_MS)
            {
                break;
            }
        }
        if filter.next_index >= filter.base.len() {
            filter.done = true;
        }
        scanned > 0
    }

    pub(crate) fn filter_pending(&self) -> bool {
        self.session_filter
            .as_ref()
            .is_some_and(|filter| !filter.done)
    }
}

pub(crate) const MODEL_CHOICE_SEPARATOR: char = '\0';

pub(crate) fn item_matches_model_query(item: &PaletteItem, terms: &[&str]) -> bool {
    let label = item.label.to_lowercase();
    let detail = item.detail.to_lowercase();
    terms
        .iter()
        .all(|term| label.contains(term) || detail.contains(term))
}

pub(crate) fn model_choice_value(provider: &str, id: &str) -> String {
    format!("{provider}{MODEL_CHOICE_SEPARATOR}{id}")
}

pub(crate) fn parse_model_choice(value: &str) -> Option<(&str, &str)> {
    let (provider, id) = value.split_once(MODEL_CHOICE_SEPARATOR)?;
    (!provider.is_empty() && !id.is_empty()).then_some((provider, id))
}

pub(crate) fn file_items(files: &[String], needle: &str) -> Vec<PaletteItem> {
    let needle = needle.to_lowercase();
    let mut matches: Vec<(u8, &String)> = files
        .iter()
        .filter_map(|path| {
            let lower = path.to_lowercase();
            let score = if needle.is_empty() {
                3
            } else if lower.starts_with(&needle) {
                0
            } else if lower.rsplit('/').next().unwrap_or("").starts_with(&needle) {
                1
            } else if lower.contains(&needle) {
                2
            } else {
                return None;
            };
            Some((score, path))
        })
        .collect();
    matches.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(right.1)));
    matches
        .into_iter()
        .take(50)
        .map(|(_, path)| PaletteItem {
            label: path.clone(),
            detail: "file".to_string(),
            value: path.clone(),
            header: false,
        })
        .collect()
}

pub(crate) fn command_completion<'a>(input: &str, palette: &'a Palette) -> Option<&'a PaletteItem> {
    if palette.kind != PaletteKind::Commands {
        return None;
    }
    let item = palette.items.get(palette.selected)?;
    if item.header {
        return None;
    }
    let value = item.value.as_str();
    let prefix = value.get(..input.len())?;
    (value.len() > input.len() && prefix.eq_ignore_ascii_case(input)).then_some(item)
}

pub(crate) fn command_completion_suffix<'a>(input: &str, palette: &'a Palette) -> Option<&'a str> {
    let item = command_completion(input, palette)?;
    item.value.get(input.len()..)
}

pub(crate) fn workspace_files() -> Vec<String> {
    use ignore::WalkBuilder;

    let mut files = Vec::new();
    let walker = WalkBuilder::new(".")
        .hidden(false)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !matches!(
                name.as_ref(),
                ".git"
                    | "target"
                    | "node_modules"
                    | ".venv"
                    | "venv"
                    | "dist"
                    | "build"
                    | ".next"
                    | ".tcode"
            )
        })
        .build();
    for entry in walker.flatten() {
        let is_file = entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false);
        if !is_file {
            continue;
        }
        let path = entry.path();
        let Ok(relative) = path.strip_prefix(".") else {
            continue;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        if relative.is_empty() {
            continue;
        }
        files.push(relative);
        if files.len() >= 2000 {
            break;
        }
    }
    files.sort();
    files
}

pub(crate) fn edit_diff_style_label(style: EditDiffStyle) -> &'static str {
    match style {
        EditDiffStyle::GutterInline => "Gutter + inline",
        EditDiffStyle::InlineEmphasis => "Inline emphasis",
        EditDiffStyle::SideBySide => "Side-by-side",
        EditDiffStyle::GutterBar => "Gutter bar",
        EditDiffStyle::DualNumbers => "Dual line numbers",
        EditDiffStyle::Classic => "Classic",
    }
}

pub(crate) fn edit_diff_style_description(style: EditDiffStyle) -> &'static str {
    match style {
        EditDiffStyle::GutterInline => "bar gutter · changed-token highlight (default)",
        EditDiffStyle::InlineEmphasis => "default layout · changed-token tint",
        EditDiffStyle::SideBySide => "old / new panes · wide terminals (100+ cols)",
        EditDiffStyle::GutterBar => "colored bar · no full-width background",
        EditDiffStyle::DualNumbers => "old / new number columns · colored bar",
        EditDiffStyle::Classic => "line number + sign · full-row tint",
    }
}

pub(crate) fn palette_preview_rows(kind: PaletteKind, width: u16, max_height: u16) -> u16 {
    if kind == PaletteKind::Diff && width >= 70 && max_height >= 7 {
        PALETTE_PREVIEW_ROWS
    } else {
        0
    }
}

pub(crate) fn palette_window_height(item_count: usize, max_height: u16, preview_rows: u16) -> u16 {
    let content_rows = item_count.max(1).saturating_add(2);
    let height = u16::try_from(content_rows)
        .unwrap_or(u16::MAX)
        .saturating_add(preview_rows);
    height.min(max_height)
}

pub(crate) fn diff_style_preview_lines(style: EditDiffStyle, width: usize) -> Vec<StoredLine> {
    let diff::ParsedDetail::Diff(parsed) = diff::parse_detail(EDIT_DIFF_STYLE_PREVIEW) else {
        return Vec::new();
    };
    let mut lines = vec![StoredLine::spans(vec![
        Span::styled("✓ ", Style::default().fg(theme::ok_color())),
        Span::styled("Edit(src/main.rs)", theme::accent()),
        Span::styled(" +2", theme::diff_add()),
        Span::styled(" -1", theme::diff_del()),
    ])];
    lines.extend(diff::render_diff(
        &parsed,
        width,
        None,
        false,
        Some("src/main.rs"),
        style,
    ));
    lines
}

pub(crate) fn render_diff_style_preview(
    frame: &mut Frame,
    transcript_area: Rect,
    palette_area: Rect,
    style: EditDiffStyle,
) {
    let above_height = palette_area.y.saturating_sub(transcript_area.y);
    if above_height < 4 || palette_area.width < 20 {
        return;
    }
    let inner_width = palette_area.width.saturating_sub(2) as usize;
    let mut lines = diff_style_preview_lines(style, inner_width);
    let max_inner_height = above_height.saturating_sub(2) as usize;
    if lines.is_empty() || max_inner_height == 0 {
        return;
    }
    if lines.len() > max_inner_height {
        lines.truncate(max_inner_height.saturating_sub(1));
        lines.push(StoredLine::plain("…", theme::muted()));
    }
    if lines.is_empty() {
        return;
    }
    let height = lines.len() as u16 + 2;
    let gap = u16::from(above_height > height + 1);
    let y = palette_area.y.saturating_sub(height + gap);
    let area = Rect::new(transcript_area.x, y, palette_area.width, height);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::accent_bright())
        .title(format!(" Preview · {} ", edit_diff_style_label(style)));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    let rendered: Vec<Line> = lines
        .iter()
        .map(|line| stored_line_view(line, inner_width))
        .collect();
    frame.render_widget(Paragraph::new(Text::from(rendered)), inner);
}

pub(crate) fn render_palette(frame: &mut Frame, area: Rect, palette: &mut Palette) {
    if area.height < 3 {
        return;
    }
    let preview_rows = palette_preview_rows(palette.kind, area.width, area.height);
    let inner_height = (area.height - 2) as usize;
    let list_rows = inner_height.saturating_sub(preview_rows as usize).max(1);
    let len = palette.items.len();
    let visible = len.min(list_rows);
    let offset = if len <= visible {
        0
    } else {
        palette
            .selected
            .saturating_sub(visible / 2)
            .min(len - visible)
    };
    let end = (offset + visible).min(len);
    palette.load_visible_items(offset, end);
    let hint = match palette.kind {
        PaletteKind::Commands
            if palette
                .items
                .get(palette.selected)
                .is_some_and(|item| palette.blocked(item)) =>
        {
            "available when the run ends"
        }
        PaletteKind::Commands => "Tab complete · Enter run",
        PaletteKind::Models | PaletteKind::ModelScopes => "Enter select · type filter",
        PaletteKind::Modes | PaletteKind::Variants => "Enter select",
        PaletteKind::Files => "Enter insert",
        PaletteKind::Sessions if palette.delete_armed.is_some() => "Delete again to remove",
        PaletteKind::Sessions => "Enter open · Del delete · type filter",
        PaletteKind::Diff => "Enter/a stage · r revert hunk",
        PaletteKind::Settings => "Enter change",
        PaletteKind::EditDiffStyles => "Enter select",
        PaletteKind::Themes => "Enter select",
    };
    let filter_status = if let Some(filter) = palette.session_filter.as_ref() {
        let status = if filter.done {
            format!("{}/{} matches", len, filter.base.len())
        } else {
            format!("scanning {}/{}", filter.next_index, filter.base.len())
        };
        format!("/{} · {status} · ", truncate_text(&filter.query, 24))
    } else if let Some(filter) = palette.model_filter.as_ref() {
        format!(
            "/{} · {len} match{} · ",
            truncate_text(&filter.query, 24),
            if len == 1 { "" } else { "es" }
        )
    } else {
        String::new()
    };
    let position = if len > visible {
        let selectable = palette.items.iter().filter(|item| !item.header).count();
        let current = palette.items[..=palette.selected]
            .iter()
            .filter(|item| !item.header)
            .count();
        format!("{current}/{selectable} · ")
    } else {
        String::new()
    };
    let subtitle = palette
        .subtitle
        .as_deref()
        .map(|subtitle| format!("{subtitle} · "))
        .unwrap_or_default();
    let close_hint = if matches!(
        palette.kind,
        PaletteKind::Models | PaletteKind::EditDiffStyles
    ) {
        "Esc back"
    } else {
        "Esc close"
    };
    let title = format!(
        " {} · {subtitle}{position}{filter_status}↑↓ · {hint} · {close_hint} ",
        palette.title
    );
    frame.render_widget(Clear, area);
    let inner_width = area.width.saturating_sub(2) as usize;
    let mut lines: Vec<Line> = Vec::new();
    if len == 0 {
        let message = if let Some(filter) = &palette.session_filter {
            if filter.query.is_empty() {
                "No sessions".to_string()
            } else {
                format!("No sessions match \"{}\"", filter.query)
            }
        } else if let Some(filter) = &palette.model_filter {
            format!("No models match \"{}\"", filter.query)
        } else if matches!(palette.kind, PaletteKind::Models | PaletteKind::ModelScopes) {
            "No models".to_string()
        } else {
            "No sessions".to_string()
        };
        lines.push(Line::from(Span::styled(
            clip_line(&message, inner_width),
            theme::muted(),
        )));
    } else {
        for (relative, item) in palette.items[offset..end].iter().enumerate() {
            let index = offset + relative;
            if item.header {
                lines.push(Line::from(Span::styled(
                    format!(" {}", item.label),
                    theme::warn(),
                )));
                continue;
            }
            let selected = index == palette.selected;
            let style = if selected {
                theme::selected()
            } else if palette.blocked(item) {
                theme::muted()
            } else {
                Style::default()
            };
            let detail_style = if selected { style } else { theme::muted() };
            let used = 3
                + UnicodeWidthStr::width(item.label.as_str())
                + 1
                + UnicodeWidthStr::width(item.detail.as_str());
            let padding = inner_width.saturating_sub(used);
            let mut spans = vec![
                Span::styled(if selected { " › " } else { "   " }, style),
                Span::styled(&item.label, style),
                Span::styled(" ", if selected { style } else { Style::default() }),
                Span::styled(&item.detail, detail_style),
            ];
            if padding > 0 {
                spans.push(Span::styled(
                    " ".repeat(padding),
                    if selected { style } else { Style::default() },
                ));
            }
            lines.push(Line::from(spans));
        }
    }
    if preview_rows > 0 && lines.len() < inner_height {
        lines.push(Line::from(Span::styled(
            clip_line("─ diff hunk ─", inner_width),
            theme::muted(),
        )));
        let mut added = 1usize;
        if let Some(preview) = palette.preview_texts.get(palette.selected) {
            // Patch previews start with file headers and a hunk header; skip
            // them so the limited preview space shows actual changed lines.
            let content = preview
                .lines()
                .filter(|line| {
                    !line.starts_with("--- ")
                        && !line.starts_with("+++")
                        && !line.starts_with("@@")
                        && !line.starts_with("diff --git ")
                })
                .take((preview_rows as usize).saturating_sub(1));
            for line in content {
                let style = if line.starts_with('+') {
                    theme::ok()
                } else if line.starts_with('-') {
                    theme::error()
                } else if line.starts_with("@@") {
                    theme::accent()
                } else {
                    Style::default()
                };
                lines.push(Line::from(Span::styled(
                    clip_line(line, inner_width),
                    style,
                )));
                added += 1;
            }
        }
        while added < preview_rows as usize && lines.len() < inner_height {
            lines.push(Line::from(""));
            added += 1;
        }
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::accent())
        .title(title);
    let paragraph = Paragraph::new(Text::from(lines)).block(block);
    frame.render_widget(paragraph, area);
}

impl App {
    pub(crate) fn command_items(filter: &str) -> Vec<PaletteItem> {
        let trimmed = filter.trim_start_matches('/');
        if let Some((command, args)) = trimmed.split_once(' ') {
            return Self::command_argument_items(command, args.trim_start());
        }
        let needle = trimmed.to_lowercase();
        if needle.is_empty() {
            let mut items = Vec::new();
            let mut category: Option<CommandCategory> = None;
            for spec in COMMANDS.iter().filter(|spec| !spec.hidden) {
                if category != Some(spec.category) {
                    category = Some(spec.category);
                    items.push(PaletteItem::header(spec.category.title()));
                }
                items.push(command_palette_item(spec));
            }
            return items;
        }
        let mut matches: Vec<(u8, &CommandSpec)> = COMMANDS
            .iter()
            .filter_map(|spec| {
                let name = spec.name.trim_start_matches('/').to_lowercase();
                let score = if name == needle {
                    0
                } else if name.starts_with(&needle) {
                    1
                } else if name.contains(&needle) {
                    2
                } else if needle.len() > 1 && summary_matches(spec.summary, &needle) {
                    3
                } else {
                    return None;
                };
                Some((score, spec))
            })
            .collect();
        matches.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.name.cmp(right.1.name))
        });
        matches
            .into_iter()
            .map(|(_, spec)| command_palette_item(spec))
            .collect()
    }

    pub(crate) fn command_argument_items(command: &str, arg_filter: &str) -> Vec<PaletteItem> {
        if arg_filter.contains(char::is_whitespace) {
            return Vec::new();
        }
        let Some(spec) = COMMANDS
            .iter()
            .find(|spec| spec.name.trim_start_matches('/') == command)
        else {
            return Vec::new();
        };
        let needle = arg_filter.to_lowercase();
        let mut matches: Vec<(u8, &SubcommandSpec)> = spec
            .subcommands
            .iter()
            .filter_map(|sub| {
                let name = sub.name.to_lowercase();
                let score = if name == needle {
                    0
                } else if name.starts_with(&needle) {
                    1
                } else if needle.len() > 1 && summary_matches(sub.summary, &needle) {
                    2
                } else {
                    return None;
                };
                Some((score, sub))
            })
            .collect();
        matches.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.name.cmp(right.1.name))
        });
        matches
            .into_iter()
            .map(|(_, sub)| PaletteItem {
                label: sub.name.to_string(),
                detail: sub.summary.to_string(),
                value: if sub.needs_arg {
                    format!("{} {} ", spec.name, sub.name)
                } else {
                    format!("{} {}", spec.name, sub.name)
                },
                header: false,
            })
            .collect()
    }

    pub(crate) fn command_ghost(&self) -> Option<&str> {
        if self.cursor != self.input.len() {
            return None;
        }
        let palette = self.palette.as_ref()?;
        command_completion_suffix(&self.input, palette)
    }

    pub(crate) fn complete_command(&mut self) -> bool {
        let Some(replacement) = self
            .palette
            .as_ref()
            .and_then(|palette| command_completion(&self.input, palette))
            .map(|item| item.value.clone())
        else {
            return false;
        };
        self.snapshot_input();
        self.input = replacement;
        self.cursor = self.input.len();
        self.composer_scroll = 0;
        self.update_palette();
        self.dirty = true;
        true
    }

    pub(crate) fn open_file_palette(&mut self, needle: &str) {
        if self.files_stale && !self.files_scanning {
            self.files_stale = false;
            self.files_scanning = true;
            self.files_request = true;
        }
        let items = file_items(self.files.as_deref().unwrap_or(&[]), needle);
        if items.is_empty() {
            self.palette = None;
            return;
        }
        let previous = self
            .palette
            .as_ref()
            .filter(|palette| palette.kind == PaletteKind::Files)
            .map(|palette| palette.selected)
            .unwrap_or(0);
        let selected = previous.min(items.len().saturating_sub(1));
        self.palette = Some(Palette::new(PaletteKind::Files, "Files", items, selected));
    }

    /// Stores a finished scan. An open list keeps its rows until the next key,
    /// so the selection never shifts; the first scan opens the list it was for.
    pub(crate) fn on_workspace_files(&mut self, files: Vec<String>) {
        let first = self.files.replace(files).is_none();
        self.files_scanning = false;
        if first && self.palette.is_none() {
            self.update_palette();
            self.dirty = true;
        }
    }

    pub(crate) fn update_palette(&mut self) {
        if self.history_search.is_some() || !self.pending_approvals.is_empty() {
            self.palette = None;
            return;
        }
        if matches!(
            self.palette.as_ref().map(|palette| palette.kind),
            Some(
                PaletteKind::ModelScopes
                    | PaletteKind::Models
                    | PaletteKind::Modes
                    | PaletteKind::Sessions
                    | PaletteKind::Settings
                    | PaletteKind::EditDiffStyles
                    | PaletteKind::Themes
            )
        ) {
            return;
        }
        if self.input.starts_with('/') && !self.input.contains('\n') {
            let items = Self::command_items(&self.input);
            if items.is_empty() {
                self.palette = None;
                return;
            }
            let previous = self
                .palette
                .as_ref()
                .filter(|palette| palette.kind == PaletteKind::Commands)
                .and_then(|palette| palette.items.get(palette.selected))
                .filter(|item| !item.header)
                .map(|item| item.value.clone());
            let selected = previous
                .and_then(|value| {
                    items
                        .iter()
                        .position(|item| !item.header && item.value == value)
                })
                .or_else(|| items.iter().position(|item| !item.header))
                .unwrap_or(0);
            self.palette = Some(Palette::new(
                PaletteKind::Commands,
                "Commands",
                items,
                selected,
            ));
            return;
        }
        if let Some((_, _, needle)) = mention_span(&self.input, self.cursor) {
            self.open_file_palette(&needle);
            return;
        }
        self.palette = None;
    }

    pub(crate) fn provider_auth_map(&self) -> BTreeMap<String, bool> {
        let Some(auth) = self.auth.as_ref() else {
            return BTreeMap::new();
        };
        let Ok(statuses) = provider_statuses_configured(
            Some(&auth.provider),
            Some(&auth.env_var),
            auth.store_mode,
            auth.helper.as_deref(),
        ) else {
            return BTreeMap::new();
        };
        let mut map: BTreeMap<String, bool> = BTreeMap::new();
        for status in statuses {
            let provider = tcode_core::catalog_provider(status.spec.id);
            let authenticated = status.is_authenticated();
            map.entry(provider.to_string())
                .and_modify(|known| *known |= authenticated)
                .or_insert(authenticated);
        }
        map
    }

    pub(crate) fn open_variant_palette(&mut self) {
        let Some(model) = self.catalog_model(&self.provider, &self.model) else {
            self.push_local(&format!(
                "no variant catalog for {} / {}",
                self.provider, self.model
            ));
            return;
        };
        let levels = tcode_core::variant_levels(&model);
        if levels.is_empty() {
            self.push_local(&format!("{} has no thinking variants", self.model));
            return;
        }
        let current = tcode_core::effective_variant(&model, self.variant.as_deref());
        let items: Vec<PaletteItem> = levels
            .iter()
            .map(|level| PaletteItem {
                label: format!(
                    "{}{}",
                    if Some(*level) == current {
                        "● "
                    } else {
                        "  "
                    },
                    level
                ),
                detail: if *level == tcode_core::VARIANT_OFF {
                    "thinking disabled · fastest".to_string()
                } else {
                    format!("reasoning effort {level}")
                },
                value: (*level).to_string(),
                header: false,
            })
            .collect();
        let selected = levels
            .iter()
            .position(|level| Some(*level) == current)
            .unwrap_or(0);
        self.palette = Some(Palette::new(
            PaletteKind::Variants,
            "Thinking variant",
            items,
            selected,
        ));
        self.clear_input();
        self.dirty = true;
    }

    pub(crate) fn apply_variant(&mut self, variant: Option<String>) {
        if let Some(variant) = &variant {
            if variant != tcode_core::VARIANT_OFF {
                self.last_thinking_variant = Some(variant.clone());
            }
        }
        self.variant = variant.clone();
        self.handle.set_reasoning_effort(variant);
        self.dirty = true;
    }

    pub(crate) fn persist_variant(&mut self) {
        self.persist_selection(false);
    }

    pub(crate) fn save_selection(&mut self, selection: &tcode_core::SelectionUpdate<'_>) {
        let Some(path) = self.config_path.clone() else {
            return;
        };
        if let Err(error) = tcode_core::save_user_selection(&path, selection) {
            self.push_local(&format!("cannot save selection: {error}"));
        }
    }

    pub(crate) fn persist_selection(&mut self, include_model: bool) {
        let provider = self.provider.clone();
        let model = self.model.clone();
        let variant = self.variant.clone();
        let recent_models = include_model.then(|| self.recent_models.clone());
        let thinking_off = variant.as_deref() == Some(tcode_core::VARIANT_OFF);
        let variant_update = if thinking_off {
            // Keep the last level so `/thinking on` can restore it.
            tcode_core::VariantUpdate::Keep
        } else if let Some(variant) = variant.as_deref() {
            tcode_core::VariantUpdate::Set(variant)
        } else {
            tcode_core::VariantUpdate::Clear
        };
        let thinking_update = if thinking_off {
            tcode_core::ToggleUpdate::Set(false)
        } else {
            tcode_core::ToggleUpdate::Clear
        };
        let selection = tcode_core::SelectionUpdate {
            provider: include_model.then_some(provider.as_str()),
            model: include_model.then_some(model.as_str()),
            variant: variant_update,
            thinking: thinking_update,
            mode: None,
            show_reasoning: tcode_core::ToggleUpdate::Keep,
            notify: tcode_core::ToggleUpdate::Keep,
            interrupt_on_steer: tcode_core::ToggleUpdate::Keep,
            edit_diff_style: None,
            recent_models: recent_models.as_deref(),
        };
        self.save_selection(&selection);
    }

    pub(crate) fn persist_mode(&mut self) {
        let selection = tcode_core::SelectionUpdate {
            provider: None,
            model: None,
            variant: tcode_core::VariantUpdate::Keep,
            thinking: tcode_core::ToggleUpdate::Keep,
            mode: Some(self.mode_state.get().label()),
            show_reasoning: tcode_core::ToggleUpdate::Keep,
            notify: tcode_core::ToggleUpdate::Keep,
            interrupt_on_steer: tcode_core::ToggleUpdate::Keep,
            edit_diff_style: None,
            recent_models: None,
        };
        self.save_selection(&selection);
    }

    pub(crate) fn persist_reasoning_visibility(&mut self) {
        let selection = tcode_core::SelectionUpdate {
            provider: None,
            model: None,
            variant: tcode_core::VariantUpdate::Keep,
            thinking: tcode_core::ToggleUpdate::Keep,
            mode: None,
            show_reasoning: tcode_core::ToggleUpdate::Set(self.show_reasoning),
            notify: tcode_core::ToggleUpdate::Keep,
            interrupt_on_steer: tcode_core::ToggleUpdate::Keep,
            edit_diff_style: None,
            recent_models: None,
        };
        self.save_selection(&selection);
    }

    pub(crate) fn persist_notify(&mut self) {
        let selection = tcode_core::SelectionUpdate {
            provider: None,
            model: None,
            variant: tcode_core::VariantUpdate::Keep,
            thinking: tcode_core::ToggleUpdate::Keep,
            mode: None,
            show_reasoning: tcode_core::ToggleUpdate::Keep,
            notify: tcode_core::ToggleUpdate::Set(self.notify),
            interrupt_on_steer: tcode_core::ToggleUpdate::Keep,
            edit_diff_style: None,
            recent_models: None,
        };
        self.save_selection(&selection);
    }

    pub(crate) fn persist_interrupt_on_steer(&mut self) {
        let selection = tcode_core::SelectionUpdate {
            provider: None,
            model: None,
            variant: tcode_core::VariantUpdate::Keep,
            thinking: tcode_core::ToggleUpdate::Keep,
            mode: None,
            show_reasoning: tcode_core::ToggleUpdate::Keep,
            notify: tcode_core::ToggleUpdate::Keep,
            interrupt_on_steer: tcode_core::ToggleUpdate::Set(self.interrupt_on_steer),
            edit_diff_style: None,
            recent_models: None,
        };
        self.save_selection(&selection);
    }

    pub(crate) fn persist_edit_diff_style(&mut self) {
        let selection = tcode_core::SelectionUpdate {
            provider: None,
            model: None,
            variant: tcode_core::VariantUpdate::Keep,
            thinking: tcode_core::ToggleUpdate::Keep,
            mode: None,
            show_reasoning: tcode_core::ToggleUpdate::Keep,
            notify: tcode_core::ToggleUpdate::Keep,
            interrupt_on_steer: tcode_core::ToggleUpdate::Keep,
            edit_diff_style: Some(self.edit_diff_style.as_str()),
            recent_models: None,
        };
        self.save_selection(&selection);
    }

    pub(crate) fn select_model(&mut self, provider: &str, id: String) {
        let runtime_provider = if tcode_core::catalog_provider(&self.provider) == provider {
            self.provider.clone()
        } else {
            provider.to_string()
        };
        let switched = runtime_provider != self.provider;
        if switched {
            if self.active {
                self.push_local(
                    "provider switch is unavailable during an active run; pick a model from the current provider or abort with Esc",
                );
                return;
            }
            if let Err(error) = self.switch_provider(&runtime_provider) {
                self.push_local(&format!("cannot switch provider: {error}"));
                return;
            }
        }
        self.handle.set_model(id.clone());
        self.model = id;
        let retained = if self.variant.as_deref() == Some(tcode_core::VARIANT_OFF) {
            Some(tcode_core::VARIANT_OFF.to_string())
        } else {
            self.catalog_model(&self.provider, &self.model)
                .and_then(|model| {
                    self.variant.clone().filter(|variant| {
                        tcode_core::variant_levels(&model).contains(&variant.as_str())
                    })
                })
        };
        let variant_changed = retained != self.variant;
        if variant_changed {
            self.apply_variant(retained);
        }
        let opens_variants = self
            .catalog_model(&self.provider, &self.model)
            .is_some_and(|model| !model.effort_levels.is_empty());
        let when = if self.active {
            "next request"
        } else {
            "next turn"
        };
        let notice = if switched {
            format!(
                "provider set to {provider} · model set to {} ({when})",
                self.model
            )
        } else {
            format!("model set to {} ({when})", self.model)
        };
        self.push_local(&notice);
        remember_recent_model(&mut self.recent_models, provider, &self.model);
        self.persist_selection(true);
        if opens_variants {
            self.open_variant_palette();
        }
    }

    pub(crate) fn provider_endpoint(&self, provider: &str) -> Option<(String, String)> {
        if let Some(endpoint) = self.provider_endpoints.get(provider) {
            return Some(endpoint.clone());
        }
        auth_spec(provider)
            .map(|spec| (spec.default_base_url.to_string(), spec.env_var.to_string()))
    }

    pub(crate) fn switch_provider(&mut self, provider: &str) -> Result<(), String> {
        if provider == self.provider {
            return Ok(());
        }
        if self.active {
            return Err(
                "provider switching is unavailable during an active run; wait for it to finish or abort with Esc"
                    .to_string(),
            );
        }
        let spec = auth_spec(provider)
            .ok_or_else(|| format!("provider {provider} has no session preset"))?;
        let Some(auth) = self.auth.as_ref() else {
            return Err("provider switching is unavailable in this session".to_string());
        };
        if !auth.hot_swap {
            return Err("provider switching is unavailable in this session".to_string());
        }
        let store_mode = auth.store_mode;
        let helper = auth.helper.clone();
        let slot = auth.slot.clone();
        let (base_url, env_var) = self
            .provider_endpoint(provider)
            .unwrap_or_else(|| (spec.default_base_url.to_string(), spec.env_var.to_string()));
        let implementation = match tcode_core::resolve_api_key_configured(
            provider,
            &env_var,
            store_mode,
            helper.as_deref(),
        ) {
            Ok(Some(resolved)) => build_api_key_provider(provider, &base_url, &resolved.key)
                .map_err(|error| format!("cannot build provider {provider}: {error}"))?,
            Ok(None) => {
                return Err(format!(
                    "{provider} is not authenticated: run `/auth login {provider}`"
                ));
            }
            Err(error) => {
                return Err(format!("cannot resolve {provider} credential: {error}"));
            }
        };
        slot.replace(implementation);
        if let Some(auth) = self.auth.as_mut() {
            auth.provider = provider.to_string();
            auth.base_url = base_url.clone();
            auth.env_var = env_var.clone();
        }
        self.provider_endpoints
            .insert(provider.to_string(), (base_url, env_var));
        self.provider = provider.to_string();
        Ok(())
    }

    pub(crate) fn cycle_variant(&mut self) {
        let Some(model) = self.catalog_model(&self.provider, &self.model) else {
            self.push_local(&format!(
                "no variant catalog for {} / {}",
                self.provider, self.model
            ));
            return;
        };
        let Some(next) = tcode_core::next_variant(&model, self.variant.as_deref()) else {
            self.push_local(&format!("{} has no thinking variants", self.model));
            return;
        };
        self.apply_variant(Some(next.to_string()));
        self.show_toast(format!("thinking variant: {next}"));
        self.persist_variant();
    }

    pub(crate) fn toggle_reasoning_visibility(&mut self) {
        self.set_reasoning_visibility(!self.show_reasoning);
    }

    pub(crate) fn set_reasoning_visibility(&mut self, visible: bool) {
        self.show_reasoning = visible;
        self.show_toast(format!(
            "thinking {}",
            if visible { "shown" } else { "hidden" }
        ));
        self.dirty = true;
        self.persist_reasoning_visibility();
    }

    pub(crate) fn set_notify(&mut self, enabled: bool) {
        self.notify = enabled;
        self.show_toast(format!(
            "notifications {}",
            if enabled { "on" } else { "off" }
        ));
        self.dirty = true;
        self.persist_notify();
    }

    pub(crate) fn set_interrupt_on_steer(&mut self, enabled: bool) {
        self.interrupt_on_steer = enabled;
        self.handle.set_interrupt_on_steer(enabled);
        self.show_toast(format!(
            "interrupt on steer {}",
            if enabled { "on" } else { "off" }
        ));
        self.dirty = true;
        self.persist_interrupt_on_steer();
    }

    pub(crate) fn set_edit_diff_style(&mut self, style: EditDiffStyle) {
        if self.edit_diff_style == style {
            return;
        }
        self.edit_diff_style = style;
        self.show_toast(format!("edit diff style: {}", edit_diff_style_label(style)));
        self.dirty = true;
        self.persist_edit_diff_style();
    }

    pub(crate) fn enable_thinking(&mut self) {
        let level = match self.catalog_model(&self.provider, &self.model) {
            Some(model) => self
                .last_thinking_variant
                .as_deref()
                .and_then(|variant| tcode_core::effective_variant(&model, Some(variant)))
                .filter(|variant| *variant != tcode_core::VARIANT_OFF)
                .map(str::to_string)
                .or_else(|| model.default_effort.clone())
                .or_else(|| model.effort_levels.first().cloned()),
            // Custom/unknown providers have no catalog levels; restore a
            // remembered level when there is one, otherwise use the default.
            None => self.last_thinking_variant.clone(),
        };
        match level {
            Some(level) => {
                self.apply_variant(Some(level.clone()));
                self.push_local(&format!("thinking enabled: {level} (next turn)"));
            }
            None => {
                self.apply_variant(None);
                self.push_local("thinking enabled: model default (next turn)");
            }
        }
        self.persist_variant();
    }

    pub(crate) fn disable_thinking(&mut self) {
        self.apply_variant(Some(tcode_core::VARIANT_OFF.to_string()));
        self.push_local("thinking disabled (next turn)");
        self.persist_variant();
    }

    pub(crate) fn open_theme_palette(&mut self, selected_value: Option<&str>) {
        let current = selected_value.unwrap_or(self.theme_choice);
        let items: Vec<PaletteItem> = theme::THEME_NAMES
            .iter()
            .map(|(name, description)| PaletteItem {
                label: format!("{}{}", if *name == current { "● " } else { "  " }, name),
                detail: (*description).to_string(),
                value: (*name).to_string(),
                header: false,
            })
            .collect();
        let selected = items
            .iter()
            .position(|item| item.value == current)
            .unwrap_or(0);
        self.palette = Some(Palette::new(PaletteKind::Themes, "Theme", items, selected));
        self.clear_input();
        self.dirty = true;
    }

    pub(crate) fn apply_theme_choice(&mut self, choice: &'static str) {
        self.theme_choice = choice;
        theme::set_theme(choice);
        self.invalidate_theme_caches();
        self.dirty = true;
    }

    fn invalidate_theme_caches(&mut self) {
        self.live_markdown_cache.reset();
        self.live_reasoning_cache.reset();
        self.live_tail_cache = None;
        self.history.cache.reset();
        self.history.placeholder_cache.reset();
    }

    pub(crate) fn persist_theme(&mut self) {
        let Some(path) = self.config_path.clone() else {
            return;
        };
        if let Err(error) = tcode_core::save_user_theme(&path, self.theme_choice) {
            self.push_local(&format!("cannot save theme: {error}"));
        }
    }

    pub(crate) fn open_settings_palette(&mut self, selected_value: Option<&str>) {
        let items = self.settings_items();
        let selected = selected_value
            .and_then(|value| {
                items
                    .iter()
                    .position(|item| !item.header && item.value == value)
            })
            .or_else(|| items.iter().position(|item| !item.header))
            .unwrap_or(0);
        self.palette = Some(Palette::new(
            PaletteKind::Settings,
            "Settings",
            items,
            selected,
        ));
        self.clear_input();
        self.dirty = true;
    }

    pub(crate) fn settings_items(&self) -> Vec<PaletteItem> {
        vec![
            PaletteItem::header("Display"),
            PaletteItem {
                label: "Edit diff style".to_string(),
                detail: edit_diff_style_label(self.edit_diff_style).to_string(),
                value: "edit_diff_style".to_string(),
                header: false,
            },
            PaletteItem::header("Conversation"),
            PaletteItem {
                label: "Show thinking".to_string(),
                detail: if self.show_reasoning {
                    "shown"
                } else {
                    "hidden"
                }
                .to_string(),
                value: "toggle_reasoning".to_string(),
                header: false,
            },
            PaletteItem {
                label: "Turn notifications".to_string(),
                detail: if self.notify { "on" } else { "off" }.to_string(),
                value: "toggle_notify".to_string(),
                header: false,
            },
            PaletteItem {
                label: "Interrupt stream on steer".to_string(),
                detail: if self.interrupt_on_steer { "on" } else { "off" }.to_string(),
                value: "toggle_interrupt_on_steer".to_string(),
                header: false,
            },
        ]
    }

    pub(crate) fn open_edit_diff_style_palette(&mut self) {
        let items: Vec<PaletteItem> = EditDiffStyle::ALL
            .iter()
            .map(|&style| PaletteItem {
                label: format!(
                    "{}{}",
                    if style == self.edit_diff_style {
                        "● "
                    } else {
                        "  "
                    },
                    edit_diff_style_label(style)
                ),
                detail: edit_diff_style_description(style).to_string(),
                value: style.as_str().to_string(),
                header: false,
            })
            .collect();
        let selected = EditDiffStyle::ALL
            .iter()
            .position(|style| *style == self.edit_diff_style)
            .unwrap_or(0);
        self.palette = Some(Palette::new(
            PaletteKind::EditDiffStyles,
            "Edit diff style",
            items,
            selected,
        ));
        self.clear_input();
        self.dirty = true;
    }

    pub(crate) fn open_mode_palette(&mut self) {
        if !self.mode_editable {
            self.push_local("mode is fixed by the startup flag");
            return;
        }
        let current = self.mode_state.get();
        let modes: Vec<ApprovalMode> = vec![
            ApprovalMode::Manual,
            ApprovalMode::Auto,
            ApprovalMode::Yolo,
            ApprovalMode::Plan,
        ];
        let items: Vec<PaletteItem> = modes
            .iter()
            .map(|mode| PaletteItem {
                label: format!(
                    "{}{}",
                    if *mode == current { "● " } else { "  " },
                    mode.label()
                ),
                detail: mode.description().to_string(),
                value: mode.label().to_string(),
                header: false,
            })
            .collect();
        let selected = modes.iter().position(|mode| *mode == current).unwrap_or(0);
        self.palette = Some(Palette::new(PaletteKind::Modes, "Mode", items, selected));
        self.clear_input();
        self.dirty = true;
    }

    pub(crate) fn set_mode(&mut self, mode: ApprovalMode) {
        let current = self.mode_state.get();
        if mode == ApprovalMode::Plan
            && current != ApprovalMode::Plan
            && self
                .goal
                .as_ref()
                .is_some_and(|goal| goal.status == GoalStatus::Active)
        {
            self.handle.goal(GoalCommand::Pause);
        }
        if mode == ApprovalMode::Plan && current != ApprovalMode::Plan {
            self.previous_mode = Some(current);
        }
        self.mode_state.set(mode);
        if mode != current {
            self.revoke_approvals();
        }
        self.mode = mode.label().to_string();
        self.dirty = true;
        self.persist_mode();
    }

    pub(crate) fn cycle_mode(&mut self) {
        if !self.mode_editable {
            return;
        }
        let next = self.mode_state.get().next();
        self.set_mode(next);
        self.show_toast(format!("mode: {}", next.label()));
    }

    /// Drops pending cards so the approver re-evaluates them under the new
    /// mode instead of waiting on a stale manual decision.
    pub(crate) fn revoke_approvals(&mut self) {
        if self.pending_approvals.is_empty() {
            return;
        }
        self.pending_approvals.clear();
        if self.state == "approval" {
            self.state = if self.active { "running" } else { "ready" };
        }
        self.dirty = true;
    }

    pub(crate) fn select_palette(&mut self) {
        let Some(item) = self
            .palette
            .as_ref()
            .and_then(|palette| palette.items.get(palette.selected))
            .cloned()
        else {
            return;
        };
        if item.header {
            return;
        }
        if self.active
            && self
                .palette
                .as_ref()
                .is_some_and(|palette| palette.kind == PaletteKind::Commands)
            && command_needs_idle(&item.value)
        {
            self.show_toast(format!("{} needs the run to end first", item.label));
            return;
        }
        let Some(palette) = self.palette.take() else {
            return;
        };
        match palette.kind {
            PaletteKind::Commands => {
                if item.value.ends_with(' ') {
                    self.input = item.value.clone();
                    self.cursor = self.input.len();
                    self.composer_scroll = 0;
                    self.palette = None;
                } else {
                    self.clear_input();
                    self.run_command(&item.value);
                }
            }
            PaletteKind::ModelScopes => {
                if let Some((provider, id)) = parse_model_choice(&item.value) {
                    self.clear_input();
                    self.select_model(provider, id.to_string());
                    return;
                }
                let provider = (!item.value.is_empty()).then_some(item.value.as_str());
                let needs_auth = provider.is_some_and(|provider| {
                    self.auth.is_some()
                        && auth_spec(provider).is_some()
                        && !palette.model_auth.get(provider).copied().unwrap_or(false)
                });
                if needs_auth {
                    let provider = provider.expect("provider checked");
                    let spec = auth_spec(provider).expect("spec checked");
                    self.clear_input();
                    self.open_auth_key(spec, true, false, AuthReturn::Models);
                } else {
                    self.open_model_list(provider);
                }
            }
            PaletteKind::Models => {
                self.clear_input();
                if let Some((provider, id)) = parse_model_choice(&item.value) {
                    self.select_model(provider, id.to_string());
                }
            }
            PaletteKind::Variants => {
                let variant = item.value;
                self.apply_variant(Some(variant.clone()));
                self.show_toast(format!("thinking variant: {variant}"));
                self.persist_variant();
            }
            PaletteKind::Modes => {
                let mode = match item.value.as_str() {
                    "auto" => ApprovalMode::Auto,
                    "yolo" => ApprovalMode::Yolo,
                    "plan" => ApprovalMode::Plan,
                    _ => ApprovalMode::Manual,
                };
                self.set_mode(mode);
                self.push_local(&format!("mode set to {}", mode.label()));
            }
            PaletteKind::Settings => match item.value.as_str() {
                "edit_diff_style" => self.open_edit_diff_style_palette(),
                "toggle_reasoning" => {
                    let visible = !self.show_reasoning;
                    self.set_reasoning_visibility(visible);
                    self.open_settings_palette(Some("toggle_reasoning"));
                }
                "toggle_notify" => {
                    let enabled = !self.notify;
                    self.set_notify(enabled);
                    self.open_settings_palette(Some("toggle_notify"));
                }
                "toggle_interrupt_on_steer" => {
                    let enabled = !self.interrupt_on_steer;
                    self.set_interrupt_on_steer(enabled);
                    self.open_settings_palette(Some("toggle_interrupt_on_steer"));
                }
                _ => {}
            },
            PaletteKind::EditDiffStyles => {
                if let Some(style) = EditDiffStyle::parse(&item.value) {
                    self.set_edit_diff_style(style);
                    self.open_settings_palette(Some("edit_diff_style"));
                }
            }
            PaletteKind::Themes => {
                if let Some(choice) = theme::parse_theme_name(&item.value) {
                    self.apply_theme_choice(choice);
                    self.persist_theme();
                    let resolved = theme::current_theme_name();
                    if choice == "auto" {
                        self.push_local(&format!("theme: auto (resolved: {resolved})"));
                    } else {
                        self.push_local(&format!("theme: {resolved}"));
                    }
                }
            }
            PaletteKind::Sessions => {
                self.clear_input();
                self.handle.resume(PathBuf::from(item.value));
            }
            PaletteKind::Diff => {
                self.palette = Some(palette);
                self.accept_selected_hunk();
            }
            PaletteKind::Files => {
                if let Some((start, end, _)) = mention_span(&self.input, self.cursor) {
                    let path = PathBuf::from(&item.value);
                    if tcode_media::is_attachment_path(&path) {
                        self.input.replace_range(start..end, "");
                        self.cursor = start;
                        self.composer_scroll = 0;
                        if let Err(error) = self.load_attachment_into_draft(&path) {
                            self.push_attachment_error(format!(
                                "cannot attach {}: {error}",
                                item.value
                            ));
                        }
                    } else {
                        let replacement = format!("@{}", item.value);
                        self.input.replace_range(start..end, &replacement);
                        let mut cursor = start + replacement.len();
                        let needs_space = self.input[cursor..]
                            .chars()
                            .next()
                            .map(|ch| !ch.is_whitespace())
                            .unwrap_or(true);
                        if needs_space {
                            self.input.insert(cursor, ' ');
                            cursor += 1;
                        }
                        self.cursor = cursor;
                        self.composer_scroll = 0;
                        self.palette = None;
                    }
                }
            }
        }
        self.dirty = true;
    }

    pub(crate) fn move_palette(&mut self, delta: isize) {
        if let Some(palette) = self.palette.as_mut() {
            let len = palette.items.len();
            if len == 0 {
                return;
            }
            let step = if delta >= 0 { 1 } else { -1 };
            let mut current = palette.selected;
            for _ in 0..delta.unsigned_abs() {
                let mut next = current;
                for _ in 0..len {
                    next = (next as isize + step).rem_euclid(len as isize) as usize;
                    if !palette.items[next].header {
                        break;
                    }
                }
                current = next;
            }
            if current != palette.selected {
                palette.selected = current;
                palette.delete_armed = None;
            }
            self.dirty = true;
        }
    }

    pub(crate) fn move_palette_clamped(&mut self, delta: isize) {
        if let Some(palette) = self.palette.as_mut() {
            let len = palette.items.len();
            if len == 0 {
                return;
            }
            let last = len as isize - 1;
            let mut next = (palette.selected as isize + delta).clamp(0, last) as usize;
            if palette.items[next].header {
                let found = if delta >= 0 {
                    (next..len).find(|&index| !palette.items[index].header)
                } else {
                    (0..=next).rev().find(|&index| !palette.items[index].header)
                };
                let Some(index) = found else {
                    return;
                };
                next = index;
            }
            if next != palette.selected {
                palette.selected = next;
                palette.delete_armed = None;
                self.dirty = true;
            }
        }
    }

    pub(crate) fn set_palette_selected(&mut self, index: usize) {
        if let Some(palette) = self.palette.as_mut() {
            if index < palette.items.len()
                && !palette.items[index].header
                && palette.selected != index
            {
                palette.selected = index;
                palette.delete_armed = None;
                self.dirty = true;
            }
        }
    }

    pub(crate) fn palette_page_rows(&self) -> usize {
        let Some(palette) = self.palette.as_ref() else {
            return 1;
        };
        let preview_rows = palette_preview_rows(
            palette.kind,
            self.transcript_area.width,
            self.transcript_area.height,
        );
        let height = palette_window_height(
            palette.items.len(),
            self.transcript_area.height,
            preview_rows,
        );
        (height.saturating_sub(2).saturating_sub(preview_rows) as usize).max(1)
    }

    pub(crate) fn update_session_filter(&mut self, query: String) {
        if let Some(palette) = self.palette.as_mut() {
            if palette.kind == PaletteKind::Sessions {
                palette.set_session_query(query);
                palette.advance_filter(SESSION_FILTER_BATCH);
                self.dirty = true;
            }
        }
    }

    pub(crate) fn update_model_filter(&mut self, query: String) {
        if let Some(palette) = self.palette.as_mut() {
            if matches!(palette.kind, PaletteKind::Models | PaletteKind::ModelScopes) {
                palette.set_model_query(query);
                self.dirty = true;
            }
        }
    }

    pub(crate) fn advance_session_filter(&mut self) -> bool {
        let Some(palette) = self.palette.as_mut() else {
            return false;
        };
        if palette.kind != PaletteKind::Sessions || !palette.filter_pending() {
            return false;
        }
        palette.advance_filter(SESSION_FILTER_BATCH)
    }

    pub(crate) fn delete_selected_session(&mut self) {
        let Some(palette) = self.palette.as_mut() else {
            return;
        };
        if palette.kind != PaletteKind::Sessions {
            return;
        }
        let Some(value) = palette
            .items
            .get(palette.selected)
            .map(|item| item.value.clone())
        else {
            return;
        };
        if palette.delete_armed.as_deref() != Some(value.as_str()) {
            palette.delete_armed = Some(value);
            self.dirty = true;
            return;
        }
        let path = PathBuf::from(&value);
        let result = tcode_core::session::remove_session(&path).map_err(|error| error.to_string());
        if result.is_err() {
            palette.delete_armed = None;
        } else {
            palette.delete_armed = None;
            if let Some(position) = palette.items.iter().position(|item| item.value == value) {
                palette.items.remove(position);
            }
            if let Some(filter) = palette.session_filter.as_mut() {
                if let Some(position) = filter.base.iter().position(|item| item.value == value) {
                    filter.base.remove(position);
                    if position < filter.next_index {
                        filter.next_index -= 1;
                    }
                }
            }
            if palette.selected >= palette.items.len() {
                palette.selected = palette.items.len().saturating_sub(1);
            }
        }
        let close = result.is_ok() && palette.items.is_empty() && palette.session_filter.is_none();
        if close {
            self.palette = None;
        }
        match result {
            Ok(()) => self.show_toast("session deleted".to_string()),
            Err(error) => self.show_toast(format!("cannot delete session: {error}")),
        }
        self.dirty = true;
    }
}

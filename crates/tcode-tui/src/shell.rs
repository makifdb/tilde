//! Inline shell modal: pty shell sessions, cd handling, rendering and events.

use super::*;

/// A `!` shell command the TUI runs itself, outside the agent loop.
pub(crate) struct ShellRequest {
    pub(crate) modal_id: u64,
    pub(crate) entry: usize,
    pub(crate) command: String,
    pub(crate) cwd: PathBuf,
    pub(crate) sandbox: Option<Sandbox>,
    pub(crate) cancel: tokio_util::sync::CancellationToken,
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) control: mpsc::UnboundedReceiver<ShellPtyControl>,
}

/// Running command state inside the interactive shell modal.
#[derive(Debug, Clone)]
pub(crate) struct ShellRun {
    pub(crate) entry: usize,
    pub(crate) cancel: tokio_util::sync::CancellationToken,
    pub(crate) started_at: Instant,
    pub(crate) control: mpsc::UnboundedSender<ShellPtyControl>,
    pub(crate) cols: u16,
    pub(crate) rows: u16,
}

/// Event sent from the background shell runner to the UI loop.
pub(crate) enum ShellEvent {
    Output {
        modal_id: u64,
        entry: usize,
        stderr: bool,
        text: String,
    },
    Preview {
        modal_id: u64,
        entry: usize,
        text: String,
    },
    Finished {
        modal_id: u64,
        entry: usize,
        result: Result<ShellResult, String>,
    },
}

pub(crate) const SHELL_ENTRY_MAX_OUTPUT_BYTES: usize = 512 * 1024;
pub(crate) const SHELL_HISTORY_MAX: usize = 200;
pub(crate) const SHELL_SHARE_MAX_LINES: usize = 100;
pub(crate) const SHELL_SHARE_MAX_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShellEntryStatus {
    Running,
    Done(i32),
    Cancelled,
    Error(String),
}

#[derive(Debug, Clone)]
pub(crate) struct ShellChunk {
    pub(crate) stderr: bool,
    pub(crate) text: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ShellEntryRows {
    pub(crate) width: usize,
    pub(crate) revision: u64,
    pub(crate) lines: Vec<StoredLine>,
}

/// One command block (prompt, streamed output, exit status) in the shell modal.
#[derive(Debug, Clone)]
pub(crate) struct ShellEntry {
    pub(crate) command: String,
    pub(crate) chunks: Vec<ShellChunk>,
    pub(crate) preview: String,
    pub(crate) partial_index: [Option<usize>; 2],
    pub(crate) partial_overwrite: [bool; 2],
    pub(crate) output_bytes: usize,
    pub(crate) truncated: bool,
    pub(crate) status: ShellEntryStatus,
    pub(crate) revision: u64,
    pub(crate) rows_cache: Option<ShellEntryRows>,
    pub(crate) started_at: Instant,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) shared: bool,
}

impl ShellEntry {
    pub(crate) fn running(command: String) -> Self {
        Self {
            command,
            chunks: Vec::new(),
            preview: String::new(),
            partial_index: [None, None],
            partial_overwrite: [false, false],
            output_bytes: 0,
            truncated: false,
            status: ShellEntryStatus::Running,
            revision: 0,
            rows_cache: None,
            started_at: Instant::now(),
            duration_ms: None,
            shared: false,
        }
    }

    pub(crate) fn finish(&mut self, status: ShellEntryStatus) {
        self.status = status;
        self.preview.clear();
        self.duration_ms = Some(self.started_at.elapsed().as_millis() as u64);
        self.revision = self.revision.wrapping_add(1);
        self.rows_cache = None;
    }

    pub(crate) fn set_preview(&mut self, text: String) {
        if self.preview == text {
            return;
        }
        self.preview = text;
        self.revision = self.revision.wrapping_add(1);
        self.rows_cache = None;
    }

    pub(crate) fn mark_shared(&mut self) {
        self.shared = true;
        self.revision = self.revision.wrapping_add(1);
        self.rows_cache = None;
    }

    pub(crate) fn partial_text(&self, stream: usize) -> Option<&str> {
        let index = self.partial_index[stream]?;
        self.chunks.get(index).map(|chunk| chunk.text.as_str())
    }

    pub(crate) fn set_chunk(&mut self, index: usize, text: String) {
        if let Some(chunk) = self.chunks.get_mut(index) {
            self.output_bytes = self
                .output_bytes
                .saturating_sub(chunk.text.len())
                .saturating_add(text.len());
            chunk.text = text;
        }
    }

    pub(crate) fn push_chunk(&mut self, stderr: bool, text: String) {
        self.output_bytes = self.output_bytes.saturating_add(text.len());
        self.chunks.push(ShellChunk { stderr, text });
    }

    pub(crate) fn truncate_output(&mut self, stderr: bool) {
        if self.truncated {
            return;
        }
        self.truncated = true;
        let stream = usize::from(stderr);
        self.partial_index[stream] = None;
        self.partial_overwrite[stream] = false;
        let marker = "\n[output truncated]\n".to_string();
        self.push_chunk(stderr, marker);
    }

    /// Appends normalized output, applying carriage-return progress rewrites
    /// and preserving interleaved stdout/stderr order.
    pub(crate) fn append_output(&mut self, stderr: bool, text: &str) {
        if text.is_empty() || self.truncated {
            return;
        }
        if self.output_bytes.saturating_add(text.len()) > SHELL_ENTRY_MAX_OUTPUT_BYTES {
            self.truncate_output(stderr);
            self.revision = self.revision.wrapping_add(1);
            self.rows_cache = None;
            return;
        }
        let mut rest = text;
        while !rest.is_empty() {
            if let Some(newline) = rest.find('\n') {
                let (part, after) = rest.split_at(newline);
                self.complete_line(stderr, part);
                rest = &after[1..];
            } else {
                self.update_partial(stderr, rest);
                rest = "";
            }
        }
        self.revision = self.revision.wrapping_add(1);
        self.rows_cache = None;
    }

    pub(crate) fn complete_line(&mut self, stderr: bool, part: &str) {
        let stream = usize::from(stderr);
        let existing = self.partial_text(stream).unwrap_or("").to_string();
        let existing_index = self.partial_index[stream].take();
        let overwrite = std::mem::take(&mut self.partial_overwrite[stream]);
        let combined = if overwrite && existing_index.is_some() {
            part.to_string()
        } else {
            format!("{existing}{part}")
        };
        let line = combined.rsplit('\r').next().unwrap_or("");
        let text = format!("{line}\n");
        if let Some(index) = existing_index {
            self.set_chunk(index, text);
            self.merge_chunk_into_previous(index, stderr);
            return;
        }
        let last_index = self.chunks.len().saturating_sub(1);
        let can_merge = !self.chunks.is_empty()
            && self.chunks[last_index].stderr == stderr
            && self
                .partial_index
                .iter()
                .all(|partial| *partial != Some(last_index));
        if can_merge {
            let mut merged = self.chunks[last_index].text.clone();
            merged.push_str(&text);
            self.set_chunk(last_index, merged);
        } else {
            self.push_chunk(stderr, text);
        }
    }

    pub(crate) fn merge_chunk_into_previous(&mut self, index: usize, stderr: bool) {
        if index == 0 {
            return;
        }
        let previous = index - 1;
        let can_merge = self.chunks[previous].stderr == stderr
            && self
                .partial_index
                .iter()
                .all(|partial| *partial != Some(previous));
        if !can_merge {
            return;
        }
        let previous_len = self.chunks[previous].text.len();
        let current = self.chunks.remove(index);
        let mut merged = std::mem::take(&mut self.chunks[previous].text);
        merged.push_str(&current.text);
        self.output_bytes = self
            .output_bytes
            .saturating_sub(previous_len)
            .saturating_sub(current.text.len())
            .saturating_add(merged.len());
        self.chunks[previous].text = merged;
        for partial in &mut self.partial_index {
            if let Some(value) = partial {
                if *value == index {
                    *partial = None;
                } else if *value > index {
                    *value -= 1;
                }
            }
        }
    }

    pub(crate) fn update_partial(&mut self, stderr: bool, part: &str) {
        let stream = usize::from(stderr);
        let existing = self.partial_text(stream).unwrap_or("").to_string();
        let existing_index = self.partial_index[stream];
        let partial = if part.contains('\r') {
            let segment = part
                .rsplit('\r')
                .find(|segment| !segment.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| existing.clone());
            self.partial_overwrite[stream] = part.ends_with('\r');
            segment
        } else {
            if existing_index.is_none() {
                self.partial_overwrite[stream] = false;
            }
            format!("{existing}{part}")
        };
        if let Some(index) = self.partial_index[stream] {
            self.set_chunk(index, partial);
        } else if !partial.is_empty() {
            let index = self.chunks.len();
            self.push_chunk(stderr, partial);
            self.partial_index[stream] = Some(index);
        }
    }

    pub(crate) fn ensure_rows(&mut self, width: usize) {
        let width = width.max(1);
        let fresh = self
            .rows_cache
            .as_ref()
            .is_some_and(|cache| cache.width == width && cache.revision == self.revision);
        if fresh {
            return;
        }
        let lines = shell_entry_lines(self, width);
        self.rows_cache = Some(ShellEntryRows {
            width,
            revision: self.revision,
            lines,
        });
    }

    pub(crate) fn rows(&self) -> &[StoredLine] {
        self.rows_cache
            .as_ref()
            .map(|cache| cache.lines.as_slice())
            .unwrap_or(&[])
    }
}

/// State of the interactive `!` shell modal: scrollback, command input,
/// history and the currently running PTY process.
#[derive(Debug, Clone)]
pub(crate) struct ShellModal {
    pub(crate) id: u64,
    pub(crate) cwd: PathBuf,
    pub(crate) previous_cwd: Option<PathBuf>,
    pub(crate) input: String,
    pub(crate) cursor: usize,
    pub(crate) selection: Option<TextSelection>,
    pub(crate) entries: Vec<ShellEntry>,
    pub(crate) history: Vec<String>,
    pub(crate) history_pos: Option<usize>,
    pub(crate) history_draft: Option<String>,
    pub(crate) running: Option<ShellRun>,
    pub(crate) cancel_requested: bool,
    pub(crate) scroll_top: Option<usize>,
    pub(crate) frozen_for_selection: bool,
    pub(crate) body_area: Rect,
    pub(crate) screen_rows: Vec<String>,
    pub(crate) total_rows: usize,
    pub(crate) body_height: usize,
    pub(crate) input_text_width: usize,
    pub(crate) pty_cols: u16,
    pub(crate) pty_rows: u16,
}

impl ShellModal {
    pub(crate) fn new(id: u64, cwd: PathBuf) -> Self {
        Self {
            id,
            cwd,
            previous_cwd: None,
            input: String::new(),
            cursor: 0,
            selection: None,
            entries: Vec::new(),
            history: Vec::new(),
            history_pos: None,
            history_draft: None,
            running: None,
            cancel_requested: false,
            scroll_top: None,
            frozen_for_selection: false,
            body_area: Rect::new(0, 0, 0, 0),
            screen_rows: Vec::new(),
            total_rows: 0,
            body_height: 1,
            input_text_width: 80,
            pty_cols: 80,
            pty_rows: 24,
        }
    }

    pub(crate) fn busy(&self) -> bool {
        self.running.is_some()
    }

    pub(crate) fn sync_pty_size(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if self.pty_cols == cols && self.pty_rows == rows {
            return;
        }
        self.pty_cols = cols;
        self.pty_rows = rows;
        if let Some(run) = self.running.as_mut() {
            if run.cols != cols || run.rows != rows {
                run.cols = cols;
                run.rows = rows;
                let _ = run.control.send(ShellPtyControl::Resize { cols, rows });
            }
        }
    }

    pub(crate) fn running_command(&self) -> Option<&str> {
        let run = self.running.as_ref()?;
        self.entries
            .get(run.entry)
            .map(|entry| entry.command.as_str())
    }

    pub(crate) fn reset_history_nav(&mut self) {
        self.history_pos = None;
        self.history_draft = None;
    }

    pub(crate) fn record_history(&mut self, command: &str) {
        let command = command.trim();
        if command.is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) != Some(command) {
            self.history.push(command.to_string());
        }
        while self.history.len() > SHELL_HISTORY_MAX {
            self.history.remove(0);
        }
        self.reset_history_nav();
    }

    pub(crate) fn history_up(&mut self) {
        if self.history.is_empty() {
            return;
        }
        match self.history_pos {
            None => {
                self.history_draft = Some(self.input.clone());
                let index = self.history.len() - 1;
                self.history_pos = Some(index);
                self.input = self.history[index].clone();
                self.cursor = self.input.len();
            }
            Some(index) if index > 0 => {
                self.history_pos = Some(index - 1);
                self.input = self.history[index - 1].clone();
                self.cursor = self.input.len();
            }
            _ => {}
        }
    }

    pub(crate) fn history_down(&mut self) {
        let Some(index) = self.history_pos else {
            return;
        };
        if index + 1 < self.history.len() {
            self.history_pos = Some(index + 1);
            self.input = self.history[index + 1].clone();
        } else {
            self.history_pos = None;
            self.input = self.history_draft.take().unwrap_or_default();
        }
        self.cursor = self.input.len();
    }

    pub(crate) fn insert_char(&mut self, ch: char) {
        self.input.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
        self.reset_history_nav();
    }

    pub(crate) fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.input.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.reset_history_nav();
    }

    pub(crate) fn delete_backward(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let start = prev_boundary(&self.input, self.cursor);
        self.input.replace_range(start..self.cursor, "");
        self.cursor = start;
        self.reset_history_nav();
    }

    pub(crate) fn delete_forward(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        let end = next_boundary(&self.input, self.cursor);
        self.input.replace_range(self.cursor..end, "");
        self.reset_history_nav();
    }

    pub(crate) fn delete_word_backward(&mut self) {
        let start = prev_word_boundary(&self.input, self.cursor);
        if start < self.cursor {
            self.input.replace_range(start..self.cursor, "");
            self.cursor = start;
            self.reset_history_nav();
        }
    }

    pub(crate) fn kill_to_line_end(&mut self) {
        let (_, end) = cursor_line_bounds(&self.input, self.cursor);
        if end > self.cursor {
            self.input.replace_range(self.cursor..end, "");
            self.reset_history_nav();
        }
    }

    pub(crate) fn clear_scrollback(&mut self) {
        self.entries.clear();
        self.scroll_top = None;
        self.frozen_for_selection = false;
        self.selection = None;
    }

    pub(crate) fn scroll_up(&mut self, rows: usize) {
        let max_top = self.total_rows.saturating_sub(self.body_height.max(1));
        if max_top == 0 {
            self.scroll_top = None;
            return;
        }
        let current = self.scroll_top.unwrap_or(max_top);
        let next = current.saturating_sub(rows);
        self.scroll_top = if next >= max_top { None } else { Some(next) };
        self.frozen_for_selection = false;
    }

    pub(crate) fn scroll_down(&mut self, rows: usize) {
        let max_top = self.total_rows.saturating_sub(self.body_height.max(1));
        if max_top == 0 {
            self.scroll_top = None;
            return;
        }
        let current = self.scroll_top.unwrap_or(max_top);
        let next = (current + rows).min(max_top);
        self.scroll_top = if next >= max_top { None } else { Some(next) };
        self.frozen_for_selection = false;
    }

    pub(crate) fn freeze_scroll_for_selection(&mut self) {
        if self.scroll_top.is_none() {
            let max_top = self.total_rows.saturating_sub(self.body_height.max(1));
            if max_top > 0 {
                self.scroll_top = Some(max_top);
                self.frozen_for_selection = true;
            }
        }
    }

    pub(crate) fn finish_selection(&mut self) {
        if self.frozen_for_selection {
            self.frozen_for_selection = false;
            self.scroll_top = None;
        }
    }
}

/// A simple `cd` command parsed in the TUI so the modal shell keeps its cwd.
pub(crate) struct CdRequest {
    pub(crate) target: Option<String>,
}

pub(crate) fn is_exit_command(command: &str) -> bool {
    let mut parts = command.split_whitespace();
    if parts.next() != Some("exit") {
        return false;
    }
    match (parts.next(), parts.next()) {
        (None, None) => true,
        (Some(code), None) => code.parse::<i32>().is_ok(),
        _ => false,
    }
}

pub(crate) fn resolve_cd_target(
    cwd: &Path,
    previous_cwd: Option<&Path>,
    home: Option<&Path>,
    target: Option<&str>,
) -> Result<PathBuf, String> {
    match target {
        None => home
            .map(Path::to_path_buf)
            .ok_or_else(|| "HOME is not set".to_string()),
        Some("-") => previous_cwd
            .map(Path::to_path_buf)
            .ok_or_else(|| "OLDPWD not set".to_string()),
        Some(arg) => {
            let path = if arg == "~" {
                home.map(Path::to_path_buf)
                    .ok_or_else(|| "HOME is not set".to_string())?
            } else if let Some(rest) = arg.strip_prefix("~/") {
                home.map(Path::to_path_buf)
                    .ok_or_else(|| "HOME is not set".to_string())?
                    .join(rest)
            } else {
                PathBuf::from(arg)
            };
            let path = if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            };
            if !path.is_dir() {
                Err(format!("{arg}: No such file or directory"))
            } else {
                std::fs::canonicalize(&path).map_err(|error| error.to_string())
            }
        }
    }
}

pub(crate) fn split_shell_words(input: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if q == '"' && ch == '\\' {
                    word.push(chars.next()?);
                } else {
                    word.push(ch);
                }
            }
            None => {
                if ch.is_whitespace() {
                    if in_word {
                        words.push(std::mem::take(&mut word));
                        in_word = false;
                    }
                } else if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                    in_word = true;
                } else if ch == '\\' {
                    word.push(chars.next()?);
                    in_word = true;
                } else {
                    word.push(ch);
                    in_word = true;
                }
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_word {
        words.push(word);
    }
    Some(words)
}

pub(crate) fn parse_cd_command(command: &str) -> Option<CdRequest> {
    let trimmed = command.trim();
    let rest = trimmed.strip_prefix("cd")?;
    if !rest.is_empty() && !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    if rest.chars().any(|ch| {
        matches!(
            ch,
            ';' | '&' | '|' | '<' | '>' | '(' | ')' | '$' | '`' | '\n'
        )
    }) {
        return None;
    }
    let mut args = split_shell_words(rest.trim())?;
    if args.first().map(String::as_str) == Some("--") {
        args.remove(0);
    }
    let target = match args.as_slice() {
        [] => None,
        [arg] => {
            if arg.starts_with('~') && arg != "~" && !arg.starts_with("~/") {
                return None;
            }
            Some(arg.clone())
        }
        _ => return None,
    };
    Some(CdRequest { target })
}

pub(crate) fn shell_modal_body_size(area: Rect) -> Option<(u16, u16)> {
    if area.height < 4 || area.width < 12 {
        return None;
    }
    let modal_width = area
        .width
        .saturating_sub(2)
        .max(area.width.min(20))
        .min(area.width);
    let modal_height = area
        .height
        .saturating_sub(2)
        .max(10.min(area.height))
        .min(area.height);
    let inner_width = modal_width.checked_sub(2)?;
    let inner_height = modal_height.checked_sub(2)?;
    if inner_width < 8 || inner_height < 4 {
        return None;
    }
    let body_width = (inner_width as usize).saturating_sub(2).max(1);
    let input_height = 3u16.min(inner_height.saturating_sub(1)).max(1);
    let spacer = u16::from(inner_height > input_height + 1);
    let body_height = inner_height
        .saturating_sub(input_height)
        .saturating_sub(spacer)
        .max(1);
    Some((body_width.min(u16::MAX as usize) as u16, body_height))
}

pub(crate) fn shell_cwd_label(cwd: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let display = match &home {
        Some(home) if cwd == home => "~".to_string(),
        Some(home) => cwd
            .strip_prefix(home)
            .map(|rest| format!("~/{}", rest.display()))
            .unwrap_or_else(|_| cwd.display().to_string()),
        None => cwd.display().to_string(),
    };
    clip_line(&display, 32)
}

pub(crate) fn shell_modal_title(modal: &ShellModal, spinner: &str) -> String {
    let cwd = shell_cwd_label(&modal.cwd);
    let status = if let Some(run) = &modal.running {
        if modal.cancel_requested {
            format!("{spinner} cancelling")
        } else {
            format!(
                "{spinner} running · {}s",
                run.started_at.elapsed().as_secs()
            )
        }
    } else {
        "ready".to_string()
    };
    format!(" ! shell · {cwd} · {status} ")
}

pub(crate) fn shell_modal_footer(modal: &ShellModal) -> String {
    let mut text = if modal.busy() {
        " ! shell — keys go to command · Esc cancels · PgUp/PgDn scroll".to_string()
    } else {
        " ! shell — Enter run · ↑/↓ history · Ctrl+S send to model · PgUp/PgDn scroll · Esc close"
            .to_string()
    };
    if modal.scroll_top.is_some() {
        text.push_str(" · PgDn bottom");
    }
    text.push(' ');
    text
}

pub(crate) fn shell_prompt_lines(command: &str, width: usize) -> Vec<StoredLine> {
    let prefix = "❯ ";
    let prefix_width = UnicodeWidthStr::width(prefix);
    let inner = width.saturating_sub(prefix_width).max(1);
    let command_style = Style::default()
        .fg(theme::TEXT)
        .add_modifier(Modifier::BOLD);
    let mut lines = Vec::new();
    for (line_index, raw) in command.split('\n').enumerate() {
        let spans = vec![Span::styled(raw.to_string(), command_style)];
        let wrapped = wrap_spans(&spans, inner);
        let wrapped = if wrapped.is_empty() {
            vec![Vec::new()]
        } else {
            wrapped
        };
        for (index, span_line) in wrapped.into_iter().enumerate() {
            let first = line_index == 0 && index == 0;
            let mut spans = vec![Span::styled(
                if first {
                    prefix.to_string()
                } else {
                    " ".repeat(prefix_width)
                },
                Style::default()
                    .fg(theme::ACCENT)
                    .add_modifier(Modifier::BOLD),
            )];
            spans.extend(span_line);
            lines.push(StoredLine::spans(spans));
        }
    }
    lines
}

pub(crate) fn shell_output_lines(text: &str, width: usize) -> Vec<StoredLine> {
    if text.is_empty() {
        return Vec::new();
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    let style = Style::default().fg(BTW_SURFACE_FG);
    wrap_preformatted(body, width)
        .into_iter()
        .map(|line| StoredLine::plain(line, style))
        .collect()
}

pub(crate) fn shell_status_lines(status: &ShellEntryStatus, width: usize) -> Vec<StoredLine> {
    let (text, style) = match status {
        ShellEntryStatus::Running | ShellEntryStatus::Done(0) => return Vec::new(),
        ShellEntryStatus::Done(code) => (format!("exit code {code}"), theme::error()),
        ShellEntryStatus::Cancelled => ("cancelled".to_string(), theme::warn()),
        ShellEntryStatus::Error(message) => (format!("error: {message}"), theme::error()),
    };
    wrap_preformatted(&text, width)
        .into_iter()
        .map(|line| StoredLine::plain(line, style))
        .collect()
}

pub(crate) fn shell_entry_lines(entry: &ShellEntry, width: usize) -> Vec<StoredLine> {
    let mut lines = shell_prompt_lines(&entry.command, width);
    for chunk in &entry.chunks {
        lines.extend(shell_output_lines(&chunk.text, width));
    }
    if !entry.preview.is_empty() {
        lines.extend(shell_output_lines(&entry.preview, width));
    }
    lines.extend(shell_status_lines(&entry.status, width));
    if entry.shared {
        lines.push(StoredLine::plain(
            "shared with model".to_string(),
            theme::muted(),
        ));
    }
    lines
}

pub(crate) fn shell_entry_output_text(entry: &ShellEntry) -> String {
    let mut text = String::new();
    for chunk in &entry.chunks {
        text.push_str(&chunk.text);
    }
    text
}

pub(crate) fn shell_clean_shared_output(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n");
    let mut out = String::new();
    for line in normalized.split('\n') {
        let line = line.rsplit('\r').next().unwrap_or(line);
        let cleaned: String = line
            .chars()
            .filter(|ch| !ch.is_control() || *ch == '\t')
            .collect();
        out.push_str(cleaned.trim_end());
        out.push('\n');
    }
    out.trim_end().to_string()
}

pub(crate) fn shell_share_payload(entry: &ShellEntry, cwd: &Path) -> String {
    let status = match &entry.status {
        ShellEntryStatus::Running => "running".to_string(),
        ShellEntryStatus::Done(code) => format!("exit_code: {code}"),
        ShellEntryStatus::Cancelled => "cancelled".to_string(),
        ShellEntryStatus::Error(message) => format!("error: {message}"),
    };
    let mut output = shell_clean_shared_output(&shell_entry_output_text(entry));
    if output.len() > SHELL_SHARE_MAX_BYTES {
        let mut start = output.len() - SHELL_SHARE_MAX_BYTES;
        while start < output.len() && !output.is_char_boundary(start) {
            start += 1;
        }
        output = format!("[earlier output omitted]\n{}", &output[start..]);
    }
    let lines: Vec<&str> = output.lines().collect();
    if lines.len() > SHELL_SHARE_MAX_LINES {
        let omitted = lines.len() - SHELL_SHARE_MAX_LINES;
        output = format!(
            "[{omitted} earlier lines omitted]\n{}",
            lines[omitted..].join("\n")
        );
    }
    if output.is_empty() {
        output = "(no output)".to_string();
    }
    let mut payload = format!(
        "[user shell command]\ncommand: {}\ncwd: {}\nstatus: {}",
        entry.command,
        cwd.display(),
        status
    );
    if let Some(duration_ms) = entry.duration_ms {
        payload.push_str(&format!("\nduration_ms: {duration_ms}"));
    }
    payload.push_str(&format!("\noutput:\n{output}\n[/user shell command]"));
    payload
}

pub(crate) fn shell_pty_key_bytes(key: &KeyEvent) -> Option<Vec<u8>> {
    use KeyCode::*;
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let bytes = match key.code {
        Char(ch) => {
            if control {
                if ch == '?' {
                    vec![0x7f]
                } else if ch.is_ascii() {
                    vec![(ch as u8) & 0x1f]
                } else {
                    return None;
                }
            } else if ch.is_ascii_control() {
                return None;
            } else {
                let mut buffer = [0u8; 4];
                ch.encode_utf8(&mut buffer).as_bytes().to_vec()
            }
        }
        Enter => vec![b'\r'],
        Tab => vec![b'\t'],
        BackTab => b"\x1b[Z".to_vec(),
        Backspace => vec![0x7f],
        Esc => vec![0x1b],
        Up => b"\x1b[A".to_vec(),
        Down => b"\x1b[B".to_vec(),
        Right => b"\x1b[C".to_vec(),
        Left => b"\x1b[D".to_vec(),
        Home => b"\x1b[H".to_vec(),
        End => b"\x1b[F".to_vec(),
        PageUp => b"\x1b[5~".to_vec(),
        PageDown => b"\x1b[6~".to_vec(),
        Insert => b"\x1b[2~".to_vec(),
        Delete => b"\x1b[3~".to_vec(),
        F(1) => b"\x1bOP".to_vec(),
        F(2) => b"\x1bOQ".to_vec(),
        F(3) => b"\x1bOR".to_vec(),
        F(4) => b"\x1bOS".to_vec(),
        F(5) => b"\x1b[15~".to_vec(),
        F(6) => b"\x1b[17~".to_vec(),
        F(7) => b"\x1b[18~".to_vec(),
        F(8) => b"\x1b[19~".to_vec(),
        F(9) => b"\x1b[20~".to_vec(),
        F(10) => b"\x1b[21~".to_vec(),
        F(11) => b"\x1b[23~".to_vec(),
        F(12) => b"\x1b[24~".to_vec(),
        _ => return None,
    };
    if alt && !matches!(key.code, Esc) {
        let mut prefixed = Vec::with_capacity(bytes.len() + 1);
        prefixed.push(0x1b);
        prefixed.extend(bytes);
        Some(prefixed)
    } else {
        Some(bytes)
    }
}

pub(crate) fn render_shell_modal(
    frame: &mut Frame,
    area: Rect,
    modal: &mut ShellModal,
    spinner: &str,
) -> (Rect, Vec<String>) {
    if area.height < 4 || area.width < 12 {
        return (Rect::new(0, 0, 0, 0), Vec::new());
    }
    let modal_width = area
        .width
        .saturating_sub(2)
        .max(area.width.min(20))
        .min(area.width);
    let modal_height = area
        .height
        .saturating_sub(2)
        .max(10.min(area.height))
        .min(area.height);
    let rect = Rect::new(
        area.x + (area.width - modal_width) / 2,
        area.y + (area.height - modal_height) / 2,
        modal_width,
        modal_height,
    );
    frame.render_widget(Clear, rect);
    frame
        .buffer_mut()
        .set_style(rect, Style::default().fg(BTW_SURFACE_FG).bg(BTW_SURFACE_BG));
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::accent())
        .title(Line::from(Span::styled(
            shell_modal_title(modal, spinner),
            theme::accent_bright().add_modifier(Modifier::BOLD),
        )));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.width < 8 || inner.height < 4 {
        return (Rect::new(0, 0, 0, 0), Vec::new());
    }
    let inner_width = inner.width as usize;
    let body_width = inner_width.saturating_sub(2).max(1);
    let input_height = 3u16.min(inner.height.saturating_sub(1)).max(1);
    let spacer = u16::from(inner.height > input_height + 1);
    let body_height = inner
        .height
        .saturating_sub(input_height)
        .saturating_sub(spacer)
        .max(1);
    let body_area = Rect::new(inner.x, inner.y, inner.width, body_height);
    modal.sync_pty_size(body_width as u16, body_area.height.max(1));
    let input_y = inner.y + body_height + spacer;
    let input_area = Rect::new(
        inner.x,
        input_y,
        inner.width,
        inner.height.saturating_sub(body_height + spacer).max(1),
    );

    for entry in &mut modal.entries {
        entry.ensure_rows(body_width);
    }
    let tail = modal.running.as_ref().map(|run| {
        let status = if modal.cancel_requested {
            format!("{spinner} cancelling…")
        } else {
            format!(
                "{spinner} running · {}s · Esc cancels",
                run.started_at.elapsed().as_secs()
            )
        };
        StoredLine::plain(status, theme::accent())
    });
    let mut total_rows: usize = modal.entries.iter().map(|entry| entry.rows().len()).sum();
    if tail.is_some() {
        total_rows += 1;
    }
    modal.total_rows = total_rows;
    modal.body_height = body_area.height.max(1) as usize;
    if let Some(top) = modal.scroll_top {
        let max_top = modal.total_rows.saturating_sub(modal.body_height);
        if top >= max_top {
            modal.scroll_top = None;
        }
    }
    let max_top = modal.total_rows.saturating_sub(modal.body_height);
    let top = modal.scroll_top.unwrap_or(max_top);
    let bottom = (top + modal.body_height).min(modal.total_rows);
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(modal.body_height);
    let mut rows: Vec<String> = Vec::with_capacity(modal.body_height);
    let push_body_line =
        |line: &StoredLine, lines: &mut Vec<Line<'static>>, rows: &mut Vec<String>| {
            let view = stored_line_view(line, body_width);
            let mut spans = Vec::with_capacity(view.spans.len() + 1);
            spans.push(Span::raw(" "));
            spans.extend(view.spans);
            let padded = Line::from(spans);
            rows.push(line_plain(&padded, inner_width));
            lines.push(padded);
        };
    let mut cursor_row = 0usize;
    for entry in &modal.entries {
        let entry_rows = entry.rows();
        let entry_end = cursor_row + entry_rows.len();
        if entry_end > top && cursor_row < bottom {
            let from = top.saturating_sub(cursor_row);
            let to = (bottom - cursor_row).min(entry_rows.len());
            for line in &entry_rows[from..to] {
                push_body_line(line, &mut lines, &mut rows);
            }
        }
        cursor_row = entry_end;
    }
    if let Some(tail) = tail {
        if cursor_row >= top && cursor_row < bottom {
            push_body_line(&tail, &mut lines, &mut rows);
        }
    }
    if modal.entries.is_empty() && modal.running.is_none() {
        lines.push(Line::from(Span::styled(
            " Type a shell command below to get started.",
            theme::muted(),
        )));
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), body_area);

    let busy = modal.busy();
    let title = if busy {
        " program input ".to_string()
    } else {
        " command ".to_string()
    };
    let input_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme::ACCENT))
        .title(title);
    let field = input_block.inner(input_area);
    frame.render_widget(input_block, input_area);
    if field.width > 3 && field.height > 0 {
        if busy {
            let status = if modal.cancel_requested {
                " cancelling…"
            } else {
                " keys go to the command · Esc cancels"
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(status, theme::muted()))),
                field,
            );
        } else {
            let prefix = " ❯ ";
            let prefix_width = UnicodeWidthStr::width(prefix);
            let text_width = (field.width as usize).saturating_sub(prefix_width).max(1);
            modal.input_text_width = text_width;
            let input_rows = composer_rows(&modal.input, text_width);
            let (cursor_row, cursor_column) =
                composer_cursor_at(&modal.input, modal.cursor, text_width);
            let visible_rows = field.height as usize;
            let start_row = cursor_row.saturating_sub(visible_rows.saturating_sub(1));
            let mut out: Vec<Line> = Vec::new();
            for (row_index, (start, end)) in input_rows
                .iter()
                .enumerate()
                .skip(start_row)
                .take(visible_rows)
            {
                let empty = modal.input.is_empty();
                let text = if empty {
                    "Run a shell command…".to_string()
                } else {
                    modal.input[*start..*end].to_string()
                };
                let style = if empty { theme::muted() } else { theme::text() };
                let row_prefix = if row_index == 0 { prefix } else { "   " };
                out.push(Line::from(vec![
                    Span::styled(row_prefix.to_string(), theme::accent()),
                    Span::styled(text, style),
                ]));
            }
            frame.render_widget(Paragraph::new(Text::from(out)), field);
            let row_offset = cursor_row.saturating_sub(start_row);
            if row_offset < visible_rows {
                let x = field.x + prefix_width as u16 + cursor_column as u16;
                let y = field.y + row_offset as u16;
                frame.set_cursor_position(Position::new(
                    x.min(field.right().saturating_sub(1)),
                    y.min(field.bottom().saturating_sub(1)),
                ));
            }
        }
    }
    (body_area, rows)
}

pub(crate) fn spawn_shell(request: ShellRequest, tx: mpsc::UnboundedSender<ShellEvent>) {
    tokio::spawn(async move {
        let modal_id = request.modal_id;
        let entry = request.entry;
        let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel::<ToolShellChunk>();
        let forward_tx = tx.clone();
        let forward = tokio::spawn(async move {
            while let Some(chunk) = chunk_rx.recv().await {
                let event = if chunk.preview {
                    ShellEvent::Preview {
                        modal_id,
                        entry,
                        text: chunk.text,
                    }
                } else {
                    ShellEvent::Output {
                        modal_id,
                        entry,
                        stderr: chunk.stream == ShellStreamKind::Stderr,
                        text: chunk.text,
                    }
                };
                if forward_tx.send(event).is_err() {
                    break;
                }
            }
        });
        let result = run_shell_pty_stream(
            &request.cwd,
            &request.command,
            request.sandbox.as_ref(),
            request.cancel,
            ShellPtyOptions {
                cols: request.cols,
                rows: request.rows,
                control: request.control,
            },
            chunk_tx,
        )
        .await;
        let _ = forward.await;
        let _ = tx.send(ShellEvent::Finished {
            modal_id,
            entry,
            result,
        });
    });
}

impl App {
    pub(crate) fn handle_shell_modal_event(&mut self, event: Event) -> bool {
        if self.shell_modal.is_none() {
            return false;
        }
        match event {
            Event::Paste(text) => {
                let normalized = normalize_paste(&text).into_owned();
                if self.shell_modal.as_ref().is_some_and(ShellModal::busy) {
                    self.send_shell_input(normalized.into_bytes());
                } else {
                    let changed = if let Some(modal) = self.shell_modal.as_mut() {
                        modal.insert_text(&normalized);
                        true
                    } else {
                        false
                    };
                    if changed {
                        self.dirty = true;
                    }
                }
            }
            Event::Mouse(mouse) => {
                let Some(area) = self.shell_modal.as_ref().map(|modal| modal.body_area) else {
                    return true;
                };
                let inside = area.width > 0
                    && area.height > 0
                    && mouse.column >= area.x
                    && mouse.column < area.right()
                    && mouse.row >= area.y
                    && mouse.row < area.bottom();
                let mut changed = false;
                let mut selected = None;
                if let Some(modal) = self.shell_modal.as_mut() {
                    match mouse.kind {
                        MouseEventKind::ScrollUp => {
                            modal.scroll_up(3);
                            modal.selection = None;
                            changed = true;
                        }
                        MouseEventKind::ScrollDown => {
                            modal.scroll_down(3);
                            modal.selection = None;
                            changed = true;
                        }
                        MouseEventKind::Down(MouseButton::Left) if inside => {
                            modal.freeze_scroll_for_selection();
                            modal.selection = Some(TextSelection {
                                anchor: (mouse.column, mouse.row),
                                focus: (mouse.column, mouse.row),
                            });
                            changed = true;
                        }
                        MouseEventKind::Drag(MouseButton::Left) => {
                            if let Some(mut selection) = modal.selection {
                                selection.focus = (
                                    mouse.column.clamp(area.x, area.right().saturating_sub(1)),
                                    mouse.row.clamp(area.y, area.bottom().saturating_sub(1)),
                                );
                                modal.selection = Some(selection);
                                changed = true;
                            }
                        }
                        MouseEventKind::Up(MouseButton::Left) => {
                            if let Some(selection) = modal.selection.take() {
                                if selection.anchor != selection.focus {
                                    selected = Some(selection);
                                }
                                modal.finish_selection();
                                changed = true;
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(selection) = selected {
                    let rows = self
                        .shell_modal
                        .as_ref()
                        .map(|modal| modal.screen_rows.clone())
                        .unwrap_or_default();
                    if let Some(text) = selected_text(&rows, area, selection) {
                        let count = text.chars().count();
                        let copied = copy_to_clipboard(&text);
                        self.show_toast(if copied {
                            format!("copied {count} chars")
                        } else {
                            "clipboard unavailable".to_string()
                        });
                    }
                }
                if changed {
                    self.dirty = true;
                }
            }
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                if self.shell_modal.as_ref().is_some_and(ShellModal::busy) {
                    match key.code {
                        KeyCode::Esc => {
                            self.cancel_shell_running();
                        }
                        KeyCode::PageUp => {
                            if let Some(modal) = self.shell_modal.as_mut() {
                                modal.scroll_up(10);
                                modal.selection = None;
                            }
                            self.dirty = true;
                        }
                        KeyCode::PageDown => {
                            if let Some(modal) = self.shell_modal.as_mut() {
                                modal.scroll_down(10);
                                modal.selection = None;
                            }
                            self.dirty = true;
                        }
                        _ => {
                            if let Some(bytes) = shell_pty_key_bytes(&key) {
                                self.send_shell_input(bytes);
                            }
                        }
                    }
                    return true;
                }
                if control && key.code == KeyCode::Char('c') {
                    let has_input = self
                        .shell_modal
                        .as_ref()
                        .is_some_and(|modal| !modal.input.is_empty());
                    if has_input {
                        if let Some(modal) = self.shell_modal.as_mut() {
                            modal.input.clear();
                            modal.cursor = 0;
                            modal.reset_history_nav();
                        }
                        self.dirty = true;
                    } else {
                        self.close_shell_modal();
                    }
                    return true;
                }
                if control && key.code == KeyCode::Char('d') {
                    let empty = self
                        .shell_modal
                        .as_ref()
                        .is_some_and(|modal| modal.input.is_empty());
                    if empty {
                        self.close_shell_modal();
                    }
                    return true;
                }
                if control && key.code == KeyCode::Char('l') {
                    if let Some(modal) = self.shell_modal.as_mut() {
                        modal.clear_scrollback();
                    }
                    self.dirty = true;
                    return true;
                }
                if control && key.code == KeyCode::Char('s') {
                    self.send_last_shell_result_to_model();
                    return true;
                }
                if control && key.code == KeyCode::Char('u') {
                    if let Some(modal) = self.shell_modal.as_mut() {
                        modal.input.clear();
                        modal.cursor = 0;
                        modal.reset_history_nav();
                    }
                    self.dirty = true;
                    return true;
                }
                if control && key.code == KeyCode::Char('k') {
                    if let Some(modal) = self.shell_modal.as_mut() {
                        modal.kill_to_line_end();
                    }
                    self.dirty = true;
                    return true;
                }
                if control && key.code == KeyCode::Char('w') {
                    if let Some(modal) = self.shell_modal.as_mut() {
                        modal.delete_word_backward();
                    }
                    self.dirty = true;
                    return true;
                }
                if control && key.code == KeyCode::Char('a') {
                    if let Some(modal) = self.shell_modal.as_mut() {
                        let (start, _) = cursor_line_bounds(&modal.input, modal.cursor);
                        modal.cursor = start;
                    }
                    self.dirty = true;
                    return true;
                }
                if control && key.code == KeyCode::Char('e') {
                    if let Some(modal) = self.shell_modal.as_mut() {
                        let (_, end) = cursor_line_bounds(&modal.input, modal.cursor);
                        modal.cursor = end;
                    }
                    self.dirty = true;
                    return true;
                }
                if alt && !matches!(key.code, KeyCode::Left | KeyCode::Right) {
                    return true;
                }
                match key.code {
                    KeyCode::Esc => {
                        self.close_shell_modal();
                    }
                    KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                        if let Some(modal) = self.shell_modal.as_mut() {
                            modal.insert_char('\n');
                            self.dirty = true;
                        }
                    }
                    KeyCode::Enter => self.submit_shell_modal_input(),
                    KeyCode::PageUp => {
                        if let Some(modal) = self.shell_modal.as_mut() {
                            modal.scroll_up(10);
                            modal.selection = None;
                            self.dirty = true;
                        }
                    }
                    KeyCode::PageDown => {
                        if let Some(modal) = self.shell_modal.as_mut() {
                            modal.scroll_down(10);
                            modal.selection = None;
                            self.dirty = true;
                        }
                    }
                    KeyCode::Up => {
                        if let Some(modal) = self.shell_modal.as_mut() {
                            let width = modal.input_text_width.max(1);
                            if cursor_on_first_row(&modal.input, modal.cursor, width) {
                                modal.history_up();
                            } else {
                                modal.cursor =
                                    cursor_vertical(&modal.input, modal.cursor, width, -1);
                            }
                            self.dirty = true;
                        }
                    }
                    KeyCode::Down => {
                        if let Some(modal) = self.shell_modal.as_mut() {
                            let width = modal.input_text_width.max(1);
                            if cursor_on_last_row(&modal.input, modal.cursor, width) {
                                modal.history_down();
                            } else {
                                modal.cursor =
                                    cursor_vertical(&modal.input, modal.cursor, width, 1);
                            }
                            self.dirty = true;
                        }
                    }
                    KeyCode::Backspace => {
                        if let Some(modal) = self.shell_modal.as_mut() {
                            modal.delete_backward();
                            self.dirty = true;
                        }
                    }
                    KeyCode::Delete => {
                        if let Some(modal) = self.shell_modal.as_mut() {
                            modal.delete_forward();
                            self.dirty = true;
                        }
                    }
                    KeyCode::Left => {
                        if let Some(modal) = self.shell_modal.as_mut() {
                            modal.cursor = if control || alt {
                                prev_word_boundary(&modal.input, modal.cursor)
                            } else {
                                prev_boundary(&modal.input, modal.cursor)
                            };
                            self.dirty = true;
                        }
                    }
                    KeyCode::Right => {
                        if let Some(modal) = self.shell_modal.as_mut() {
                            modal.cursor = if control || alt {
                                next_word_boundary(&modal.input, modal.cursor)
                            } else {
                                next_boundary(&modal.input, modal.cursor)
                            };
                            self.dirty = true;
                        }
                    }
                    KeyCode::Home => {
                        if let Some(modal) = self.shell_modal.as_mut() {
                            let (start, _) = cursor_line_bounds(&modal.input, modal.cursor);
                            modal.cursor = start;
                            self.dirty = true;
                        }
                    }
                    KeyCode::End => {
                        if let Some(modal) = self.shell_modal.as_mut() {
                            let (_, end) = cursor_line_bounds(&modal.input, modal.cursor);
                            modal.cursor = end;
                            self.dirty = true;
                        }
                    }
                    KeyCode::Char(ch) => {
                        let plain = key.modifiers == KeyModifiers::NONE
                            || key.modifiers == KeyModifiers::SHIFT;
                        if !ch.is_ascii_control() && (plain || is_altgr(key.modifiers)) {
                            if let Some(modal) = self.shell_modal.as_mut() {
                                modal.insert_char(ch);
                                self.dirty = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        true
    }

    pub(crate) fn take_shell_request(&mut self) -> Option<ShellRequest> {
        self.shell_request.take()
    }

    /// Runs a `!` shell command in the workspace without waking the agent,
    /// opening the interactive shell modal for it.
    pub(crate) fn run_shell(&mut self, command: &str) {
        let command = command.trim();
        if command.is_empty() {
            self.push_local("usage: !<command>");
            return;
        }
        if self.shell_modal.is_some() {
            let busy = self.shell_modal.as_ref().is_some_and(ShellModal::busy);
            if let Some(modal) = self.shell_modal.as_mut() {
                modal.input = command.to_string();
                modal.cursor = modal.input.len();
            }
            if !busy {
                self.submit_shell_modal_input();
            }
            return;
        }
        self.shell_seq = self.shell_seq.wrapping_add(1).max(1);
        let id = self.shell_seq;
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut modal = ShellModal::new(id, cwd);
        modal.input = command.to_string();
        modal.cursor = modal.input.len();
        self.shell_modal = Some(modal);
        self.input_history.record(&format!("!{command}"));
        self.clear_input();
        self.palette = None;
        self.history_search = None;
        self.selection = None;
        self.submit_shell_modal_input();
        self.dirty = true;
    }

    pub(crate) fn shell_busy(&self) -> bool {
        self.shell_modal.as_ref().is_some_and(ShellModal::busy)
    }

    /// Submits the shell modal's input when idle. While a command is running
    /// the keyboard belongs to the child PTY instead of the composer.
    pub(crate) fn submit_shell_modal_input(&mut self) {
        let command = {
            let Some(modal) = self.shell_modal.as_mut() else {
                return;
            };
            if modal.busy() {
                return;
            }
            let raw = modal.input.trim().to_string();
            if raw.is_empty() {
                return;
            }
            let command = raw.strip_prefix('!').unwrap_or(&raw).trim().to_string();
            if command.is_empty() {
                return;
            }
            modal.input.clear();
            modal.cursor = 0;
            modal.reset_history_nav();
            modal.record_history(&command);
            command
        };
        self.run_shell_command_in_modal(command);
        self.dirty = true;
    }

    /// Runs one command inside the shell modal, handling the terminal builtins
    /// (`exit`, `clear`, `cd`) locally before spawning a shell process.
    pub(crate) fn run_shell_command_in_modal(&mut self, command: String) {
        if is_exit_command(&command) {
            self.close_shell_modal();
            return;
        }
        if command == "clear" {
            if let Some(modal) = self.shell_modal.as_mut() {
                modal.clear_scrollback();
            }
            self.dirty = true;
            return;
        }
        if self.shell_busy() {
            return;
        }
        if let Some(cd) = parse_cd_command(&command) {
            self.run_shell_cd(command, cd);
            return;
        }
        self.start_shell_command(command);
    }

    pub(crate) fn run_shell_cd(&mut self, command: String, cd: CdRequest) {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from));
        let Some(modal) = self.shell_modal.as_mut() else {
            return;
        };
        let resolved = resolve_cd_target(
            &modal.cwd,
            modal.previous_cwd.as_deref(),
            home.as_deref(),
            cd.target.as_deref(),
        );
        let mut entry = ShellEntry::running(command);
        match resolved {
            Ok(path) => {
                let print_path = cd.target.as_deref() == Some("-");
                let old = modal.cwd.clone();
                modal.previous_cwd = Some(old);
                let label = path.display().to_string();
                modal.cwd = path;
                if print_path {
                    entry.append_output(false, &format!("{label}\n"));
                }
                entry.finish(ShellEntryStatus::Done(0));
            }
            Err(message) => {
                entry.append_output(true, &format!("cd: {message}\n"));
                entry.finish(ShellEntryStatus::Done(1));
            }
        }
        modal.entries.push(entry);
        modal.scroll_top = None;
        self.dirty = true;
    }

    pub(crate) fn start_shell_command(&mut self, command: String) {
        let sandbox = self.jobs.sandbox();
        let initial_size = shell_modal_body_size(self.transcript_area);
        let Some(modal) = self.shell_modal.as_mut() else {
            return;
        };
        if let Some((cols, rows)) = initial_size {
            modal.sync_pty_size(cols, rows);
        }
        let entry = modal.entries.len();
        modal.entries.push(ShellEntry::running(command.clone()));
        let cancel = tokio_util::sync::CancellationToken::new();
        let (control, control_rx) = mpsc::unbounded_channel();
        let cols = modal.pty_cols.max(1);
        let rows = modal.pty_rows.max(1);
        modal.running = Some(ShellRun {
            entry,
            cancel: cancel.clone(),
            started_at: Instant::now(),
            control,
            cols,
            rows,
        });
        modal.cancel_requested = false;
        modal.scroll_top = None;
        self.shell_request = Some(ShellRequest {
            modal_id: modal.id,
            entry,
            command,
            cwd: modal.cwd.clone(),
            sandbox,
            cancel,
            cols,
            rows,
            control: control_rx,
        });
        self.dirty = true;
    }

    pub(crate) fn send_shell_input(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        if let Some(modal) = self.shell_modal.as_ref() {
            if let Some(run) = &modal.running {
                let _ = run.control.send(ShellPtyControl::Input(bytes));
            }
        }
    }

    pub(crate) fn send_last_shell_result_to_model(&mut self) {
        let payload = {
            let Some(modal) = self.shell_modal.as_mut() else {
                return;
            };
            if modal.busy() {
                return;
            }
            let Some(index) = modal
                .entries
                .iter()
                .rposition(|entry| !matches!(entry.status, ShellEntryStatus::Running))
            else {
                self.show_toast("no completed shell result to send".to_string());
                return;
            };
            if modal.entries[index].shared {
                self.show_toast("shell result already sent to model".to_string());
                return;
            }
            let payload = shell_share_payload(&modal.entries[index], &modal.cwd);
            modal.entries[index].mark_shared();
            payload
        };
        self.handle
            .inject_context(MessageKind::UserShellResult, payload);
        self.show_toast("sent shell result to model".to_string());
        self.dirty = true;
    }

    /// Cancels the running modal command; false when none is running.
    pub(crate) fn cancel_shell_running(&mut self) -> bool {
        let Some(modal) = self.shell_modal.as_mut() else {
            return false;
        };
        let Some(run) = &modal.running else {
            return false;
        };
        run.cancel.cancel();
        modal.cancel_requested = true;
        self.dirty = true;
        true
    }

    /// Cancels the running `!` command; false when none is running.
    pub(crate) fn cancel_shell(&mut self) -> bool {
        self.cancel_shell_running()
    }

    pub(crate) fn close_shell_modal(&mut self) {
        if let Some(modal) = self.shell_modal.take() {
            if let Some(run) = modal.running {
                run.cancel.cancel();
            }
        }
        self.shell_request = None;
        self.dirty = true;
    }

    pub(crate) fn on_shell_event(&mut self, event: ShellEvent) {
        match event {
            ShellEvent::Output {
                modal_id,
                entry,
                stderr,
                text,
            } => {
                let Some(modal) = self
                    .shell_modal
                    .as_mut()
                    .filter(|modal| modal.id == modal_id)
                else {
                    return;
                };
                let Some(entry) = modal.entries.get_mut(entry) else {
                    return;
                };
                entry.append_output(stderr, &text);
                self.dirty = true;
            }
            ShellEvent::Preview {
                modal_id,
                entry,
                text,
            } => {
                let Some(modal) = self
                    .shell_modal
                    .as_mut()
                    .filter(|modal| modal.id == modal_id)
                else {
                    return;
                };
                let Some(entry) = modal.entries.get_mut(entry) else {
                    return;
                };
                entry.set_preview(text);
                self.dirty = true;
            }
            ShellEvent::Finished {
                modal_id,
                entry,
                result,
            } => {
                let Some(modal) = self
                    .shell_modal
                    .as_mut()
                    .filter(|modal| modal.id == modal_id)
                else {
                    return;
                };
                if let Some(entry) = modal.entries.get_mut(entry) {
                    let status = match result {
                        Ok(result) if result.cancelled => ShellEntryStatus::Cancelled,
                        Ok(result) => ShellEntryStatus::Done(result.exit_code.unwrap_or(0)),
                        Err(error) => ShellEntryStatus::Error(error),
                    };
                    entry.finish(status);
                }
                if modal.running.as_ref().is_some_and(|run| run.entry == entry) {
                    modal.running = None;
                    modal.cancel_requested = false;
                }
                self.dirty = true;
            }
        }
    }
}

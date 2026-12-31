//! Composer editing, paste handling, draft/attachments, input history and clipboard.

use super::*;

#[derive(Debug, Default)]
pub(crate) struct InputHistory {
    /// Current workspace's prompts plus this session's cleared drafts, oldest
    /// first; Up/Down walks this list.
    pub(crate) entries: Vec<String>,
    /// Every workspace's prompts, oldest first; Ctrl+R searches this list.
    pub(crate) search_entries: Vec<String>,
    pub(crate) position: Option<usize>,
    pub(crate) draft: Option<(String, usize)>,
    /// Indices in `entries` holding session-only cleared drafts.
    pub(crate) draft_indices: VecDeque<usize>,
    pub(crate) store: Option<HistoryStore>,
}

#[derive(Debug)]
pub(crate) struct HistoryStore {
    pub(crate) path: PathBuf,
    pub(crate) cwd: PathBuf,
}

impl InputHistory {
    pub(crate) fn load(path: PathBuf, cwd: PathBuf) -> Self {
        let key = tilde_core::history::project_key(&cwd);
        let mut history = Self {
            store: Some(HistoryStore {
                path: path.clone(),
                cwd,
            }),
            ..Self::default()
        };
        for entry in tilde_core::history::load(&path) {
            if entry.cwd == key {
                history.entries.push(entry.text.clone());
            }
            history.search_entries.push(entry.text);
        }
        let excess = history.entries.len().saturating_sub(INPUT_HISTORY_MAX);
        history.entries.drain(..excess);
        let excess = history
            .search_entries
            .len()
            .saturating_sub(INPUT_HISTORY_SEARCH_MAX);
        history.search_entries.drain(..excess);
        history
    }

    pub(crate) fn record(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if self.entries.last().map(String::as_str) == Some(text) {
            // A cleared draft that is now submitted still belongs on disk.
            let last_is_draft = self
                .draft_indices
                .back()
                .is_some_and(|index| *index + 1 == self.entries.len());
            if last_is_draft {
                self.draft_indices.pop_back();
                self.persist(text);
            }
        } else {
            self.push_entry(text, false);
            self.push_search(text);
            self.persist(text);
        }
        self.reset();
    }

    /// Records a composer draft cleared with Ctrl+C. Drafts stay in memory for
    /// this session only and the newest [`INPUT_HISTORY_DRAFT_MAX`] are kept.
    pub(crate) fn record_draft(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() || self.entries.last().map(String::as_str) == Some(text) {
            return;
        }
        self.push_entry(text, true);
        self.push_search(text);
        self.reset();
    }

    pub(crate) fn push_entry(&mut self, text: &str, draft: bool) {
        self.entries.push(text.to_string());
        while self.entries.len() > INPUT_HISTORY_MAX {
            self.entries.remove(0);
            self.draft_indices = self
                .draft_indices
                .iter()
                .filter_map(|index| (*index).checked_sub(1).filter(|index| *index > 0))
                .collect();
        }
        if draft {
            self.draft_indices.push_back(self.entries.len() - 1);
            if self.draft_indices.len() > INPUT_HISTORY_DRAFT_MAX {
                if let Some(index) = self.draft_indices.pop_front() {
                    self.entries.remove(index);
                    for draft_index in &mut self.draft_indices {
                        *draft_index = draft_index.saturating_sub(1);
                    }
                }
            }
        }
    }

    pub(crate) fn push_search(&mut self, text: &str) {
        self.search_entries.push(text.to_string());
        if self.search_entries.len() > INPUT_HISTORY_SEARCH_MAX {
            self.search_entries.remove(0);
        }
    }

    pub(crate) fn persist(&self, text: &str) {
        let Some(store) = &self.store else {
            return;
        };
        if let Err(error) = tilde_core::history::append(&store.path, &store.cwd, text) {
            tilde_core::logging::warn(
                "tui",
                "cannot save prompt history",
                serde_json::json!({ "error": error.to_string() }),
            );
        }
    }

    pub(crate) fn reset(&mut self) {
        self.position = None;
        self.draft = None;
    }

    pub(crate) fn previous(&mut self, input: &str, cursor: usize) -> Option<(String, usize)> {
        match self.position {
            None if self.entries.is_empty() => None,
            None => {
                self.draft = Some((input.to_string(), cursor));
                let last = self.entries.len() - 1;
                self.position = Some(last);
                let entry = &self.entries[last];
                Some((entry.clone(), entry.len()))
            }
            Some(0) => None,
            Some(position) => {
                let position = position - 1;
                self.position = Some(position);
                let entry = &self.entries[position];
                Some((entry.clone(), entry.len()))
            }
        }
    }

    pub(crate) fn next(&mut self) -> Option<(String, usize)> {
        let position = self.position?;
        if position + 1 < self.entries.len() {
            let position = position + 1;
            self.position = Some(position);
            let entry = &self.entries[position];
            Some((entry.clone(), entry.len()))
        } else {
            self.position = None;
            self.draft.take()
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.search_entries.is_empty()
    }

    pub(crate) fn reverse_search(
        &self,
        query: &str,
        before: Option<usize>,
    ) -> Option<(usize, String)> {
        let query = query.to_lowercase();
        let start = before
            .unwrap_or(self.search_entries.len())
            .min(self.search_entries.len());
        (0..start).rev().find_map(|index| {
            let entry = &self.search_entries[index];
            if query.is_empty() || entry.to_lowercase().contains(&query) {
                Some((index, entry.clone()))
            } else {
                None
            }
        })
    }
}

#[derive(Debug)]
pub(crate) struct HistorySearch {
    pub(crate) query: String,
    pub(crate) index: Option<usize>,
    pub(crate) original_input: String,
    pub(crate) original_cursor: usize,
}

#[derive(Debug)]
pub(crate) enum PasteOutcome {
    /// A pasted path resolved to a supported attachment.
    Attachment(Result<tilde_media::NormalizedAttachment, String>),
    /// Not an attachment path: insert the text into the composer.
    Text(String),
}

/// Sniffs and decodes a pasted file path. Shared by the off-thread worker and
/// the synchronous fallback used by tests.
pub(crate) fn paste_attachment_outcome(text: String) -> PasteOutcome {
    let Some(path) = pasted_path_candidate(&text) else {
        return PasteOutcome::Text(text);
    };
    match tilde_media::sniff_file_mime(&path) {
        Ok(Some(mime)) if tilde_media::is_supported_attachment_mime(mime) => {
            match tilde_media::load_attachment_file(&path) {
                Ok(normalized) => PasteOutcome::Attachment(Ok(normalized)),
                Err(error) => PasteOutcome::Attachment(Err(format!(
                    "cannot attach {}: {error}",
                    path.display()
                ))),
            }
        }
        Ok(Some(mime)) if mime != "text/plain" => PasteOutcome::Attachment(Err(format!(
            "cannot attach {}: unsupported attachment type: {mime} — supported: {}",
            path.display(),
            tilde_media::SUPPORTED_ATTACHMENTS_HINT
        ))),
        Ok(_) if tilde_media::is_attachment_path(&path) => PasteOutcome::Attachment(Err(format!(
            "cannot attach {}: invalid attachment",
            path.display()
        ))),
        _ => PasteOutcome::Text(text),
    }
}

/// Sniffs and decodes a pasted file path off the UI thread. Pasting a large
/// image path used to read and resize it synchronously inside the input
/// handler, freezing the event loop and stopping the spinner.
pub(crate) fn spawn_paste_attachment(text: String, tx: mpsc::UnboundedSender<PasteOutcome>) {
    tokio::task::spawn_blocking(move || {
        let _ = tx.send(paste_attachment_outcome(text));
    });
}

#[derive(Debug)]
pub(crate) enum ClipboardOutcome {
    Image(Result<tilde_media::NormalizedAttachment, String>),
    Text(String),
    /// Characters copied, or `None` when no clipboard program worked.
    Copied(Option<usize>),
    Empty,
    Failed(String),
}

pub(crate) fn spawn_clipboard_read(tx: mpsc::UnboundedSender<ClipboardOutcome>) {
    tokio::spawn(async move {
        let outcome = match tokio::time::timeout(
            Duration::from_secs(1),
            tokio::task::spawn_blocking(tilde_media::read_clipboard),
        )
        .await
        {
            Err(_) => ClipboardOutcome::Failed("read timed out".to_string()),
            Ok(Err(error)) => ClipboardOutcome::Failed(error.to_string()),
            Ok(Ok(Err(error))) => ClipboardOutcome::Failed(error),
            Ok(Ok(Ok(tilde_media::ClipboardContent::Image(bytes)))) => {
                match tilde_media::normalize_image(&bytes, Some("clipboard.png")) {
                    Ok(normalized) => ClipboardOutcome::Image(Ok(normalized)),
                    Err(error) => ClipboardOutcome::Image(Err(error.to_string())),
                }
            }
            Ok(Ok(Ok(tilde_media::ClipboardContent::Text(text)))) => ClipboardOutcome::Text(text),
            Ok(Ok(Ok(tilde_media::ClipboardContent::Empty))) => ClipboardOutcome::Empty,
        };
        let _ = tx.send(outcome);
    });
}

pub(crate) fn spawn_clipboard_copy(text: String, tx: mpsc::UnboundedSender<ClipboardOutcome>) {
    tokio::task::spawn_blocking(move || {
        let copied = copy_to_clipboard(&text).then(|| text.chars().count());
        let _ = tx.send(ClipboardOutcome::Copied(copied));
    });
}

pub(crate) fn mention_span(input: &str, cursor: usize) -> Option<(usize, usize, String)> {
    let cursor = cursor.min(input.len());
    if !input.is_char_boundary(cursor) {
        return None;
    }
    let start = input[..cursor]
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(index, ch)| index + ch.len_utf8())
        .unwrap_or(0);
    if !input[start..].starts_with('@') {
        return None;
    }
    let end = input[cursor..]
        .find(char::is_whitespace)
        .map(|index| cursor + index)
        .unwrap_or(input.len());
    Some((start, end, input[start + 1..cursor].to_string()))
}

pub(crate) fn normalize_paste(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
}

pub(crate) fn should_collapse_paste(text: &str) -> bool {
    text.split('\n').count() > PASTE_COLLAPSE_MAX_LINES
        || text.chars().count() > PASTE_COLLAPSE_MAX_CHARS
}

pub(crate) fn paste_placeholder(seq: u64, text: &str) -> String {
    if text.contains('\n') {
        let lines = text.split('\n').count();
        format!("[Pasted text #{seq} +{lines} lines]")
    } else {
        format!("[Pasted text #{seq}]")
    }
}

/// Byte ranges of paste placeholders inside `input`, sorted by start.
pub(crate) fn placeholder_ranges(input: &str, placeholders: &[&str]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    for placeholder in placeholders {
        if placeholder.is_empty() {
            continue;
        }
        let mut offset = 0;
        while let Some(index) = input[offset..].find(placeholder) {
            let start = offset + index;
            let end = start + placeholder.len();
            ranges.push((start, end));
            offset = end;
        }
    }
    ranges.sort_unstable();
    ranges
}

pub(crate) fn cursor_on_first_row(input: &str, cursor: usize, width: usize) -> bool {
    composer_cursor_at(input, cursor, width).0 == 0
}

pub(crate) fn cursor_on_last_row(input: &str, cursor: usize, width: usize) -> bool {
    composer_cursor_at(input, cursor, width).0 + 1 == composer_rows(input, width).len()
}

/// Display columns available for composer text inside `area_width`, excluding borders and
/// the prompt marker.
pub(crate) fn composer_text_width(area_width: u16) -> usize {
    usize::from(area_width)
        .saturating_sub(2 + COMPOSER_PREFIX_WIDTH)
        .max(1)
}

/// Nonbreaking spaces keep their word together.
pub(crate) fn is_breakable_space(ch: char) -> bool {
    ch.is_whitespace() && !matches!(ch, '\u{a0}' | '\u{2007}' | '\u{202f}')
}

/// Soft-wrapped visual rows of the composer as byte ranges of `input`.
///
/// Explicit newlines always start a row. A row filled to the last column gets an extra
/// empty row, so the cursor after it lands on the next visual line instead of sitting on
/// the right edge. Rows only split inside a word when the word is wider than the row.
pub(crate) fn composer_rows(input: &str, width: usize) -> Vec<(usize, usize)> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut start = 0;
    for raw in input.split('\n') {
        wrap_composer_line(raw, start, width, &mut rows);
        start += raw.len() + 1;
    }
    rows
}

pub(crate) fn wrap_composer_line(
    raw: &str,
    base: usize,
    width: usize,
    rows: &mut Vec<(usize, usize)>,
) {
    if raw.is_empty() {
        rows.push((base, base));
        return;
    }
    let mut row_start = 0;
    let mut column = 0;
    let mut space_end: Option<usize> = None;
    for (offset, cluster) in raw.grapheme_indices(true) {
        let ch_width = UnicodeWidthStr::width(cluster);
        let space = cluster.chars().all(is_breakable_space);
        // Whitespace hangs off the row end instead of wrapping on its own.
        if !space && column > 0 && column + ch_width > width {
            let break_at = space_end.filter(|end| *end > row_start).unwrap_or(offset);
            rows.push((base + row_start, base + break_at));
            row_start = break_at;
            column = UnicodeWidthStr::width(&raw[row_start..offset]);
        }
        column += ch_width;
        if space {
            space_end = Some(offset + cluster.len());
        }
    }
    rows.push((base + row_start, base + raw.len()));
    if column >= width {
        let end = base + raw.len();
        rows.push((end, end));
    }
}

pub(crate) fn composer_cursor_row(rows: &[(usize, usize)], cursor: usize) -> usize {
    rows.partition_point(|(start, _)| *start <= cursor)
        .saturating_sub(1)
        .min(rows.len().saturating_sub(1))
}

pub(crate) fn composer_cursor_at(input: &str, cursor: usize, width: usize) -> (usize, usize) {
    let rows = composer_rows(input, width);
    composer_cursor_at_with_rows(input, cursor, width, &rows)
}

/// Cursor row/column from a precomputed row map, so callers that already
/// wrapped the composer do not re-segment the whole input.
pub(crate) fn composer_cursor_at_with_rows(
    input: &str,
    cursor: usize,
    width: usize,
    rows: &[(usize, usize)],
) -> (usize, usize) {
    let width = width.max(1);
    let row = composer_cursor_row(rows, cursor);
    let column = UnicodeWidthStr::width(&input[rows[row].0..cursor]);
    (row, column.min(width - 1))
}

/// Start of the grapheme cluster before `cursor`, so an emoji sequence or a
/// letter with combining marks moves and deletes as one character.
pub(crate) fn prev_boundary(input: &str, cursor: usize) -> usize {
    input[..cursor]
        .grapheme_indices(true)
        .next_back()
        .map(|(index, _)| index)
        .unwrap_or(0)
}

pub(crate) fn next_boundary(input: &str, cursor: usize) -> usize {
    input[cursor..]
        .graphemes(true)
        .next()
        .map(|cluster| cursor + cluster.len())
        .unwrap_or(input.len())
}

pub(crate) fn prev_word_boundary(input: &str, cursor: usize) -> usize {
    let mut end = cursor.min(input.len());
    while end > 0 {
        let ch = input[..end].chars().next_back().unwrap_or(' ');
        if ch.is_whitespace() {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    while end > 0 {
        let ch = input[..end].chars().next_back().unwrap_or(' ');
        if !ch.is_whitespace() {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    end
}

pub(crate) fn next_word_boundary(input: &str, cursor: usize) -> usize {
    let mut start = cursor.min(input.len());
    while start < input.len() {
        let ch = input[start..].chars().next().unwrap_or(' ');
        if ch.is_whitespace() {
            break;
        }
        start += ch.len_utf8();
    }
    while start < input.len() {
        let ch = input[start..].chars().next().unwrap_or(' ');
        if !ch.is_whitespace() {
            break;
        }
        start += ch.len_utf8();
    }
    start
}

pub(crate) fn cursor_line_bounds(input: &str, cursor: usize) -> (usize, usize) {
    let start = input[..cursor]
        .rfind('\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    let end = input[cursor..]
        .find('\n')
        .map(|index| cursor + index)
        .unwrap_or(input.len());
    (start, end)
}

pub(crate) fn cursor_vertical(input: &str, cursor: usize, width: usize, delta: isize) -> usize {
    let rows = composer_rows(input, width);
    let (row, column) = composer_cursor_at(input, cursor, width);
    let target = row as isize + delta;
    if target < 0 || target as usize >= rows.len() {
        return cursor;
    }
    let (start, end) = rows[target as usize];
    let mut byte = start;
    let mut used = 0;
    for (offset, cluster) in input[start..end].grapheme_indices(true) {
        let ch_width = UnicodeWidthStr::width(cluster);
        if used + ch_width > column {
            break;
        }
        used += ch_width;
        byte = start + offset + cluster.len();
    }
    byte
}

/// Rows of the composer to draw, with the prompt marker on the first one.
#[cfg(test)]
pub(crate) fn composer_lines(
    input: &str,
    width: usize,
    start: usize,
    visible: usize,
) -> Vec<Line<'static>> {
    composer_lines_with_placeholders(input, width, start, visible, &[])
}

pub(crate) fn composer_lines_with_placeholders(
    input: &str,
    width: usize,
    start: usize,
    visible: usize,
    placeholders: &[&str],
) -> Vec<Line<'static>> {
    let ranges = placeholder_ranges(input, placeholders);
    composer_rows(input, width)
        .iter()
        .skip(start)
        .take(visible)
        .enumerate()
        .map(|(offset, (from, to))| {
            let prefix = if start + offset == 0 { "› " } else { "  " };
            let mut spans = vec![Span::styled(prefix, theme::accent())];
            let mut cursor = *from;
            for &(start, end) in &ranges {
                if end <= *from || start >= *to {
                    continue;
                }
                let from = start.max(*from);
                let to = end.min(*to);
                if from > cursor {
                    spans.push(Span::raw(input[cursor..from].to_string()));
                }
                spans.push(Span::styled(
                    input[from..to].to_string(),
                    theme::accent_bright(),
                ));
                cursor = to;
            }
            if cursor < *to {
                spans.push(Span::raw(input[cursor..*to].to_string()));
            }
            Line::from(spans)
        })
        .collect()
}

pub(crate) fn composer_scroll_adjust(
    start: usize,
    total: usize,
    visible: usize,
    cursor_line: usize,
) -> usize {
    let max_start = total.saturating_sub(visible);
    let start = start.min(max_start);
    if cursor_line < start {
        cursor_line
    } else if cursor_line >= start + visible {
        (cursor_line + 1 - visible).min(max_start)
    } else {
        start
    }
}

#[cfg(test)]
pub(crate) fn composer_area_height(input: &str, width: usize, screen_height: u16) -> u16 {
    composer_area_height_with_attachments(input, width, screen_height, false)
}

#[cfg(test)]
pub(crate) fn composer_area_height_with_attachments(
    input: &str,
    width: usize,
    screen_height: u16,
    has_attachments: bool,
) -> u16 {
    let lines = composer_rows(input, width)
        .len()
        .min(COMPOSER_MAX_LINES)
        .saturating_add(usize::from(has_attachments));
    (lines as u16 + 2).min(screen_height.saturating_sub(2).max(3))
}

pub(crate) fn attachments_strip(attachments: &[AttachmentBlock]) -> Option<String> {
    if attachments.is_empty() {
        return None;
    }
    let mut out = String::from("attachments:");
    for (index, attachment) in attachments.iter().enumerate() {
        out.push_str(&format!(" [{}] {}", index + 1, attachment.card_label()));
        if index + 1 < attachments.len() {
            out.push_str("  ");
        }
    }
    Some(out)
}

pub(crate) fn strip_path_quotes(text: &str) -> &str {
    let text = text.trim();
    if text.len() >= 2 {
        let bytes = text.as_bytes();
        let first = bytes[0];
        let last = bytes[text.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return &text[1..text.len() - 1];
        }
    }
    text
}

pub(crate) fn expand_user_path(raw: &str) -> PathBuf {
    let raw = raw.trim().strip_prefix("file://").unwrap_or(raw.trim());
    let home = || {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
    };
    if raw == "~" {
        if let Some(home) = home() {
            return home;
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = home() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

pub(crate) fn pasted_path_candidate(text: &str) -> Option<PathBuf> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    let unquoted = strip_path_quotes(trimmed);
    let unescaped = unquoted.replace("\\ ", " ");
    for candidate in [unquoted, unescaped.as_str()] {
        let path = expand_user_path(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

pub(crate) fn padded_user_line(prefix: &str, content: &str, width: usize) -> String {
    let mut out = format!("{prefix}{content}");
    let pad = width.saturating_sub(UnicodeWidthStr::width(out.as_str()));
    if pad > 0 {
        out.push_str(&" ".repeat(pad));
    }
    out
}

#[cfg(test)]
pub(crate) fn user_message_lines(text: &str, width: usize) -> Vec<String> {
    user_message_lines_with_attachments(text, &[], width)
}

pub(crate) fn user_message_lines_with_attachments(
    text: &str,
    attachments: &[AttachmentBlock],
    width: usize,
) -> Vec<String> {
    let width = width.max(1);
    let inner = width.saturating_sub(2).max(1);
    let mut lines = Vec::new();
    let mut first = true;
    if !text.is_empty() {
        for line in wrap_text(text, inner) {
            let prefix = if first { "› " } else { "  " };
            first = false;
            lines.push(padded_user_line(prefix, &line, width));
        }
    }
    for (index, attachment) in attachments.iter().enumerate() {
        let card = attachment.card_line(index);
        for (offset, line) in wrap_text(&card, inner).into_iter().enumerate() {
            let prefix = if first && offset == 0 { "› " } else { "  " };
            first = false;
            lines.push(padded_user_line(prefix, &line, width));
        }
    }
    if lines.is_empty() {
        lines.push(padded_user_line("› ", "", width));
    }
    lines
}

pub(crate) fn pipe_to(program: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    child.wait().map(|status| status.success()).unwrap_or(false)
}

pub(crate) fn copy_to_clipboard(text: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        if pipe_to("pbcopy", &[], text) {
            return true;
        }
    }
    #[cfg(target_os = "linux")]
    {
        for (program, args) in [
            ("wl-copy", &[][..]),
            ("xclip", &["-selection", "clipboard"][..]),
            ("xsel", &["--clipboard", "--input"][..]),
        ] {
            if pipe_to(program, args, text) {
                return true;
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        if pipe_to("clip", &[], text) {
            return true;
        }
    }
    false
}

impl App {
    pub(crate) fn on_clipboard_outcome(&mut self, outcome: ClipboardOutcome) {
        match outcome {
            ClipboardOutcome::Image(Ok(normalized)) => {
                if let Err(error) = self.add_draft_attachment(normalized) {
                    self.push_attachment_error(error);
                }
            }
            ClipboardOutcome::Image(Err(error)) => {
                self.push_attachment_error(format!("image paste failed: {error}"));
            }
            ClipboardOutcome::Text(text) => {
                let text = normalize_paste(&text).into_owned();
                self.handle_pasted_text(&text);
            }
            ClipboardOutcome::Copied(Some(count)) => {
                self.show_toast(format!("copied {count} chars"));
            }
            ClipboardOutcome::Copied(None) => {
                self.show_toast("clipboard unavailable".to_string());
            }
            ClipboardOutcome::Empty => self.show_toast("clipboard has no image".to_string()),
            ClipboardOutcome::Failed(error) => {
                self.show_toast(format!("clipboard unavailable: {error}"));
            }
        }
        self.dirty = true;
    }

    pub(crate) fn add_draft_attachment(
        &mut self,
        normalized: tilde_media::NormalizedAttachment,
    ) -> Result<(), String> {
        let existing_total = self
            .draft_attachments
            .iter()
            .map(|attachment| attachment.data.len())
            .sum::<usize>();
        tilde_media::check_attachment_budget(
            self.draft_attachments.len(),
            existing_total,
            normalized.block.data.len(),
        )
        .map_err(|error| error.to_string())?;
        let label = normalized.block.card_label();
        self.draft_attachments.push(normalized.block);
        let mut message = format!("attached {label}");
        if !normalized.hints.is_empty() {
            message.push_str(&format!(" ({})", normalized.hints.join("; ")));
        }
        self.show_toast(message);
        self.dirty = true;
        Ok(())
    }

    pub(crate) fn load_attachment_into_draft(&mut self, path: &Path) -> Result<(), String> {
        let normalized =
            tilde_media::load_attachment_file(path).map_err(|error| error.to_string())?;
        self.add_draft_attachment(normalized)
    }

    /// Routes a pasted text: a path candidate is sniffed/decoded off the UI
    /// thread through the event loop (`pending_pastes`), everything else is
    /// inserted into the composer immediately.
    pub(crate) fn handle_pasted_text(&mut self, text: &str) {
        if pasted_path_candidate(text).is_some() {
            self.pending_pastes.push(text.to_string());
            return;
        }
        if should_collapse_paste(text) {
            self.insert_pasted_text(text);
        } else {
            self.insert_text(text);
        }
    }

    /// Applies the result of an off-thread paste attachment load.
    pub(crate) fn on_paste_outcome(&mut self, outcome: PasteOutcome) {
        match outcome {
            PasteOutcome::Attachment(Ok(normalized)) => {
                if let Err(error) = self.add_draft_attachment(normalized) {
                    self.push_attachment_error(error);
                }
            }
            PasteOutcome::Attachment(Err(error)) => {
                self.push_attachment_error(error);
            }
            PasteOutcome::Text(text) => {
                if should_collapse_paste(&text) {
                    self.insert_pasted_text(&text);
                } else {
                    self.insert_text(&text);
                }
            }
        }
        self.dirty = true;
    }

    pub(crate) fn take_paste_requests(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_pastes)
    }

    /// Synchronously resolves queued pastes. Used by tests and any caller
    /// without an event loop.
    #[cfg(test)]
    pub(crate) fn resolve_pending_pastes(&mut self) {
        let pending = self.take_paste_requests();
        for text in pending {
            let outcome = paste_attachment_outcome(text);
            self.on_paste_outcome(outcome);
        }
    }

    pub(crate) fn insert_pasted_text(&mut self, text: &str) {
        self.paste_seq += 1;
        let placeholder = paste_placeholder(self.paste_seq, text);
        self.pasted_texts.push(PastedText {
            placeholder: placeholder.clone(),
            text: text.to_string(),
        });
        self.snapshot_input();
        self.input.insert_str(self.cursor, &placeholder);
        self.cursor += placeholder.len();
        self.update_palette();
        self.dirty = true;
    }

    /// Replaces every visible paste placeholder with its full text. Placeholders
    /// whose backing text is gone stay literal instead of losing context.
    pub(crate) fn expand_pasted_texts(&self, text: &str) -> String {
        if self.pasted_texts.is_empty() {
            return text.to_string();
        }
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while !rest.is_empty() {
            let mut earliest: Option<(usize, &PastedText)> = None;
            for paste in &self.pasted_texts {
                if let Some(index) = rest.find(&paste.placeholder) {
                    if earliest.is_none_or(|(best, _)| index < best) {
                        earliest = Some((index, paste));
                    }
                }
            }
            let Some((index, paste)) = earliest else {
                out.push_str(rest);
                break;
            };
            out.push_str(&rest[..index]);
            out.push_str(&paste.text);
            rest = &rest[index + paste.placeholder.len()..];
        }
        out
    }

    pub(crate) fn paste_ranges(&self) -> Vec<(usize, usize)> {
        let placeholders: Vec<&str> = self
            .pasted_texts
            .iter()
            .map(|paste| paste.placeholder.as_str())
            .collect();
        placeholder_ranges(&self.input, &placeholders)
    }

    /// Keeps the cursor out of the middle of a paste placeholder so edits never
    /// split its token into unexpandable text.
    pub(crate) fn snap_out_of_paste(&self, cursor: usize, direction: isize) -> usize {
        for (start, end) in self.paste_ranges() {
            if cursor > start && cursor < end {
                if direction < 0 {
                    return start;
                }
                if direction > 0 {
                    return end;
                }
                return if cursor - start < end - cursor {
                    start
                } else {
                    end
                };
            }
        }
        cursor
    }

    pub(crate) fn clear_input(&mut self) {
        self.input.clear();
        self.cursor = 0;
        self.composer_scroll = 0;
        self.pasted_texts.clear();
        self.paste_seq = 0;
        self.undo.clear();
        self.input_history.reset();
        self.restored_follow_up = false;
    }

    /// Clears the composer draft but keeps the undo snapshot so Ctrl+Z can
    /// restore the text.
    pub(crate) fn clear_draft(&mut self) {
        if !self.input.is_empty() {
            self.snapshot_input();
            let draft = self.expand_pasted_texts(&self.input);
            self.input_history.record_draft(&draft);
        }
        self.input.clear();
        self.cursor = 0;
        self.composer_scroll = 0;
        self.draft_attachments.clear();
        self.palette = None;
        self.input_history.reset();
        self.restored_follow_up = false;
        self.dirty = true;
    }

    pub(crate) fn snapshot_input(&mut self) {
        const MAX_UNDO: usize = 200;
        let state = (self.input.clone(), self.cursor);
        if self.undo.last() == Some(&state) {
            return;
        }
        self.undo.push(state);
        if self.undo.len() > MAX_UNDO {
            self.undo.remove(0);
        }
    }

    pub(crate) fn undo(&mut self) {
        let Some((input, cursor)) = self.undo.pop() else {
            self.show_toast("nothing to undo".to_string());
            return;
        };
        self.input = input;
        self.cursor = cursor.min(self.input.len());
        self.composer_scroll = 0;
        self.update_palette();
        self.dirty = true;
    }

    pub(crate) fn insert_char(&mut self, ch: char) {
        self.cursor = self.snap_out_of_paste(self.cursor, 1);
        self.snapshot_input();
        self.input.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
        self.update_palette();
        self.dirty = true;
    }

    pub(crate) fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.cursor = self.snap_out_of_paste(self.cursor, 1);
        self.snapshot_input();
        self.input.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.update_palette();
        self.dirty = true;
    }

    pub(crate) fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    pub(crate) fn delete_backward(&mut self) {
        if self.input.is_empty() {
            if let Some(removed) = self.draft_attachments.pop() {
                self.show_toast(format!("removed {}", removed.card_label()));
                self.dirty = true;
            }
            return;
        }
        if self.cursor == 0 {
            return;
        }
        if let Some((start, end)) = self
            .paste_ranges()
            .into_iter()
            .find(|(start, end)| *start < self.cursor && self.cursor <= *end)
        {
            self.snapshot_input();
            self.input.replace_range(start..end, "");
            self.cursor = start;
            self.update_palette();
            self.dirty = true;
            return;
        }
        self.snapshot_input();
        let start = prev_boundary(&self.input, self.cursor);
        self.input.replace_range(start..self.cursor, "");
        self.cursor = start;
        self.update_palette();
        self.dirty = true;
    }

    pub(crate) fn delete_forward(&mut self) {
        if self.cursor == self.input.len() {
            return;
        }
        if let Some((start, end)) = self
            .paste_ranges()
            .into_iter()
            .find(|(start, end)| *start <= self.cursor && self.cursor < *end)
        {
            self.snapshot_input();
            self.input.replace_range(start..end, "");
            self.cursor = start;
            self.update_palette();
            self.dirty = true;
            return;
        }
        self.snapshot_input();
        let end = next_boundary(&self.input, self.cursor);
        self.input.replace_range(self.cursor..end, "");
        self.update_palette();
        self.dirty = true;
    }

    pub(crate) fn move_cursor_word(&mut self, direction: isize) {
        let next = if direction < 0 {
            prev_word_boundary(&self.input, self.cursor)
        } else {
            next_word_boundary(&self.input, self.cursor)
        };
        let next = self.snap_out_of_paste(next, direction);
        if next != self.cursor {
            self.cursor = next;
            self.update_palette();
            self.dirty = true;
        }
    }

    pub(crate) fn delete_word_backward(&mut self) {
        let start = prev_word_boundary(&self.input, self.cursor);
        self.kill_range(start, self.cursor);
    }

    pub(crate) fn delete_word_forward(&mut self) {
        let end = next_word_boundary(&self.input, self.cursor);
        self.kill_range(self.cursor, end);
    }

    pub(crate) fn kill_to_line_end(&mut self) {
        let (_, end) = cursor_line_bounds(&self.input, self.cursor);
        self.kill_range(self.cursor, end);
    }

    pub(crate) fn kill_to_line_start(&mut self) {
        let (start, _) = cursor_line_bounds(&self.input, self.cursor);
        self.kill_range(start, self.cursor);
    }

    pub(crate) fn kill_range(&mut self, start: usize, end: usize) {
        if start >= end || end > self.input.len() {
            return;
        }
        let mut start = start;
        let mut end = end;
        for (paste_start, paste_end) in self.paste_ranges() {
            if paste_start < end && paste_end > start {
                start = start.min(paste_start);
                end = end.max(paste_end);
            }
        }
        self.snapshot_input();
        let killed = self.input[start..end].to_string();
        self.input.replace_range(start..end, "");
        self.cursor = start;
        if !killed.is_empty() {
            self.kill_ring.push(killed);
            if self.kill_ring.len() > 20 {
                self.kill_ring.remove(0);
            }
        }
        self.update_palette();
        self.dirty = true;
    }

    pub(crate) fn yank(&mut self) {
        let Some(text) = self.kill_ring.last().cloned() else {
            self.show_toast("kill ring is empty".to_string());
            return;
        };
        self.cursor = self.snap_out_of_paste(self.cursor, 1);
        self.snapshot_input();
        self.input.insert_str(self.cursor, &text);
        self.cursor += text.len();
        self.update_palette();
        self.dirty = true;
    }

    pub(crate) fn move_cursor(&mut self, dx: isize, dy: isize) {
        let next = if dy == 0 {
            if dx < 0 {
                prev_boundary(&self.input, self.cursor)
            } else {
                next_boundary(&self.input, self.cursor)
            }
        } else {
            cursor_vertical(&self.input, self.cursor, self.composer_width(), dy)
        };
        let next = self.snap_out_of_paste(next, if dy == 0 { dx } else { 0 });
        if next != self.cursor {
            self.cursor = next;
            self.update_palette();
            self.dirty = true;
        }
    }

    pub(crate) fn move_cursor_home(&mut self) {
        let (start, _) = cursor_line_bounds(&self.input, self.cursor);
        self.cursor = start;
        self.update_palette();
        self.dirty = true;
    }

    pub(crate) fn move_cursor_end(&mut self) {
        let (_, end) = cursor_line_bounds(&self.input, self.cursor);
        self.cursor = end;
        self.update_palette();
        self.dirty = true;
    }

    /// Replaces the in-memory history with prompts loaded from `path`: Up/Down
    /// walks only `cwd`, Ctrl+R searches every workspace.
    pub(crate) fn load_input_history(&mut self, path: PathBuf, cwd: &Path) {
        self.input_history = InputHistory::load(path, cwd.to_path_buf());
    }

    pub(crate) fn recall_previous(&mut self) {
        if let Some((text, cursor)) = self.input_history.previous(&self.input, self.cursor) {
            self.replace_input(text, cursor);
        }
    }

    pub(crate) fn recall_next(&mut self) {
        if let Some((text, cursor)) = self.input_history.next() {
            self.replace_input(text, cursor);
        }
    }

    /// Sets the draft aside until the composer is empty again.
    pub(crate) fn stash_draft(&mut self) {
        if self.input.trim().is_empty() {
            return;
        }
        self.stashed_drafts.push(StashedDraft {
            input: std::mem::take(&mut self.input),
            cursor: self.cursor,
            pasted_texts: std::mem::take(&mut self.pasted_texts),
            paste_seq: self.paste_seq,
        });
    }

    /// Replaces the composer with a `/tasks send` prompt for `id`; the current
    /// draft comes back once that prompt is sent or erased.
    pub(crate) fn start_task_message(&mut self, id: u64) {
        let unused_prompt = self
            .input
            .strip_prefix("/tasks send ")
            .is_some_and(|rest| rest.trim().parse::<u64>().is_ok());
        if !unused_prompt {
            self.stash_draft();
        }
        let text = format!("/tasks send {id} ");
        let cursor = text.len();
        self.replace_input(text, cursor);
        self.palette = None;
    }

    pub(crate) fn restore_stashed_draft(&mut self) {
        if !self.input.is_empty() || self.palette.is_some() || self.history_search.is_some() {
            return;
        }
        if let Some(draft) = self.stashed_drafts.pop() {
            self.pasted_texts = draft.pasted_texts;
            // Keeps the next paste from reusing a restored placeholder.
            self.paste_seq = self.paste_seq.max(draft.paste_seq);
            self.replace_input(draft.input, draft.cursor);
        }
    }

    pub(crate) fn replace_input(&mut self, text: String, cursor: usize) {
        self.input = text;
        self.cursor = cursor.min(self.input.len());
        self.composer_scroll = 0;
        self.update_palette();
        self.dirty = true;
    }

    pub(crate) fn start_history_search(&mut self) {
        if self.input_history.is_empty() {
            return;
        }
        self.palette = None;
        self.history_search = Some(HistorySearch {
            query: String::new(),
            index: None,
            original_input: self.input.clone(),
            original_cursor: self.cursor,
        });
        self.run_history_search(true);
    }

    pub(crate) fn handle_history_search(&mut self, event: &Event) -> bool {
        let Event::Key(key) = event else {
            return false;
        };
        if key.kind != KeyEventKind::Press {
            return true;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('r') => {
                    self.run_history_search(false);
                    return true;
                }
                KeyCode::Char('c') => {
                    self.cancel_history_search();
                    return true;
                }
                _ => {
                    self.accept_history_search();
                    return false;
                }
            }
        }
        match key.code {
            KeyCode::Esc => {
                self.cancel_history_search();
                true
            }
            KeyCode::Enter => {
                self.accept_history_search();
                true
            }
            KeyCode::Backspace => {
                let changed = self
                    .history_search
                    .as_mut()
                    .map(|search| search.query.pop().is_some())
                    .unwrap_or(false);
                if changed {
                    self.run_history_search(true);
                }
                true
            }
            KeyCode::Char(ch) => {
                if let Some(search) = self.history_search.as_mut() {
                    search.query.push(ch);
                }
                self.run_history_search(true);
                true
            }
            _ => {
                self.accept_history_search();
                false
            }
        }
    }

    pub(crate) fn run_history_search(&mut self, reset: bool) {
        let Some(search) = self.history_search.as_ref() else {
            return;
        };
        let query = search.query.clone();
        let before = if reset { None } else { search.index };
        match self.input_history.reverse_search(&query, before) {
            Some((index, entry)) => {
                if let Some(search) = self.history_search.as_mut() {
                    search.index = Some(index);
                }
                self.input = entry;
                self.cursor = self.input.len();
                self.composer_scroll = 0;
                self.palette = None;
                self.dirty = true;
            }
            None if reset => {
                let (original, cursor) = self
                    .history_search
                    .as_ref()
                    .map(|search| (search.original_input.clone(), search.original_cursor))
                    .unwrap_or_default();
                if let Some(search) = self.history_search.as_mut() {
                    search.index = None;
                }
                self.input = original;
                self.cursor = cursor.min(self.input.len());
                self.composer_scroll = 0;
                self.palette = None;
                self.dirty = true;
            }
            None => {}
        }
    }

    pub(crate) fn accept_history_search(&mut self) {
        if self.history_search.take().is_some() {
            self.input_history.reset();
            self.dirty = true;
        }
    }

    pub(crate) fn cancel_history_search(&mut self) {
        if let Some(search) = self.history_search.take() {
            self.input = search.original_input;
            self.cursor = search.original_cursor.min(self.input.len());
            self.composer_scroll = 0;
            self.palette = None;
            self.input_history.reset();
            self.dirty = true;
        }
    }

    pub(crate) fn ensure_blank(&mut self) {
        let last_blank = match self.pending.last() {
            Some(cell) => Some(cell_ends_blank(cell)),
            None => self.last_committed_blank,
        };
        if last_blank == Some(false) {
            self.pending.push(TranscriptCell::Blank);
        }
    }

    pub(crate) fn submit(&mut self) {
        self.submit_with(false);
    }

    pub(crate) fn submit_follow_up(&mut self) {
        self.submit_with(true);
    }

    pub(crate) fn next_submission_id(&mut self) -> u64 {
        self.pending_input_seq = self.pending_input_seq.wrapping_add(1);
        if self.pending_input_seq == 0 {
            self.pending_input_seq = 1;
        }
        self.pending_input_seq
    }

    pub(crate) fn interrupt_for_pending(&mut self) {
        if !self.active || self.pending_inputs.is_empty() {
            return;
        }
        self.quit_armed = false;
        self.handle.abort();
        self.state = "aborting";
        self.show_toast("interrupting \u{b7} sending queued input".to_string());
        self.dirty = true;
    }

    pub(crate) fn dequeue_last_pending(&mut self) {
        let Some(last) = self.pending_inputs.back() else {
            self.show_toast("no queued messages to restore".to_string());
            return;
        };
        self.handle.dequeue(last.submission_id);
    }

    pub(crate) fn startcode_prompt(&mut self, prompt: String) {
        self.handle.prompt(prompt);
        self.message_count = self.message_count.saturating_add(1);
        if !self.active {
            self.active = true;
            self.started_at = Some(Instant::now());
            self.state = "starting";
        }
        self.dirty = true;
    }

    pub(crate) fn submit_with(&mut self, follow_up: bool) {
        let typed = self.input.trim().to_string();
        if typed.is_empty() && self.draft_attachments.is_empty() {
            if self.active && !self.pending_inputs.is_empty() {
                self.interrupt_for_pending();
            }
            return;
        }
        if typed.starts_with('/') {
            let command = self.expand_pasted_texts(&typed);
            self.run_command(&command);
            return;
        }
        if let Some(command) = typed.strip_prefix('!') {
            let command = self.expand_pasted_texts(command);
            self.run_shell(&command);
            return;
        }
        if let Some(attachment) = self.draft_attachments.iter().find(|attachment| {
            tilde_core::supports_modality(&self.provider, &self.model, attachment.modality())
                == Some(false)
        }) {
            self.push_attachment_error(format!(
                "{} does not accept {} input; switch with /models",
                self.model,
                attachment.modality().label()
            ));
            return;
        }
        let text = self.expand_pasted_texts(&typed).trim().to_string();
        if text.is_empty() && self.draft_attachments.is_empty() {
            return;
        }
        self.input_history.record(&text);
        let effective_follow_up = follow_up || self.restored_follow_up;
        self.clear_input();
        let attachments = std::mem::take(&mut self.draft_attachments);
        self.transcript_scroll.reset();
        self.scroll_unseen = false;
        let submission_id = self.next_submission_id();
        let mut prompt = UserPrompt::with_attachments(text.clone(), attachments);
        prompt.submission_id = Some(submission_id);
        let attachment_count = prompt.attachments.len();
        let was_active = self.active;
        if was_active {
            let kind = if effective_follow_up {
                PendingInputKind::FollowUp
            } else {
                PendingInputKind::Steer
            };
            self.pending_inputs.push_back(PendingInput {
                submission_id,
                kind,
                text,
                attachment_count,
            });
            if kind == PendingInputKind::Steer {
                self.handle.steer(prompt);
                self.show_toast("steering current run".to_string());
            } else {
                self.handle.prompt(prompt);
                self.show_toast("queued follow-up".to_string());
            }
        } else {
            self.handle.prompt(prompt);
        }
        self.message_count = self.message_count.saturating_add(1);
        if !self.active {
            self.active = true;
            self.started_at = Some(Instant::now());
            self.state = "starting";
        }
        self.dirty = true;
    }
}

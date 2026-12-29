use unicode_width::UnicodeWidthChar;

pub const TAB_WIDTH: usize = 8;

fn is_regional_indicator(ch: char) -> bool {
    matches!(ch, '\u{1f1e6}'..='\u{1f1ff}')
}

fn is_emoji_modifier(ch: char) -> bool {
    matches!(ch, '\u{1f3fb}'..='\u{1f3ff}')
}

fn is_zwj(ch: char) -> bool {
    ch == '\u{200d}'
}

/// Grapheme-extend code points relevant to terminal clusters: combining marks,
/// variation selectors, keycaps, joiners and emoji modifiers.
fn is_grapheme_extend(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036f}'
            | '\u{0483}'..='\u{0489}'
            | '\u{0591}'..='\u{05bd}'
            | '\u{0610}'..='\u{061a}'
            | '\u{064b}'..='\u{065f}'
            | '\u{0670}'
            | '\u{06d6}'..='\u{06ed}'
            | '\u{0900}'..='\u{0902}'
            | '\u{093a}'
            | '\u{093c}'
            | '\u{0941}'..='\u{0948}'
            | '\u{094d}'
            | '\u{0951}'..='\u{0957}'
            | '\u{0962}'..='\u{0963}'
            | '\u{1ab0}'..='\u{1aff}'
            | '\u{1dc0}'..='\u{1dff}'
            | '\u{200c}'..='\u{200d}'
            | '\u{20d0}'..='\u{20f0}'
            | '\u{2cef}'..='\u{2cf1}'
            | '\u{302a}'..='\u{302f}'
            | '\u{3099}'..='\u{309a}'
            | '\u{a66f}'..='\u{a672}'
            | '\u{a674}'..='\u{a67d}'
            | '\u{a69e}'..='\u{a69f}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{fe20}'..='\u{fe2f}'
            | '\u{1d167}'..='\u{1d169}'
            | '\u{1d17b}'..='\u{1d182}'
            | '\u{1d185}'..='\u{1d18b}'
            | '\u{1d1aa}'..='\u{1d1ad}'
            | '\u{e0100}'..='\u{e01ef}'
    ) || is_emoji_modifier(ch)
}

/// Splits text into extended grapheme clusters: base characters stay with
/// combining marks, variation selectors, emoji modifiers and ZWJ sequences,
/// and regional indicator pairs stay together.
fn grapheme_slices(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut prev_zwj = false;
    let mut regional_run = 0usize;
    for (index, ch) in text.char_indices() {
        if let Some(cluster_start) = start {
            let join = prev_zwj
                || is_grapheme_extend(ch)
                || is_zwj(ch)
                || (is_regional_indicator(ch) && regional_run % 2 == 1);
            if !join {
                out.push(&text[cluster_start..index]);
                start = Some(index);
                regional_run = 0;
            }
        } else {
            start = Some(index);
        }
        if is_regional_indicator(ch) {
            regional_run += 1;
        } else {
            regional_run = 0;
        }
        prev_zwj = is_zwj(ch);
    }
    if let Some(cluster_start) = start {
        out.push(&text[cluster_start..]);
    }
    out
}

/// A single display cell: one grapheme cluster (or one expanded space from a
/// tab) together with its terminal column width.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayCell {
    pub text: String,
    pub width: usize,
    pub whitespace: bool,
}

/// Width of one grapheme cluster in terminal columns.
///
/// Emoji presentation sequences, ZWJ sequences, modifiers, flags and keycaps
/// occupy one double-width cell as rendered by terminals instead of summing
/// the widths of their component scalar values.
pub fn grapheme_width(grapheme: &str) -> usize {
    let mut width = 0usize;
    let mut emoji_sequence = false;
    for ch in grapheme.chars() {
        match ch {
            '\u{200d}' | '\u{fe0f}' | '\u{20e3}' => emoji_sequence = true,
            '\u{1f1e6}'..='\u{1f1ff}' => emoji_sequence = true,
            '\u{1f3fb}'..='\u{1f3ff}' => emoji_sequence = true,
            _ => {}
        }
        width += UnicodeWidthChar::width(ch).unwrap_or(0);
    }
    if emoji_sequence {
        2
    } else {
        width
    }
}

/// Splits text into grapheme display cells and projects tabs to the next
/// eight-column stop. `start_column` is the column where the text begins in
/// its display row.
pub fn display_cells(text: &str, start_column: usize) -> Vec<DisplayCell> {
    let mut cells = Vec::new();
    let mut column = start_column;
    for grapheme in grapheme_slices(text) {
        if grapheme == "\t" {
            let width = TAB_WIDTH - (column % TAB_WIDTH);
            for _ in 0..width {
                cells.push(DisplayCell {
                    text: " ".to_string(),
                    width: 1,
                    whitespace: true,
                });
            }
            column += width;
        } else {
            let width = grapheme_width(grapheme);
            let whitespace = grapheme.chars().all(char::is_whitespace);
            cells.push(DisplayCell {
                text: grapheme.to_string(),
                width,
                whitespace,
            });
            column += width;
        }
    }
    cells
}

/// Display width of `text` when it starts in column `start_column`.
///
/// Walks graphemes directly instead of materializing `DisplayCell`s: every
/// span of every visible line is measured per frame, and allocating a `String`
/// per grapheme was the dominant per-frame allocation.
pub fn display_width_from(text: &str, start_column: usize) -> usize {
    let mut column = start_column;
    for grapheme in grapheme_slices(text) {
        if grapheme == "\t" {
            column += TAB_WIDTH - (column % TAB_WIDTH);
        } else {
            column += grapheme_width(grapheme);
        }
    }
    column - start_column
}

/// Display width of `text` starting at column zero, with tabs projected.
pub fn display_width(text: &str) -> usize {
    display_width_from(text, 0)
}

/// Word-wraps prose to `width` display columns. Explicit newlines and blank
/// lines are preserved; whitespace runs collapse to a single space and leading
/// or trailing whitespace on a line is dropped. Long words are hard-split only
/// at grapheme boundaries.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let width = width.max(1);
    let mut out = Vec::new();

    for raw in text.split('\n') {
        let cells = display_cells(raw, 0);
        let mut line = String::new();
        let mut line_width = 0usize;
        let mut index = 0usize;

        while index < cells.len() {
            while index < cells.len() && cells[index].whitespace {
                index += 1;
            }
            if index >= cells.len() {
                break;
            }
            let start = index;
            while index < cells.len() && !cells[index].whitespace {
                index += 1;
            }
            let word = &cells[start..index];
            let word_width: usize = word.iter().map(|cell| cell.width).sum();

            if line_width > 0 && line_width + 1 + word_width > width {
                out.push(std::mem::take(&mut line));
                line_width = 0;
            }

            if word_width > width {
                if !line.is_empty() {
                    out.push(std::mem::take(&mut line));
                    line_width = 0;
                }
                for cell in word {
                    if line_width > 0 && line_width + cell.width > width {
                        out.push(std::mem::take(&mut line));
                        line_width = 0;
                    }
                    line.push_str(&cell.text);
                    line_width += cell.width;
                }
            } else {
                if line_width > 0 {
                    line.push(' ');
                    line_width += 1;
                }
                for cell in word {
                    line.push_str(&cell.text);
                    line_width += cell.width;
                }
            }
        }

        if !line.is_empty() {
            out.push(line);
        } else {
            // Preserve explicit blank lines, including whitespace-only ones.
            out.push(String::new());
        }
    }

    out
}

/// Hard-wraps preformatted text to `width` display columns. Leading and
/// internal whitespace is preserved, blank lines remain blank, tabs are
/// projected to eight-column stops, and splitting happens only between
/// grapheme clusters.
pub fn wrap_preformatted(text: &str, width: usize) -> Vec<String> {
    wrap_preformatted_from(text, width, 0)
}

/// Like [`wrap_preformatted`], for text that begins in column `start_column`
/// of its display row (for example after a code-block prefix).
pub fn wrap_preformatted_from(text: &str, width: usize, start_column: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();

    for raw in text.split('\n') {
        let mut line = String::new();
        let mut used = 0usize;
        for grapheme in grapheme_slices(raw) {
            let mut cell_width = if grapheme == "\t" {
                TAB_WIDTH - ((start_column + used) % TAB_WIDTH)
            } else {
                grapheme_width(grapheme)
            };
            if used > 0 && used + cell_width > width {
                out.push(std::mem::take(&mut line));
                used = 0;
                if grapheme == "\t" {
                    cell_width = TAB_WIDTH - (start_column % TAB_WIDTH);
                }
            }
            if grapheme == "\t" {
                line.push_str(&" ".repeat(cell_width));
            } else {
                line.push_str(grapheme);
            }
            used += cell_width;
        }
        out.push(line);
    }

    out
}

/// Clips `text` to at most `width` display columns, appending an ellipsis when
/// rows do not fit. Tabs are projected and combining marks stay attached to
/// their base grapheme.
pub fn clip_line(text: &str, width: usize) -> String {
    clip_line_from(text, width, 0)
}

/// Like [`clip_line`], for text that begins in column `start_column` of its
/// display row.
pub fn clip_line_from(text: &str, width: usize, start_column: usize) -> String {
    let width = width.max(1);
    let cells = display_cells(text, start_column);
    let total: usize = cells.iter().map(|cell| cell.width).sum();
    if total <= width {
        return cells.into_iter().map(|cell| cell.text).collect();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let limit = width.saturating_sub(1);
    for cell in cells {
        if used + cell.width > limit {
            break;
        }
        out.push_str(&cell.text);
        used += cell.width;
    }
    out.push('…');
    out
}

/// Extracts the cells intersecting display columns `[start, end)`.
pub fn slice_cells(line: &str, start: usize, end: usize) -> String {
    let mut column = 0usize;
    let mut out = String::new();
    for cell in display_cells(line, 0) {
        if cell.width == 0 {
            continue;
        }
        if column >= start && column < end {
            out.push_str(&cell.text);
        }
        column = column.saturating_add(cell.width);
        if column >= end {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_words() {
        assert_eq!(
            wrap_text("one two three four", 8),
            vec!["one two", "three", "four"]
        );
    }

    #[test]
    fn preserves_explicit_newlines() {
        assert_eq!(wrap_text("a\n\nb", 10), vec!["a", "", "b"]);
        assert_eq!(wrap_text("a\n \nb", 10), vec!["a", "", "b"]);
    }

    #[test]
    fn hard_splits_long_words() {
        assert_eq!(wrap_text("abcdefgh", 3), vec!["abc", "def", "gh"]);
    }

    #[test]
    fn measures_cjk_width() {
        assert_eq!(wrap_text("ab 漢字", 6), vec!["ab", "漢字"]);
    }

    #[test]
    fn projects_tabs_to_eight_column_stops() {
        assert_eq!(wrap_preformatted("\tx", 20), vec!["        x"]);
        assert_eq!(wrap_preformatted("abcde\tx", 20), vec!["abcde   x"]);
        assert_eq!(display_width("\tx"), 9);
        assert_eq!(display_width("abcde\tx"), 9);
    }

    #[test]
    fn keeps_combining_marks_with_their_base_on_copy() {
        assert_eq!(slice_cells("e\u{301}x", 0, 1), "e\u{301}");
        assert_eq!(slice_cells("e\u{301}x", 0, 2), "e\u{301}x");
        assert_eq!(clip_line("e\u{301}xy", 2), "e\u{301}…");
    }

    #[test]
    fn keeps_emoji_zwj_clusters_whole() {
        let family = "👨‍👩‍👧‍👦";
        assert_eq!(grapheme_width(family), 2);
        assert_eq!(
            wrap_preformatted(&format!("{family}x"), 2),
            vec![family, "x"]
        );
        assert_eq!(slice_cells(&format!("{family}x"), 0, 2), family);
    }

    #[test]
    fn preformatted_preserves_indentation_and_blank_lines() {
        assert_eq!(
            wrap_preformatted("  indented  line\n \nnext", 40),
            vec!["  indented  line", " ", "next"]
        );
    }
}

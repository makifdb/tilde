//! Model-visible tool output budgeting.
//!
//! One approximate token budget (4 bytes per token, matching the rest of the
//! agent's cheap estimates) plus a line backstop bounds every tool result.
//! Oversized bodies keep their head and tail with an omitted-count marker in
//! the middle; trailers and `blob://` handles are appended by the agent after
//! the body so they are never cut.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::message::Message;

/// Bytes per token used by the cheap estimate across the agent.
pub const TOOL_OUTPUT_BYTES_PER_TOKEN: usize = 4;
/// Default approximate token budget for one model-visible tool result.
pub const DEFAULT_TOOL_OUTPUT_TOKENS: usize = 12_000;
/// Line backstop for one tool result.
pub const MAX_TOOL_OUTPUT_LINES: usize = 2000;
/// Prefix of the middle marker written when a tool body is truncated.
pub const TRUNCATION_MARKER: &str = "[tool output truncated:";
/// Prefix of the read paging trailer written when a page is incomplete.
pub const PAGING_MARKER: &str = "[showing lines ";
/// Prefix of the trailing handle written when a full tool body is spilled.
pub const FULL_OUTPUT_MARKER: &str = "[full output: blob://";
/// Limit notices that themselves indicate the tool dropped results.
pub const LIMIT_MARKERS: &[&str] = &[
    "[100 match limit reached]",
    "[1000 result limit reached]",
    "[symbol limit reached:",
];

/// Approximate tokens for a byte count using the shared 4-bytes-per-token rule.
pub fn bytes_to_tokens(bytes: u64) -> u64 {
    bytes.div_ceil(TOOL_OUTPUT_BYTES_PER_TOKEN as u64)
}

/// Model-visible tool output totals grouped by tool name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolUsageStat {
    pub calls: u64,
    pub bytes: u64,
    pub truncated: u64,
    pub spilled: u64,
}

impl ToolUsageStat {
    pub fn tokens(&self) -> u64 {
        bytes_to_tokens(self.bytes)
    }

    /// Records one final tool result content as sent to the model.
    pub fn record(&mut self, content: &str) {
        self.calls = self.calls.saturating_add(1);
        self.bytes = self.bytes.saturating_add(content.len() as u64);
        if content.contains(TRUNCATION_MARKER)
            || content.contains(PAGING_MARKER)
            || LIMIT_MARKERS.iter().any(|marker| content.contains(marker))
        {
            self.truncated = self.truncated.saturating_add(1);
        }
        if content.contains(FULL_OUTPUT_MARKER) {
            self.spilled = self.spilled.saturating_add(1);
        }
    }
}

/// Estimates current-transcript tool output usage per tool name.
pub fn tool_output_usage(messages: &[Message]) -> BTreeMap<String, ToolUsageStat> {
    let names: HashMap<&str, &str> = messages
        .iter()
        .flat_map(|message| message.tool_calls())
        .map(|call| (call.id.as_ref(), call.name.as_ref()))
        .collect();
    let mut stats: BTreeMap<String, ToolUsageStat> = BTreeMap::new();
    for result in messages.iter().flat_map(|message| message.tool_results()) {
        let name = names
            .get(result.call_id.as_ref())
            .copied()
            .unwrap_or("unknown");
        stats
            .entry(name.to_string())
            .or_default()
            .record(&result.content);
    }
    stats
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputBudget {
    pub tokens: usize,
    pub lines: usize,
}

impl OutputBudget {
    pub fn from_tokens(tokens: usize) -> Self {
        Self {
            tokens: tokens.max(1),
            lines: MAX_TOOL_OUTPUT_LINES,
        }
    }

    pub fn bytes(&self) -> usize {
        self.tokens
            .saturating_mul(TOOL_OUTPUT_BYTES_PER_TOKEN)
            .max(1)
    }
}

impl Default for OutputBudget {
    fn default() -> Self {
        Self::from_tokens(DEFAULT_TOOL_OUTPUT_TOKENS)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FittedBody {
    pub body: String,
    pub truncated: bool,
    pub omitted_bytes: usize,
    pub omitted_lines: usize,
}

impl FittedBody {
    pub fn truncation_marker(&self) -> Option<String> {
        self.truncated
            .then(|| marker(self.omitted_bytes, self.omitted_lines))
    }
}

fn marker(omitted_bytes: usize, omitted_lines: usize) -> String {
    if omitted_lines > 0 {
        format!("{TRUNCATION_MARKER} {omitted_bytes} bytes / {omitted_lines} lines omitted]")
    } else {
        format!("{TRUNCATION_MARKER} {omitted_bytes} bytes omitted]")
    }
}

/// Fits `content` into `budget` bytes and lines, keeping a head and a tail on
/// line boundaries with an omitted-count marker between them. The marker is
/// placed after the retained head so the byte/line budget covers only the
/// retained content, never the marker itself.
pub fn fit_tool_body(content: &str, budget: OutputBudget) -> FittedBody {
    if content.is_empty() {
        return FittedBody {
            body: String::new(),
            truncated: false,
            omitted_bytes: 0,
            omitted_lines: 0,
        };
    }
    let max_bytes = budget.bytes();
    let max_lines = budget.lines.max(1);
    let total_lines = content.lines().count();
    if content.len() <= max_bytes && total_lines <= max_lines {
        return FittedBody {
            body: content.to_string(),
            truncated: false,
            omitted_bytes: 0,
            omitted_lines: 0,
        };
    }

    let head_line_quota = max_lines.div_ceil(2);
    let tail_line_quota = max_lines - head_line_quota;
    let head_byte_quota = max_bytes / 2;
    let tail_byte_quota = max_bytes - head_byte_quota;

    let mut head = String::new();
    let mut head_lines = 0usize;
    let mut head_done = false;
    let mut tail_chunks: VecDeque<&str> = VecDeque::new();

    for chunk in content.split_inclusive('\n') {
        if !head_done && head_lines < head_line_quota {
            let remaining = head_byte_quota.saturating_sub(head.len());
            if chunk.len() <= remaining {
                head.push_str(chunk);
                head_lines += 1;
            } else {
                if remaining > 0 {
                    let mut end = remaining.min(chunk.len());
                    while end > 0 && !chunk.is_char_boundary(end) {
                        end -= 1;
                    }
                    if end > 0 {
                        head.push_str(&chunk[..end]);
                        head_lines += 1;
                    }
                }
                head_done = true;
            }
        } else {
            head_done = true;
        }
        if tail_line_quota > 0 {
            tail_chunks.push_back(chunk);
            if tail_chunks.len() > tail_line_quota {
                tail_chunks.pop_front();
            }
        }
    }

    let mut tail_parts: Vec<&str> = Vec::new();
    let mut tail_bytes = 0usize;
    let mut tail_lines = 0usize;
    for chunk in tail_chunks.iter().rev() {
        let remaining = tail_byte_quota.saturating_sub(tail_bytes);
        if remaining == 0 {
            break;
        }
        if chunk.len() <= remaining {
            tail_parts.push(chunk);
            tail_bytes += chunk.len();
            tail_lines += 1;
        } else if tail_parts.is_empty() {
            let mut start = chunk.len().saturating_sub(remaining);
            while start < chunk.len() && !chunk.is_char_boundary(start) {
                start += 1;
            }
            if start < chunk.len() {
                tail_parts.push(&chunk[start..]);
                tail_bytes += chunk.len() - start;
                tail_lines += 1;
            }
            break;
        } else {
            break;
        }
    }
    tail_parts.reverse();
    let mut tail = String::with_capacity(tail_bytes);
    for part in tail_parts {
        tail.push_str(part);
    }

    let omitted_bytes = content.len().saturating_sub(head.len() + tail.len());
    let omitted_lines = total_lines.saturating_sub(head_lines + tail_lines);
    let marker = marker(omitted_bytes, omitted_lines);

    let mut body = String::with_capacity(head.len() + marker.len() + tail.len() + 2);
    body.push_str(&head);
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(&marker);
    if !tail.is_empty() {
        if !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&tail);
    }

    FittedBody {
        body,
        truncated: true,
        omitted_bytes,
        omitted_lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_untouched() {
        let fitted = fit_tool_body("hello\nworld", OutputBudget::from_tokens(100));
        assert!(!fitted.truncated);
        assert_eq!(fitted.body, "hello\nworld");
        assert_eq!(fitted.truncation_marker(), None);
    }

    #[test]
    fn byte_overflow_keeps_head_and_tail_with_marker() {
        let lines: Vec<String> = (0..200)
            .map(|index| format!("line {index:03} {}", "x".repeat(30)))
            .collect();
        let content = lines.join("\n");
        let budget = OutputBudget {
            tokens: 64, // 256 bytes
            lines: 2000,
        };
        let fitted = fit_tool_body(&content, budget);
        assert!(fitted.truncated);
        assert!(fitted.body.contains("line 000"), "{}", fitted.body);
        assert!(fitted.body.contains("line 199"), "{}", fitted.body);
        assert!(
            fitted.body.contains("[tool output truncated:"),
            "{}",
            fitted.body
        );
        assert!(fitted.body.contains("bytes"), "{}", fitted.body);
        assert!(fitted.omitted_bytes > 0);
        // Marker is excluded from the byte budget: head + tail fit it.
        let marker = fitted.truncation_marker().unwrap();
        let retained = fitted.body.len() - marker.len() - 2;
        assert!(retained <= budget.bytes(), "retained {retained}");
    }

    #[test]
    fn line_overflow_respects_line_budget() {
        let content: String = (0..2500).map(|index| format!("{index}\n")).collect();
        let budget = OutputBudget {
            tokens: 12_000,
            lines: 2000,
        };
        let fitted = fit_tool_body(&content, budget);
        assert!(fitted.truncated);
        assert!(fitted.omitted_lines >= 500, "{}", fitted.omitted_lines);
        assert!(fitted.body.contains("lines omitted"), "{}", fitted.body);
        assert!(
            fitted.body.lines().count() <= 2002,
            "{}",
            fitted.body.lines().count()
        );
    }

    #[test]
    fn wide_line_keeps_both_ends_and_utf8_boundaries() {
        let content = format!("{}é{}", "a".repeat(5000), "b".repeat(5000));
        let budget = OutputBudget {
            tokens: 256, // 1024 bytes
            lines: 2000,
        };
        let fitted = fit_tool_body(&content, budget);
        assert!(fitted.truncated);
        assert!(fitted.body.starts_with("aaaa"), "{}", fitted.body.len());
        assert!(fitted.body.ends_with("bbbb"), "{}", fitted.body.len());
        assert!(fitted.body.contains("bytes omitted"), "{}", fitted.body);
    }

    #[test]
    fn tool_usage_stats_group_by_call_name_and_detect_markers() {
        use crate::message::{ContentBlock, ToolCall, ToolResult};
        use std::sync::Arc;

        let assistant = Message::assistant_blocks(
            vec![
                ContentBlock::ToolCall(ToolCall {
                    id: Arc::from("c1"),
                    name: Arc::from("bash"),
                    arguments: Arc::from("{}"),
                }),
                ContentBlock::ToolCall(ToolCall {
                    id: Arc::from("c2"),
                    name: Arc::from("read"),
                    arguments: Arc::from("{}"),
                }),
                ContentBlock::ToolCall(ToolCall {
                    id: Arc::from("c3"),
                    name: Arc::from("bash"),
                    arguments: Arc::from("{}"),
                }),
            ],
            Default::default(),
            crate::message::StopReason::Stop,
        );
        let bash_truncated = format!("head{TRUNCATION_MARKER} 10 bytes omitted]tail");
        let read_paged = format!("body\nPAGING{PAGING_MARKER}1-2 of 3]");
        let orphan_spilled = format!("abcd\n{FULL_OUTPUT_MARKER}spill]");
        let messages = vec![
            assistant,
            Message::tool(ToolResult {
                call_id: Arc::from("c1"),
                content: bash_truncated.clone(),
                is_error: false,
                usage: None,
                attachments: Vec::new(),
            }),
            Message::tool(ToolResult {
                call_id: Arc::from("c2"),
                content: read_paged.clone(),
                is_error: false,
                usage: None,
                attachments: Vec::new(),
            }),
            Message::tool(ToolResult {
                call_id: Arc::from("c3"),
                content: "0123456789".to_string(),
                is_error: false,
                usage: None,
                attachments: Vec::new(),
            }),
            Message::tool(ToolResult {
                call_id: Arc::from("orphan"),
                content: orphan_spilled.clone(),
                is_error: false,
                usage: None,
                attachments: Vec::new(),
            }),
        ];
        let stats = tool_output_usage(&messages);
        let bash = &stats["bash"];
        assert_eq!(bash.calls, 2);
        assert_eq!(bash.truncated, 1);
        assert_eq!(bash.spilled, 0);
        assert_eq!(bash.bytes, bash_truncated.len() as u64 + 10);
        assert_eq!(bash.tokens(), bytes_to_tokens(bash.bytes));
        let read = &stats["read"];
        assert_eq!(read.calls, 1);
        assert_eq!(read.truncated, 1);
        assert_eq!(read.spilled, 0);
        let unknown = &stats["unknown"];
        assert_eq!(unknown.calls, 1);
        assert_eq!(unknown.bytes, orphan_spilled.len() as u64);
        assert_eq!(unknown.spilled, 1);
        assert_eq!(bytes_to_tokens(5), 2);
    }

    #[test]
    fn omitted_counts_are_reported_exactly() {
        let content = format!("header\n{}footer\n", "middle\n".repeat(200));
        let budget = OutputBudget {
            tokens: 64,
            lines: 2000,
        };
        let fitted = fit_tool_body(&content, budget);
        assert!(fitted.truncated);
        assert!(fitted.omitted_bytes > 0 || fitted.omitted_lines > 0);
        let marker = fitted.truncation_marker().expect("marker");
        assert!(fitted.body.contains(&marker), "{}", fitted.body);
    }
}

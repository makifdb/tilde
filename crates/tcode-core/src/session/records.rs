//! JSONL record types and the in-memory scan they produce.

use super::*;

/// Serializes one session record as a newline-terminated buffer so an append
/// can be issued as a single write.
pub(super) fn encode_record<T: Serialize>(record: &T) -> std::io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(record)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(super) fn write_record<W: std::io::Write>(
    file: &mut W,
    record: &impl Serialize,
) -> std::io::Result<()> {
    let bytes = encode_record(record)?;
    file.write_all(&bytes)?;
    file.flush()
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum SessionRecord {
    Meta {
        version: u32,
        created_at: u64,
    },
    Message {
        id: u64,
        parent: Option<u64>,
        message: Message,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ts_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    Leaf {
        #[serde(default)]
        id: Option<u64>,
    },
    Title {
        title: String,
    },
    ToolSet {
        added: Vec<String>,
        removed: Vec<String>,
    },
    Model {
        model: String,
    },
    Variant {
        variant: Option<String>,
    },
    /// Pinned system-prompt sections reused as the provider cache prefix.
    /// `None` clears the pin (after compaction).
    PromptBaseline {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sections: Option<PromptSections>,
    },
    /// Latest prompt sections already delivered to the model; resume compares
    /// current sections against this to avoid duplicating prompt updates.
    PromptSent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sections: Option<PromptSections>,
    },
    SubagentUsage {
        usage: Usage,
    },
    /// Cumulative usage increment appended alongside the entry that incurred
    /// it (assistant turn, tool result, reviewer call, compaction summary).
    Usage {
        usage: Usage,
    },
    FirstUser {
        text: String,
    },
    Compaction {
        reason: String,
        tokens_before: usize,
        tokens_after: usize,
        kept: usize,
        ts_ms: u64,
        #[serde(default, skip_serializing_if = "is_false")]
        fallback: bool,
    },
    Checkpoint {
        summary_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kept_from: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        retained_ids: Vec<u64>,
        compacted_len: usize,
    },
    /// Goal snapshot anchored to the active message leaf. `goal: None` clears
    /// the goal. Records survive branching and are resolved against the active
    /// leaf's ancestor chain.
    Goal {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal: Option<Goal>,
    },
    Todo {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<u64>,
        #[serde(default)]
        todos: Vec<TodoItem>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct GoalMeta {
    #[serde(default)]
    pub(super) anchor: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) goal: Option<Goal>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct TodoMeta {
    #[serde(default)]
    pub(super) anchor: Option<u64>,
    #[serde(default)]
    pub(super) todos: Vec<TodoItem>,
}

#[derive(Debug, Clone)]
pub(super) struct EntryMeta {
    pub(super) parent: Option<u64>,
    pub(super) offset: u64,
    pub(super) line_len: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct CheckpointMeta {
    pub(super) summary_id: u64,
    #[serde(default)]
    pub(super) kept_from: Option<u64>,
    #[serde(default)]
    pub(super) retained_ids: Vec<u64>,
    pub(super) compacted_len: usize,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(dead_code)]
pub(super) enum IndexRecord {
    Meta {
        #[serde(default)]
        version: Option<u32>,
    },
    Message {
        id: u64,
        parent: Option<u64>,
    },
    Leaf {
        #[serde(default)]
        id: Option<u64>,
    },
    Title {
        title: String,
    },
    ToolSet {
        added: Vec<String>,
        removed: Vec<String>,
    },
    Model {
        model: String,
    },
    Variant {
        variant: Option<String>,
    },
    PromptBaseline {
        #[serde(default)]
        sections: Option<PromptSections>,
    },
    PromptSent {
        #[serde(default)]
        sections: Option<PromptSections>,
    },
    SubagentUsage {
        usage: Usage,
    },
    Usage {
        usage: Usage,
    },
    FirstUser {
        text: String,
    },
    Compaction {
        reason: String,
        tokens_before: usize,
        tokens_after: usize,
        kept: usize,
        ts_ms: u64,
        #[serde(default)]
        fallback: bool,
    },
    Checkpoint {
        summary_id: u64,
        #[serde(default)]
        kept_from: Option<u64>,
        #[serde(default)]
        retained_ids: Vec<u64>,
        compacted_len: usize,
    },
    Goal {
        #[serde(default)]
        anchor: Option<u64>,
        #[serde(default)]
        goal: Option<Goal>,
    },
    Todo {
        #[serde(default)]
        anchor: Option<u64>,
        #[serde(default)]
        todos: Vec<TodoItem>,
    },
    /// A record type written by a newer release. Unknown records are skipped
    /// instead of being treated as a torn tail so a forward-compatible log
    /// keeps its later entries.
    #[serde(other)]
    Unknown,
}

#[derive(Default)]
pub(super) struct SessionScan {
    pub(super) index: SessionIndex,
    pub(super) leaf: Option<u64>,
    /// True when a `Leaf` record (including an explicit reset to `None`) was seen.
    pub(super) leaf_set: bool,
    pub(super) max_id: u64,
    pub(super) title: Option<String>,
    pub(super) tools: HashSet<String>,
    pub(super) model: Option<String>,
    pub(super) variant: Option<String>,
    pub(super) prompt_baseline: Option<PromptSections>,
    pub(super) prompt_sent: Option<PromptSections>,
    pub(super) subagent_usage: Usage,
    /// Cumulative usage over the whole log, surviving compaction and resume.
    pub(super) total_usage: Usage,
    /// True once the log carries explicit `Usage` records (new-format session).
    pub(super) usage_recorded: bool,
    pub(super) first_user: Option<String>,
    pub(super) checkpoints: Vec<CheckpointMeta>,
    pub(super) goals: Vec<GoalMeta>,
    pub(super) todos: Vec<TodoMeta>,
    /// Set when the log ends in a malformed or unterminated record.
    pub(super) torn_tail: Option<TornTail>,
    /// Number of complete lines skipped because they could not be parsed.
    /// A corrupt record in the middle of the log must not hide later entries.
    pub(super) skipped_lines: usize,
    /// Byte ranges of skipped lines, capped so a heavily corrupted log cannot
    /// grow memory during a scan.
    pub(super) skipped_ranges: Vec<(u64, u64)>,
    /// True when the sidecar already covered the exact current file state.
    pub(super) sidecar_current: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct TornTail {
    pub(super) offset: u64,
    pub(super) bytes: u64,
}

#[derive(Debug, Default, Clone)]
pub(super) struct SessionIndex {
    pub(super) by_id: HashMap<u64, EntryMeta>,
}

impl SessionIndex {
    pub(super) fn insert(&mut self, id: u64, parent: Option<u64>, offset: u64, line_len: u64) {
        self.by_id.insert(
            id,
            EntryMeta {
                parent,
                offset,
                line_len,
            },
        );
    }

    pub(super) fn get(&self, id: u64) -> Option<&EntryMeta> {
        self.by_id.get(&id)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    pub(super) fn path_ids(&self, leaf: u64) -> Option<Vec<u64>> {
        let mut ids = Vec::new();
        let mut current = Some(leaf);
        let limit = self.by_id.len().saturating_add(1);
        while let Some(id) = current {
            if ids.len() > limit {
                return None;
            }
            let meta = self.get(id)?;
            ids.push(id);
            current = meta.parent;
        }
        ids.reverse();
        Some(ids)
    }
}

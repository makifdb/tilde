//! Shared workspace coordination between the main agent and parallel subagents.
//!
//! Everything here is optimistic: agents never reserve files or block on each
//! other. We record who touched which path and line range so that when one
//! agent writes a file another agent has read, the reader receives a concise
//! notice before its next model turn, and stale-edit errors can name the peer
//! that changed the file. Writers are still serialized per path by the file
//! lock plus the read-hash freshness guard in the write/edit tools.
//!
//! [`WriteScope`] optionally narrows which workspace paths a worker may write
//! or edit, letting the coordinator partition work before conflicts happen.

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_TOUCHES: usize = 512;
const MAX_NOTICES_PER_AGENT: usize = 16;
const MAX_CHANGED_FILES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOp {
    Read,
    Edit,
    Write,
}

impl FileOp {
    pub fn verb(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Edit => "edited",
            Self::Write => "wrote",
        }
    }

    pub fn is_write(self) -> bool {
        !matches!(self, Self::Read)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTouch {
    pub agent: String,
    pub path: PathBuf,
    pub display: String,
    pub op: FileOp,
    /// Half-open line range touched by the operation, when known. `None`
    /// means the whole file (for example a full `write`).
    pub lines: Option<(usize, usize)>,
}

/// Workspace-relative glob allowlist for subagent writes and edits.
#[derive(Debug, Clone)]
pub struct WriteScope {
    patterns: Vec<String>,
    globs: GlobSet,
}

impl WriteScope {
    pub fn new(patterns: &[String]) -> Result<Self, String> {
        let cleaned: Vec<String> = patterns
            .iter()
            .map(|pattern| pattern.trim().replace('\\', "/"))
            .filter(|pattern| !pattern.is_empty())
            .collect();
        if cleaned.is_empty() {
            return Err("write scope must contain at least one glob pattern".to_string());
        }
        let mut builder = GlobSetBuilder::new();
        for pattern in &cleaned {
            let expanded = if pattern.ends_with('/') {
                format!("{pattern}**")
            } else {
                pattern.clone()
            };
            let glob = GlobBuilder::new(&expanded)
                .literal_separator(true)
                .build()
                .map_err(|error| format!("invalid scope pattern {pattern:?}: {error}"))?;
            builder.add(glob);
        }
        let globs = builder
            .build()
            .map_err(|error| format!("cannot compile write scope: {error}"))?;
        Ok(Self {
            patterns: cleaned,
            globs,
        })
    }

    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    pub fn allows(&self, cwd: &Path, path: &Path) -> bool {
        let relative = path.strip_prefix(cwd).unwrap_or(path);
        let normalized = relative.to_string_lossy().replace('\\', "/");
        self.globs.is_match(normalized.as_str())
    }
}

#[derive(Debug, Default)]
struct Inner {
    touches: VecDeque<FileTouch>,
    /// Per path per agent: merged half-open line ranges read so far.
    readers: HashMap<PathBuf, HashMap<String, Vec<(usize, usize)>>>,
    notices: HashMap<String, VecDeque<String>>,
}

/// Process-local record of file reads and writes shared by all agents working
/// in one workspace. Bounded so long sessions cannot grow it without limit.
#[derive(Debug, Default)]
pub struct WorkspaceActivity {
    inner: Mutex<Inner>,
}

impl WorkspaceActivity {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn record_read(
        &self,
        agent: &str,
        path: &Path,
        display: &str,
        lines: Option<(usize, usize)>,
    ) {
        let mut inner = self.lock();
        push_touch(
            &mut inner,
            FileTouch {
                agent: agent.to_string(),
                path: path.to_path_buf(),
                display: display.to_string(),
                op: FileOp::Read,
                lines,
            },
        );
        let range = lines.unwrap_or((0, usize::MAX));
        let ranges = inner
            .readers
            .entry(path.to_path_buf())
            .or_default()
            .entry(agent.to_string())
            .or_default();
        push_range(ranges, range);
    }

    pub fn record_write(
        &self,
        agent: &str,
        path: &Path,
        display: &str,
        op: FileOp,
        lines: Option<(usize, usize)>,
    ) {
        if !op.is_write() {
            self.record_read(agent, path, display, lines);
            return;
        }
        let mut inner = self.lock();
        push_touch(
            &mut inner,
            FileTouch {
                agent: agent.to_string(),
                path: path.to_path_buf(),
                display: display.to_string(),
                op,
                lines,
            },
        );
        let readers: Vec<(String, Vec<(usize, usize)>)> = inner
            .readers
            .get(path)
            .map(|readers| {
                readers
                    .iter()
                    .filter(|(reader, _)| reader.as_str() != agent)
                    .map(|(reader, ranges)| (reader.clone(), ranges.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for (reader, ranges) in readers {
            let overlaps = match lines {
                None => true,
                Some(changed) => ranges.iter().any(|read| ranges_overlap(*read, changed)),
            };
            let suffix = if overlaps {
                match lines {
                    Some((start, end)) => format!(" (overlap L{}-{})", start + 1, end),
                    None => " (overlap whole file)".to_string(),
                }
            } else {
                String::new()
            };
            let message = format!(
                "agent {agent} {} {display}{suffix} after you read it; re-read before editing",
                op.verb()
            );
            queue_notice(&mut inner, &reader, message);
        }
    }

    /// Queues a coordination notice for `agent` (for example a completed
    /// background subagent). Consecutive duplicates collapse and the queue is
    /// bounded.
    pub fn push_notice(&self, agent: &str, message: impl Into<String>) {
        let mut inner = self.lock();
        queue_notice(&mut inner, agent, message.into());
    }

    /// Drains pending peer-change notices for `agent`.
    pub fn take_notices(&self, agent: &str) -> Vec<String> {
        self.lock()
            .notices
            .remove(agent)
            .map(|queue| queue.into_iter().collect())
            .unwrap_or_default()
    }

    /// Unique files written/edited by `agent`, newest touch first.
    pub fn changed_files_by(&self, agent: &str) -> Vec<String> {
        let inner = self.lock();
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for touch in inner.touches.iter().rev() {
            if touch.agent != agent || !touch.op.is_write() {
                continue;
            }
            if seen.insert(touch.display.clone()) {
                files.push(touch.display.clone());
                if files.len() >= MAX_CHANGED_FILES {
                    break;
                }
            }
        }
        files
    }

    /// Latest write to `path` by an agent other than `agent`.
    pub fn last_writer_excluding(&self, path: &Path, agent: &str) -> Option<FileTouch> {
        self.lock()
            .touches
            .iter()
            .rev()
            .find(|touch| touch.path == path && touch.op.is_write() && touch.agent != agent)
            .cloned()
    }

    /// Removes a finished agent from the reader/notice maps. Touch history is
    /// kept so the coordinator can still report what the agent changed.
    pub fn clear_agent(&self, agent: &str) {
        let mut inner = self.lock();
        for readers in inner.readers.values_mut() {
            readers.remove(agent);
        }
        inner.readers.retain(|_, readers| !readers.is_empty());
        inner.notices.remove(agent);
    }
}

fn queue_notice(inner: &mut Inner, agent: &str, message: String) {
    let queue = inner.notices.entry(agent.to_string()).or_default();
    if queue.back() == Some(&message) {
        return;
    }
    if queue.len() >= MAX_NOTICES_PER_AGENT {
        queue.pop_front();
    }
    queue.push_back(message);
}

fn push_touch(inner: &mut Inner, touch: FileTouch) {
    inner.touches.push_back(touch);
    while inner.touches.len() > MAX_TOUCHES {
        inner.touches.pop_front();
    }
}

fn ranges_overlap(left: (usize, usize), right: (usize, usize)) -> bool {
    left.0 < right.1 && right.0 < left.1
}

fn push_range(ranges: &mut Vec<(usize, usize)>, range: (usize, usize)) {
    ranges.push(range);
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges.drain(..) {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    *ranges = merged;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_write_notifies_readers_but_not_the_writer() {
        let activity = WorkspaceActivity::default();
        let path = Path::new("/repo/src/lib.rs");
        activity.record_read("main", path, "src/lib.rs", Some((0, 10)));
        activity.record_read("worker-1", path, "src/lib.rs", Some((0, 10)));
        activity.record_write("worker-2", path, "src/lib.rs", FileOp::Edit, Some((4, 6)));

        assert!(activity.take_notices("worker-2").is_empty());
        let main_notices = activity.take_notices("main");
        assert_eq!(main_notices.len(), 1);
        assert!(
            main_notices[0].contains("agent worker-2 edited src/lib.rs"),
            "{main_notices:?}"
        );
        assert!(main_notices[0].contains("overlap L5-6"), "{main_notices:?}");
        let worker_notices = activity.take_notices("worker-1");
        assert_eq!(worker_notices.len(), 1);
        assert!(activity.take_notices("main").is_empty());
    }

    #[test]
    fn non_overlapping_edits_do_not_claim_overlap() {
        let activity = WorkspaceActivity::default();
        let path = Path::new("/repo/src/lib.rs");
        activity.record_read("main", path, "src/lib.rs", Some((0, 10)));
        activity.record_write("worker", path, "src/lib.rs", FileOp::Edit, Some((20, 25)));
        let notices = activity.take_notices("main");
        assert_eq!(notices.len(), 1);
        assert!(
            notices[0].contains("agent worker edited src/lib.rs"),
            "{notices:?}"
        );
        assert!(!notices[0].contains("overlap"), "{notices:?}");
    }

    #[test]
    fn whole_file_write_marks_overlap_for_any_reader() {
        let activity = WorkspaceActivity::default();
        let path = Path::new("/repo/src/lib.rs");
        activity.record_read("main", path, "src/lib.rs", None);
        activity.record_write("worker", path, "src/lib.rs", FileOp::Write, None);
        let notices = activity.take_notices("main");
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("overlap whole file"), "{notices:?}");
    }

    #[test]
    fn notices_are_bounded_and_deduplicated() {
        let activity = WorkspaceActivity::default();
        let path = Path::new("/repo/src/lib.rs");
        activity.record_read("main", path, "src/lib.rs", Some((0, 10)));
        for _ in 0..3 {
            activity.record_write("worker", path, "src/lib.rs", FileOp::Edit, Some((1, 2)));
        }
        let notices = activity.take_notices("main");
        assert_eq!(notices.len(), 1, "{notices:?}");

        for index in 0..25 {
            let path = PathBuf::from(format!("/repo/src/f{index}.rs"));
            let display = format!("src/f{index}.rs");
            activity.record_read("main", &path, &display, None);
            activity.record_write("worker", &path, &display, FileOp::Write, None);
        }
        let notices = activity.take_notices("main");
        assert_eq!(notices.len(), MAX_NOTICES_PER_AGENT);
        assert!(notices[0].contains("f9.rs"), "{notices:?}");
        assert!(notices.last().unwrap().contains("f24.rs"), "{notices:?}");
    }

    #[test]
    fn changed_files_track_writes_only_and_dedupe() {
        let activity = WorkspaceActivity::default();
        let first = Path::new("/repo/src/a.rs");
        let second = Path::new("/repo/src/b.rs");
        activity.record_read("worker", first, "src/a.rs", None);
        activity.record_write("worker", first, "src/a.rs", FileOp::Edit, Some((0, 1)));
        activity.record_write("worker", second, "src/b.rs", FileOp::Write, None);
        activity.record_write("worker", first, "src/a.rs", FileOp::Write, None);
        activity.record_write("main", first, "src/a.rs", FileOp::Edit, Some((0, 1)));
        assert_eq!(
            activity.changed_files_by("worker"),
            ["src/a.rs", "src/b.rs"]
        );
    }

    #[test]
    fn last_writer_and_clear_agent() {
        let activity = WorkspaceActivity::default();
        let path = Path::new("/repo/src/lib.rs");
        activity.record_read("main", path, "src/lib.rs", Some((0, 10)));
        activity.record_write("worker", path, "src/lib.rs", FileOp::Write, None);
        let writer = activity.last_writer_excluding(path, "main").unwrap();
        assert_eq!(writer.agent, "worker");
        assert_eq!(writer.op, FileOp::Write);
        assert!(activity.last_writer_excluding(path, "worker").is_none());

        activity.record_read("worker", path, "src/lib.rs", Some((0, 10)));
        activity.record_write("main", path, "src/lib.rs", FileOp::Edit, Some((1, 2)));
        assert_eq!(activity.take_notices("worker").len(), 1);
        activity.clear_agent("worker");
        assert!(activity.take_notices("worker").is_empty());
        activity.record_write("main", path, "src/lib.rs", FileOp::Edit, Some((1, 2)));
        assert!(activity.take_notices("worker").is_empty());
    }

    #[test]
    fn push_notice_is_bounded_and_deduplicated() {
        let activity = WorkspaceActivity::default();
        activity.push_notice("main", "worker finished");
        activity.push_notice("main", "worker finished");
        assert_eq!(activity.take_notices("main"), ["worker finished"]);
        for index in 0..20 {
            activity.push_notice("main", format!("event {index}"));
        }
        let notices = activity.take_notices("main");
        assert_eq!(notices.len(), MAX_NOTICES_PER_AGENT);
        assert!(notices[0].contains("4"), "{notices:?}");
        assert!(notices.last().unwrap().contains("19"), "{notices:?}");
    }

    #[test]
    fn write_scope_matches_workspace_relative_globs() {
        let cwd = Path::new("/repo");
        let scope =
            WriteScope::new(&["src/parser/**".to_string(), "tests/parser.rs".to_string()]).unwrap();
        assert!(scope.allows(cwd, Path::new("/repo/src/parser/lexer.rs")));
        assert!(scope.allows(cwd, Path::new("/repo/tests/parser.rs")));
        assert!(!scope.allows(cwd, Path::new("/repo/src/main.rs")));
        assert!(!scope.allows(cwd, Path::new("/repo/build.rs")));
        assert!(!scope.allows(cwd, Path::new("/other/src/parser/a.rs")));
        assert!(WriteScope::new(&[]).is_err());
        assert!(WriteScope::new(&["[".to_string()]).is_err());
        let trailing = WriteScope::new(&["src/parser/".to_string()]).unwrap();
        assert!(trailing.allows(cwd, Path::new("/repo/src/parser/deep/mod.rs")));
    }
}

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tcode_core::agent::{normalized_messages, Agent};
use tcode_core::approval::Approver;
use tcode_core::config::AgentConfig;
use tcode_core::event::{AgentEvent, RunEnd, UserPromptKind};
use tcode_core::goal::{Goal, GoalCommand};
use tcode_core::message::{conversation_usage, Message, MessageKind, Role, Usage, UserPrompt};
use tcode_core::output::tool_output_usage;
use tcode_core::provider::Provider;
use tcode_core::session::{
    copy_referenced_blobs, history_page_from_messages, history_page_start, HistoryPage, Session,
    HISTORY_SNAPSHOT_REQUEST_ID, INITIAL_HISTORY_MESSAGES,
};
use tcode_core::tool::{copy_undo_turns, ToolContext, ToolRegistry};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// Invoked after any session switch (`/resume`, `/new`, `/fork`, `/undo`,
/// `/retry`, `/leaf`) with the newly active session path (if any) and the
/// freshly rebased tool context. Subagent state must be retired here so old
/// children cannot keep mutating the workspace or wake the new session.
pub type SessionSwitchHook = Arc<dyn Fn(Option<&Path>, &ToolContext) + Send + Sync>;

#[derive(Debug, Clone)]
pub enum LoopCondition {
    Until(String),
    While(String),
}

/// Re-submits `prompt` after each completed turn until the count, deadline or
/// shell condition stops the loop.
#[derive(Debug, Clone)]
pub struct LoopSpec {
    pub prompt: String,
    /// Additional automatic re-submissions after the first turn.
    pub remaining: Option<u32>,
    pub deadline: Option<std::time::Instant>,
    pub condition: Option<LoopCondition>,
}

impl LoopSpec {
    pub fn label(&self) -> String {
        if let Some(remaining) = self.remaining {
            return format!("loop: {remaining} left");
        }
        if let Some(condition) = &self.condition {
            let command = match condition {
                LoopCondition::Until(command) => format!("until `{command}`"),
                LoopCondition::While(command) => format!("while `{command}`"),
            };
            return format!("loop: {}", truncate_chars(&command, 32));
        }
        if let Some(deadline) = self.deadline {
            let left = deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_secs();
            return format!("loop: {left}s left");
        }
        "loop: on".to_string()
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

mod btw;
mod handle;
mod run;
mod session;

use btw::*;
use handle::*;
pub use handle::{AgentHandle, LocalHost, SubagentLaunch};
use run::*;
use session::*;

//! Subagent activity timeline.

use super::*;

/// One live/recorded step inside a child subagent for the TUI detail modal.
#[derive(Debug, Clone)]
pub enum SubagentStepKind {
    User {
        text: String,
    },
    Assistant {
        text: String,
    },
    Tool {
        call_id: String,
        name: String,
        preview: String,
        output: Option<String>,
        ok: Option<bool>,
        summary: Option<String>,
        duration_ms: Option<u64>,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone)]
pub struct SubagentStep {
    pub turn: u32,
    pub kind: SubagentStepKind,
}

fn trim_activity(steps: &mut Vec<SubagentStep>) {
    while steps.len() > MAX_ACTIVITY_STEPS {
        if steps.len() > 1 {
            steps.remove(1);
        } else {
            steps.remove(0);
        }
    }
}

pub(super) fn steps_from_messages(messages: &[Message]) -> Vec<SubagentStep> {
    let mut steps = Vec::new();
    let mut turn = 0u32;
    for message in messages {
        match message.role {
            Role::User => {
                let text = message.text();
                let trimmed = text.trim();
                if !trimmed.is_empty() && !trimmed.starts_with("Turn limit reached for this run.") {
                    steps.push(SubagentStep {
                        turn,
                        kind: SubagentStepKind::User {
                            text: truncate_bytes(trimmed, 4_000),
                        },
                    });
                }
            }
            Role::Assistant => {
                turn = turn.saturating_add(1).max(1);
                let text = message.text();
                if !text.trim().is_empty() {
                    steps.push(SubagentStep {
                        turn,
                        kind: SubagentStepKind::Assistant {
                            text: truncate_bytes(text.trim(), 16_000),
                        },
                    });
                }
                for call in message.tool_calls() {
                    steps.push(SubagentStep {
                        turn,
                        kind: SubagentStepKind::Tool {
                            call_id: call.id.to_string(),
                            name: call.name.to_string(),
                            preview: truncate_bytes(call.arguments.trim(), 500),
                            output: None,
                            ok: None,
                            summary: None,
                            duration_ms: None,
                        },
                    });
                }
            }
            Role::Tool => {
                for result in message.tool_results() {
                    let content = truncate_bytes(result.content.trim(), 8_000);
                    if let Some(step) = steps.iter_mut().rev().find(|step| {
                        matches!(
                            &step.kind,
                            SubagentStepKind::Tool { call_id, output: None, .. }
                                if call_id == result.call_id.as_ref()
                        )
                    }) {
                        if let SubagentStepKind::Tool { output, ok, .. } = &mut step.kind {
                            *output = Some(content);
                            *ok = Some(!result.is_error);
                        }
                    } else {
                        steps.push(SubagentStep {
                            turn,
                            kind: SubagentStepKind::Tool {
                                call_id: result.call_id.to_string(),
                                name: "tool".to_string(),
                                preview: String::new(),
                                output: Some(content),
                                ok: Some(!result.is_error),
                                summary: None,
                                duration_ms: None,
                            },
                        });
                    }
                }
            }
            _ => {}
        }
    }
    trim_activity(&mut steps);
    steps
}

impl SubagentManager {
    fn mutate_activity_for(
        &self,
        id: u64,
        token: u64,
        update: impl FnOnce(&mut Vec<SubagentStep>),
    ) {
        let mut inner = self.lock();
        if !Self::token_matches(&inner, id, token) {
            return;
        }
        if let Some(steps) = inner.activity.get_mut(&id) {
            update(steps);
            trim_activity(steps);
        }
    }

    pub(crate) fn record_assistant_for(&self, id: u64, token: u64, turn: u32, text: String) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let text = truncate_bytes(trimmed, 16_000);
        self.mutate_activity_for(id, token, |steps| {
            steps.push(SubagentStep {
                turn: turn.max(1),
                kind: SubagentStepKind::Assistant { text },
            });
        });
    }

    pub(crate) fn record_tool_start_for(
        &self,
        id: u64,
        token: u64,
        turn: u32,
        call_id: String,
        name: String,
        preview: String,
    ) {
        let preview = truncate_bytes(preview.trim(), 500);
        self.mutate_activity_for(id, token, |steps| {
            steps.push(SubagentStep {
                turn: turn.max(1),
                kind: SubagentStepKind::Tool {
                    call_id,
                    name,
                    preview,
                    output: None,
                    ok: None,
                    summary: None,
                    duration_ms: None,
                },
            });
        });
    }

    pub(crate) fn record_tool_output_for(
        &self,
        id: u64,
        token: u64,
        call_id: &str,
        content: String,
    ) {
        let output = truncate_bytes(content.trim(), 8_000);
        self.mutate_activity_for(id, token, |steps| {
            if let Some(step) = steps.iter_mut().rev().find(|step| {
                matches!(
                    &step.kind,
                    SubagentStepKind::Tool { call_id: existing, .. } if existing == call_id
                )
            }) {
                if let SubagentStepKind::Tool { output: slot, .. } = &mut step.kind {
                    *slot = Some(output);
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_tool_finish_for(
        &self,
        id: u64,
        token: u64,
        turn: u32,
        call_id: &str,
        ok: bool,
        summary: String,
        duration_ms: u64,
    ) {
        let summary = truncate_bytes(summary.trim(), 600);
        self.mutate_activity_for(id, token, |steps| {
            if let Some(step) = steps.iter_mut().rev().find(|step| {
                matches!(
                    &step.kind,
                    SubagentStepKind::Tool { call_id: existing, .. } if existing == call_id
                )
            }) {
                if let SubagentStepKind::Tool {
                    ok: ok_slot,
                    summary: summary_slot,
                    duration_ms: duration_slot,
                    ..
                } = &mut step.kind
                {
                    *ok_slot = Some(ok);
                    *summary_slot = Some(summary);
                    *duration_slot = Some(duration_ms);
                }
            } else {
                steps.push(SubagentStep {
                    turn: turn.max(1),
                    kind: SubagentStepKind::Tool {
                        call_id: call_id.to_string(),
                        name: "tool".to_string(),
                        preview: String::new(),
                        output: None,
                        ok: Some(ok),
                        summary: Some(summary),
                        duration_ms: Some(duration_ms),
                    },
                });
            }
        });
    }

    pub(crate) fn record_error_for(&self, id: u64, token: u64, turn: u32, message: String) {
        let message = truncate_bytes(message.trim(), 4_000);
        self.mutate_activity_for(id, token, |steps| {
            steps.push(SubagentStep {
                turn: turn.max(1),
                kind: SubagentStepKind::Error { message },
            });
        });
    }

    /// Returns live activity for a running task, or reconstructs a transcript
    /// view from the saved child messages for a restored/finished task.
    pub fn steps(&self, id: u64) -> Option<Vec<SubagentStep>> {
        let inner = self.lock();
        if let Some(steps) = inner.activity.get(&id) {
            return Some(steps.clone());
        }
        inner
            .resumes
            .get(&id)
            .map(|state| steps_from_messages(&state.messages))
    }
}

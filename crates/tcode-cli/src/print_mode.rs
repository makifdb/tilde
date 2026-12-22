//! Terminal sanitizing and headless print-mode output.

use super::*;

/// Strips terminal escape sequences and control characters from model and
/// tool text before it reaches a terminal. CSI, OSC, DCS/APC/PM/SOS and other
/// escape sequences are dropped, C0/C1 controls other than "\n", "\r" and
/// "\t" are removed, tabs expand to 8-column stops, and "\r" discards text
/// emitted since the last newline in the current chunk. Escape sequences split
/// across streaming deltas are carried over by [`TerminalSanitizer`].
#[derive(Default)]
pub(crate) struct TerminalSanitizer {
    pub(crate) pending: String,
    pub(crate) column: usize,
}

impl TerminalSanitizer {
    pub(crate) fn push_str(&mut self, delta: &str) -> String {
        let mut input = std::mem::take(&mut self.pending);
        input.push_str(delta);
        let mut out = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\x1b' => {
                    let mut seq = String::new();
                    if !consume_escape(&mut chars, &mut seq) {
                        self.pending.push('\x1b');
                        self.pending.push_str(&seq);
                        return out;
                    }
                }
                '\n' => {
                    out.push('\n');
                    self.column = 0;
                }
                '\r' => {
                    match out.rfind('\n') {
                        Some(index) => out.truncate(index + 1),
                        None => out.clear(),
                    }
                    self.column = 0;
                }
                '\t' => {
                    let spaces = 8 - (self.column % 8);
                    for _ in 0..spaces {
                        out.push(' ');
                    }
                    self.column += spaces;
                }
                control if control.is_control() => {}
                other => {
                    out.push(other);
                    self.column += 1;
                }
            }
        }
        out
    }
}

/// Consumes one escape sequence after `ESC`. Returns false when the input ends
/// mid-sequence; the consumed bytes are left in `seq` so they can be retried
/// with the next chunk.
pub(crate) fn consume_escape(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    seq: &mut String,
) -> bool {
    let Some(next) = chars.next() else {
        return false;
    };
    seq.push(next);
    match next {
        '[' => {
            for ch in chars.by_ref() {
                seq.push(ch);
                if ('\x40'..='\x7e').contains(&ch) {
                    return true;
                }
            }
            false
        }
        ']' | 'P' | 'X' | '^' | '_' => {
            while let Some(ch) = chars.next() {
                seq.push(ch);
                if ch == '\x07' {
                    return true;
                }
                if ch == '\x1b' {
                    match chars.peek().copied() {
                        Some('\\') => {
                            if let Some(end) = chars.next() {
                                seq.push(end);
                            }
                            return true;
                        }
                        Some(_) => return true,
                        None => return false,
                    }
                }
            }
            false
        }
        '\x20'..='\x2f' => {
            for ch in chars.by_ref() {
                seq.push(ch);
                if ('\x30'..='\x7e').contains(&ch) {
                    return true;
                }
            }
            false
        }
        _ => true,
    }
}

pub(crate) fn sanitize_terminal_text(text: &str) -> String {
    TerminalSanitizer::default().push_str(text)
}

pub(crate) async fn print_mode(
    setup: RunSetup,
    prompt: String,
    json: bool,
    attachments: Vec<AttachmentBlock>,
    goal: Option<(String, Option<u64>)>,
) -> Result<ExitCode, String> {
    let delivery_manager = setup.subagent_manager.clone();
    let (handle, mut events) = LocalHost::spawn_with(
        setup.provider,
        setup.config,
        setup.tools,
        setup.approver,
        setup.tool_context,
        setup.session,
        setup.messages,
    );
    let delivery_handle = handle.clone();
    delivery_manager.set_delivery_listener(Arc::new(move |delivery| {
        let (prompt, notice) = delivery.prompt_parts();
        delivery_handle.synthetic(UserPrompt::text(prompt), notice, Some(delivery.usage));
    }));
    let job_handle = handle.clone();
    setup.job_manager.set_listener(Arc::new(move |notice| {
        let prompt = notice.prompt_text();
        let text = notice.notice();
        job_handle.synthetic(UserPrompt::text(prompt), text, None);
    }));
    let hook_manager = delivery_manager.clone();
    handle.set_session_switch_hook(Arc::new(move |path, context| {
        if path.is_some() {
            hook_manager.switch_session(context);
        } else {
            hook_manager.clear_session();
        }
    }));
    if let Some((objective, token_budget)) = goal {
        handle.goal(GoalCommand::Set {
            objective,
            token_budget,
        });
    }
    handle.prompt(UserPrompt::with_attachments(prompt, attachments));

    let mut wrote_text = false;
    let mut last_exit: Option<ExitCode> = None;
    let mut goal: Option<Goal> = None;
    let mut saw_idle = false;
    let mut sanitizer = TerminalSanitizer::default();
    while let Some(event) = events.recv().await {
        if matches!(event, AgentEvent::Idle) {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&event).map_err(|error| error.to_string())?
                );
                saw_idle = true;
            }
            if let Some(code) = last_exit.take() {
                if wrote_text {
                    println!();
                }
                let _ = handle.shutdown_and_wait(Duration::from_millis(500)).await;
                return Ok(code);
            }
            continue;
        }
        if let AgentEvent::GoalUpdated { goal: next } = &event {
            goal = next.clone();
        }
        if json {
            println!(
                "{}",
                serde_json::to_string(&event).map_err(|error| error.to_string())?
            );
        }

        match &event {
            AgentEvent::MessageDelta { delta } if !json => {
                let cleaned = sanitizer.push_str(delta);
                if !cleaned.is_empty() {
                    print!("{cleaned}");
                    io::stdout().flush().map_err(|error| error.to_string())?;
                }
                wrote_text = true;
            }
            AgentEvent::ToolStarted { name, preview, .. } if !json => {
                eprintln!(
                    "tool: {} {}",
                    sanitize_terminal_text(name),
                    sanitize_terminal_text(preview)
                );
            }
            AgentEvent::ToolFinished { ok, summary, .. } if !json => {
                eprintln!(
                    "tool {}: {}",
                    if *ok { "ok" } else { "error" },
                    sanitize_terminal_text(summary)
                );
            }
            AgentEvent::CompactionStarted { reason } if !json => {
                eprintln!("compacting context ({})…", sanitize_terminal_text(reason));
            }
            AgentEvent::CompactionFinished { before, after } if !json => {
                eprintln!("context compacted: {before} → {after} messages");
            }
            AgentEvent::CompactionFailed { reason, message } if !json => {
                eprintln!(
                    "compaction failed ({}): {}",
                    sanitize_terminal_text(reason),
                    sanitize_terminal_text(message)
                );
            }
            AgentEvent::BudgetExceeded { message } if !json => {
                eprintln!("budget: {}", sanitize_terminal_text(message));
            }
            AgentEvent::Notice { message } if !json => {
                eprintln!("notice: {}", sanitize_terminal_text(message));
            }
            AgentEvent::Error { message, .. } if !json => {
                eprintln!("error: {}", sanitize_terminal_text(message));
            }
            AgentEvent::RunFinished { reason } => {
                if wrote_text {
                    println!();
                    wrote_text = false;
                }
                let goal_active = goal.as_ref().is_some_and(|goal| {
                    goal.status == GoalStatus::Active && !goal.budget_exhausted()
                });
                if *reason == RunEnd::Completed && goal_active {
                    // The host will automatically start the next goal turn;
                    // wait for its events instead of requesting idle now.
                    continue;
                }
                last_exit = Some(match reason {
                    RunEnd::Error => ExitCode::FAILURE,
                    RunEnd::Budget => ExitCode::FAILURE,
                    RunEnd::MaxTurns => ExitCode::FAILURE,
                    RunEnd::Aborted => ExitCode::from(130),
                    RunEnd::Completed => match goal.as_ref().map(|goal| goal.status) {
                        Some(
                            GoalStatus::Paused | GoalStatus::Blocked | GoalStatus::BudgetLimited,
                        ) => ExitCode::FAILURE,
                        _ => ExitCode::SUCCESS,
                    },
                });
                if delivery_manager.running_count() == 0 {
                    handle.request_idle();
                }
            }
            _ => {}
        }
    }

    let finished = last_exit.is_some();
    let code = last_exit.unwrap_or(ExitCode::FAILURE);
    if json && !saw_idle {
        let terminal = if finished {
            AgentEvent::Idle
        } else {
            AgentEvent::Error {
                message: "event stream closed before the run finished".to_string(),
                retryable: false,
            }
        };
        println!(
            "{}",
            serde_json::to_string(&terminal).map_err(|error| error.to_string())?
        );
    }
    let _ = handle.shutdown_and_wait(Duration::from_millis(500)).await;
    Ok(code)
}

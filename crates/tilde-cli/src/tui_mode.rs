//! Interactive mode: spawns the host and wires background work into the TUI.

use tilde_tui::{ApprovalPrompt, TuiExit};
use tokio::sync::mpsc::UnboundedReceiver;

use super::*;

pub(crate) async fn tui_mode(
    setup: RunSetup,
    config: TuiConfig,
    approvals: Option<UnboundedReceiver<ApprovalPrompt>>,
    lazy_session: bool,
    goal: Option<GoalCommand>,
) -> Result<ExitCode, String> {
    let spawn = if lazy_session {
        LocalHost::spawn_with_lazy_session
    } else {
        LocalHost::spawn_with
    };
    let (handle, events) = spawn(
        setup.provider,
        setup.config,
        setup.tools,
        setup.approver,
        setup.tool_context,
        setup.session,
        setup.messages,
    );
    let delivery_handle = handle.clone();
    setup
        .subagent_manager
        .set_delivery_listener(Arc::new(move |delivery| {
            let (prompt, notice) = delivery.prompt_parts();
            delivery_handle.synthetic(UserPrompt::text(prompt), notice, Some(delivery.usage));
        }));
    let job_handle = handle.clone();
    setup.job_manager.set_listener(Arc::new(move |notice| {
        let prompt = notice.prompt_text();
        let text = notice.notice();
        job_handle.synthetic(UserPrompt::text(prompt), text, None);
    }));
    let hook_manager = setup.subagent_manager;
    handle.set_session_switch_hook(Arc::new(move |path, context| {
        if path.is_some() {
            hook_manager.switch_session(context);
        } else {
            hook_manager.clear_session();
        }
    }));
    if let Some(goal) = goal {
        handle.goal(goal);
    }
    match tilde_tui::run_tui(handle, events, approvals, config).await? {
        TuiExit::Quit => Ok(ExitCode::SUCCESS),
        TuiExit::Restart { from, session } => restart(from, session),
    }
}

/// Relaunches the replaced binary with the same arguments, resuming the
/// session the TUI was on. `TILDE_UPDATED_FROM` lets the new process show the
/// one-line "updated from" notice.
fn restart(from: String, session: Option<String>) -> ! {
    let exe = restart_binary();
    let mut command = std::process::Command::new(&exe);
    command.args(restart_args(
        &std::env::args_os().skip(1).collect::<Vec<_>>(),
        session.as_deref(),
    ));
    command.env("TILDE_UPDATED_FROM", &from);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        eprintln!("tilde: cannot restart {}: {error}", exe.display());
        std::process::exit(1);
    }
    #[cfg(not(unix))]
    {
        // Windows locks the running image, so the parent exits as soon as the
        // child starts; waiting would keep the session lock held.
        match command.spawn() {
            Ok(_) => std::process::exit(0),
            Err(error) => {
                eprintln!("tilde: cannot restart {}: {error}", exe.display());
                std::process::exit(1);
            }
        }
    }
}

/// The installed binary to relaunch. On Windows the previous image may have
/// been renamed to `tilde.exe.old` by the update swap.
fn restart_binary() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("tilde"));
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    #[cfg(windows)]
    if exe.extension().and_then(|ext| ext.to_str()) == Some("old") {
        let mut name = exe
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("tilde")
            .to_string();
        name.push_str(".exe");
        return exe.with_file_name(name);
    }
    exe
}

/// Arguments for the relaunched process: the original CLI args without the
/// previous session selection or goal, plus `--tui` and `--resume <session>`
/// when the TUI had a session.
pub(crate) fn restart_args(
    original: &[std::ffi::OsString],
    session: Option<&str>,
) -> Vec<std::ffi::OsString> {
    let mut args = Vec::with_capacity(original.len() + 3);
    let mut iter = original.iter();
    while let Some(arg) = iter.next() {
        let text = arg.to_string_lossy();
        let name = text.split('=').next().unwrap_or("");
        let takes_value = !text.contains('=');
        match name {
            // Session selection is re-derived from the live TUI state.
            "--session" | "--resume" | "--fork" | "--at" | "--entry" | "--leaf" => {
                if takes_value {
                    iter.next();
                }
            }
            // The goal was already handled in the TUI session.
            "--goal" | "--goal-budget" => {
                if takes_value {
                    iter.next();
                }
            }
            "--continue" | "--tui" => {}
            _ => args.push(arg.clone()),
        }
    }
    args.push("--tui".into());
    if let Some(session) = session {
        args.push("--resume".into());
        args.push(session.into());
    }
    args
}

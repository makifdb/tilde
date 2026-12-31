//! Interactive mode: spawns the host and wires background work into the TUI.

use tilde_tui::ApprovalPrompt;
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
    tilde_tui::run_tui(handle, events, approvals, config).await?;
    Ok(ExitCode::SUCCESS)
}

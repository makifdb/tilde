//! Running user commands: slash command dispatch, goal/plan commands and global actions.

use super::*;

impl App {
    pub(crate) fn handle_global_action(&mut self, action: GlobalAction) {
        debug_assert!(GLOBAL_ACTIONS.iter().any(|spec| spec.action == action));
        match action {
            GlobalAction::Abort => {
                if self.active {
                    self.quit_armed = false;
                    self.handle.abort();
                    self.state = "aborting";
                } else if self.cancel_shell() {
                    self.quit_armed = false;
                } else if !self.input.is_empty() || !self.draft_attachments.is_empty() {
                    self.clear_draft();
                    self.quit_armed = false;
                    self.show_toast("input cleared · Ctrl+Z to undo".to_string());
                } else if self.palette.is_some() {
                    self.palette = None;
                    self.quit_armed = false;
                } else if self.quit_armed {
                    self.quit = true;
                } else {
                    self.quit_armed = true;
                    self.show_toast("press Ctrl+C again to quit".to_string());
                }
                self.dirty = true;
            }
            GlobalAction::Quit => {
                self.cancel_shell();
                self.quit = true;
            }
            GlobalAction::Undo => self.undo(),
            GlobalAction::KillLineStart => self.kill_to_line_start(),
            GlobalAction::KillLineEnd => self.kill_to_line_end(),
            GlobalAction::Yank => self.yank(),
            GlobalAction::Newline => self.insert_newline(),
            GlobalAction::HistorySearch => self.start_history_search(),
            GlobalAction::ToggleTools => {
                self.expanded_tools = !self.expanded_tools;
                self.transcript_scroll.reset();
                self.dirty = true;
            }
            GlobalAction::DeleteWordBackward => self.delete_word_backward(),
            GlobalAction::DeleteWordForward => self.delete_word_forward(),
            GlobalAction::LineStart => self.move_cursor_home(),
            GlobalAction::LineEnd => self.move_cursor_end(),
            GlobalAction::WordLeft => self.move_cursor_word(-1),
            GlobalAction::WordRight => self.move_cursor_word(1),
            GlobalAction::FollowUpSubmit => self.submit_follow_up(),
            GlobalAction::Dequeue => self.dequeue_last_pending(),
            GlobalAction::CycleVariant => self.cycle_variant(),
            GlobalAction::ToggleThinking => self.toggle_reasoning_visibility(),
            GlobalAction::CycleMode => self.cycle_mode(),
            GlobalAction::ToggleTasks => {
                if self.tasks_modal.is_some() {
                    self.tasks_modal = None;
                    self.dirty = true;
                } else {
                    self.open_tasks_modal(false);
                }
            }
            GlobalAction::SearchTranscript => {
                if !self.input.starts_with("/search") {
                    self.stash_draft();
                    self.replace_input("/search ".to_string(), usize::MAX);
                }
            }
            GlobalAction::PasteImage => self.request_clipboard_paste(),
            GlobalAction::FollowLatest => self.jump_to_latest(),
        }
    }

    /// Re-attaches the transcript viewport to the newest output.
    pub(crate) fn jump_to_latest(&mut self) {
        self.transcript_scroll.reset();
        self.selection = None;
        self.scroll_unseen = false;
        self.follow_hint_pressed = false;
        self.dirty = true;
    }

    pub(crate) fn follow_hint_contains(&self, column: u16, row: u16) -> bool {
        let area = self.follow_hint_area;
        area.width > 0
            && area.height > 0
            && column >= area.x
            && column < area.right()
            && row >= area.y
            && row < area.bottom()
    }

    /// Longest chip label that fits the columns left over by the status line.
    pub(crate) fn follow_hint_label(&self, width: u16) -> Option<&'static str> {
        let labels = if self.scroll_unseen {
            [
                " ↓ new activity · Esc ",
                " ↓ new activity ",
                " ↓ new ",
                " ↓ ",
            ]
        } else {
            [
                " ↓ back to bottom · Esc ",
                " ↓ back to bottom ",
                " ↓ bottom ",
                " ↓ ",
            ]
        };
        labels
            .into_iter()
            .find(|label| UnicodeWidthStr::width(*label) <= usize::from(width))
    }

    pub(crate) fn queue_command(&mut self, text: &str) {
        let args = text.strip_prefix("/queue").unwrap_or("").trim();
        if args == "clear" {
            if self.pending_inputs.is_empty() {
                self.push_local("no queued messages");
            } else {
                self.handle.clear_queue();
            }
            return;
        }
        if !args.is_empty() {
            self.push_local("usage: /queue | /queue clear");
            return;
        }
        if self.pending_inputs.is_empty() {
            self.push_local("no queued messages");
            return;
        }
        let mut lines = vec![format!("queued inputs: {}", self.pending_inputs.len())];
        for (index, item) in self.pending_inputs.iter().enumerate() {
            let label = match item.kind {
                PendingInputKind::Steer => "steer",
                PendingInputKind::FollowUp => "after run",
            };
            let preview = truncate_text(
                &item.text.split_whitespace().collect::<Vec<_>>().join(" "),
                120,
            );
            let attachments = if item.attachment_count > 0 {
                format!(" [+{} attachment(s)]", item.attachment_count)
            } else {
                String::new()
            };
            lines.push(format!("  {}. {label}: {preview}{attachments}", index + 1));
        }
        lines.push(" /queue clear drops them; Alt+Up/click restores one".to_string());
        self.push_local(&lines.join("\n"));
    }

    pub(crate) fn run_command(&mut self, text: &str) {
        let text = text.trim();
        self.clear_input();
        if self.try_conversation_command(text)
            || self.try_config_command(text)
            || self.try_session_command(text)
            || self.try_runtime_command(text)
            || self.try_meta_command(text)
            || self.try_extensions_command(text)
        {
            return;
        }
        if let Some(output) = local_command(text) {
            self.push_local(&output);
            return;
        }
        if let Some(rest) = text.strip_prefix('/') {
            let (name, args) = match rest.find(char::is_whitespace) {
                Some(index) => (&rest[..index], rest[index..].trim()),
                None => (rest, ""),
            };
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            if let Some(command) = tilde_core::find_command(&cwd, name) {
                if self.active {
                    self.push_local("abort the active run first (Esc)");
                    return;
                }
                let expanded = tilde_core::expand_command(&command.body, args);
                self.startcode_prompt(expanded);
                return;
            }
        }
        if text.starts_with('/') {
            self.push_local(&format!("unknown command: {text}\nuse /help"));
        }
    }

    fn try_conversation_command(&mut self, text: &str) -> bool {
        if text == "/btw" {
            self.open_btw(None);
            return true;
        }
        if text == "/queue" || text.starts_with("/queue ") {
            self.queue_command(text);
            return true;
        }
        if let Some(question) = text.strip_prefix("/btw ") {
            self.open_btw(Some(question.to_string()));
            return true;
        }
        if text == "/auth" || text.starts_with("/auth ") {
            self.handle_auth_command(text);
            return true;
        }
        false
    }

    fn try_config_command(&mut self, text: &str) -> bool {
        if text == "/models refresh" {
            if self.catalog.is_none() {
                self.push_local("model catalog refresh is unavailable in this session");
            } else if self.catalog.as_ref().is_some_and(|catalog| catalog.offline) {
                self.push_local("model catalog refresh disabled (offline)");
            } else {
                self.catalog_refresh_request = Some(CatalogRefreshReason::Command);
                self.push_local("refreshing model catalog…");
            }
            return true;
        }
        if text == "/models" {
            self.open_model_palette(None);
            return true;
        }
        if text == "/variant" {
            self.open_variant_palette();
            return true;
        }
        if let Some(value) = text.strip_prefix("/variant ") {
            let value = value.trim();
            if value == "default" {
                self.apply_variant(None);
                self.push_local("thinking variant: model default");
                self.persist_variant();
                return true;
            }
            let Some(model) = self.catalog_model(&self.provider, &self.model) else {
                self.push_local(&format!(
                    "no variant catalog for {} / {}",
                    self.provider, self.model
                ));
                return true;
            };
            let levels = tilde_core::variant_levels(&model);
            if levels.is_empty() {
                self.push_local(&format!("{} has no thinking variants", self.model));
            } else if levels.contains(&value) {
                self.apply_variant(Some(value.to_string()));
                self.push_local(&format!("thinking variant set to {value} (next turn)"));
                self.persist_variant();
            } else {
                self.push_local(&format!(
                    "unknown variant {value:?}; use default, {}",
                    levels.join(", ")
                ));
            }
            return true;
        }
        if text == "/thinking" {
            self.toggle_reasoning_visibility();
            return true;
        }
        if let Some(value) = text.strip_prefix("/thinking ") {
            match value.trim() {
                "on" => self.enable_thinking(),
                "off" => self.disable_thinking(),
                "show" => self.set_reasoning_visibility(true),
                "hide" => self.set_reasoning_visibility(false),
                _ => self.push_local("usage: /thinking [on|off|show|hide]"),
            }
            return true;
        }
        if text == "/notify" {
            let state = if self.notify { "on" } else { "off" };
            let env_note = if crate::notify::env_override() == Some(false) {
                " (disabled by TILDE_NOTIFY)"
            } else {
                ""
            };
            self.push_local(&format!("turn notifications: {state}{env_note}"));
            return true;
        }
        if let Some(value) = text.strip_prefix("/notify ") {
            match value.trim() {
                "on" => self.set_notify(true),
                "off" => self.set_notify(false),
                _ => self.push_local("usage: /notify [on|off]"),
            }
            return true;
        }
        if text == "/mode" {
            self.open_mode_palette();
            return true;
        }
        if text == "/keys" {
            self.ensure_blank();
            self.pending.push(TranscriptCell::Notice {
                text: "global keys:".to_string(),
                style: theme::accent(),
                wrap: false,
            });
            for spec in GLOBAL_ACTIONS {
                self.pending.push(TranscriptCell::Notice {
                    text: format!("  {:<38} {}", spec.keys, spec.description),
                    style: theme::accent(),
                    wrap: false,
                });
            }
            self.dirty = true;
            return true;
        }
        if text == "/theme" {
            self.open_theme_palette(Some(self.theme_choice));
            return true;
        }
        if let Some(value) = text.strip_prefix("/theme ") {
            let value = value.trim();
            let Some(choice) = theme::parse_theme_name(value) else {
                self.push_local("usage: /theme [auto|dark|light|contrast]");
                return true;
            };
            self.apply_theme_choice(choice);
            self.persist_theme();
            let resolved = theme::current_theme_name();
            if choice == "auto" {
                self.push_local(&format!("theme: auto (resolved: {resolved})"));
            } else {
                self.push_local(&format!("theme: {resolved}"));
            }
            return true;
        }
        if text == "/settings" {
            self.open_settings_palette(None);
            return true;
        }
        if text.starts_with("/settings ") {
            self.push_local("usage: /settings");
            return true;
        }
        if text == "/toolcalls" {
            self.push_local(&format!(
                "tool calls: {} (usage: /toolcalls quiet|full)",
                self.tool_verbosity.label()
            ));
            return true;
        }
        if let Some(mode) = text.strip_prefix("/toolcalls ") {
            match mode.trim() {
                "quiet" => {
                    self.tool_verbosity = ToolVerbosity::Quiet;
                    self.push_local("tool calls: quiet");
                }
                "full" => {
                    self.tool_verbosity = ToolVerbosity::Full;
                    self.push_local("tool calls: full");
                }
                _ => self.push_local("usage: /toolcalls quiet|full"),
            }
            self.dirty = true;
            return true;
        }
        false
    }

    fn try_session_command(&mut self, text: &str) -> bool {
        if text == "/new" {
            self.start_new_session();
            return true;
        }
        if text.starts_with("/new ") {
            self.push_local("usage: /new");
            return true;
        }
        if text == "/undo" {
            self.undo_turn();
            return true;
        }
        if text == "/resume" {
            self.open_sessions_palette();
            return true;
        }
        if text.starts_with("/resume ") {
            self.push_local("usage: /resume");
            return true;
        }
        if text == "/retry" {
            if self.active {
                self.push_local("abort the active run first (Esc)");
            } else {
                self.clear_input();
                self.handle.retry();
            }
            return true;
        }
        if text == "/copy" {
            self.copy_last_assistant();
            return true;
        }
        if text == "/fork" {
            if self.active {
                self.push_local("abort the active run first (Esc)");
            } else {
                self.clear_input();
                self.handle.fork();
            }
            return true;
        }
        if text == "/tree" {
            self.push_local(&self.session_tree_text());
            return true;
        }
        if text == "/leaf" {
            self.push_local("usage: /leaf <entry-id>");
            return true;
        }
        if let Some(id) = text.strip_prefix("/leaf ") {
            if self.active {
                self.push_local("abort the active run first (Esc)");
                return true;
            }
            let Ok(id) = id.trim().parse::<u64>() else {
                self.push_local("usage: /leaf <entry-id>");
                return true;
            };
            self.clear_input();
            self.handle.leaf(id);
            return true;
        }
        false
    }

    fn try_runtime_command(&mut self, text: &str) -> bool {
        if text == "/diff" {
            self.diff_request = Some(DiffView::Review);
            return true;
        }
        if text == "/diff raw" {
            self.diff_request = Some(DiffView::Raw);
            return true;
        }
        if text == "/review" || text.starts_with("/review ") {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            // A custom `review` command predates the built-in one and wins.
            if tilde_core::find_command(&cwd, "review").is_some() {
                return false;
            }
            self.start_review(&cwd, text.strip_prefix("/review").unwrap_or(""));
            return true;
        }
        if text == "/bg" {
            self.push_local("usage: /bg <command>");
            return true;
        }
        if let Some(command) = text.strip_prefix("/bg ") {
            self.start_background(command);
            return true;
        }
        if text == "/jobs" {
            let output = self.list_jobs(false);
            self.push_local(&output);
            return true;
        }
        if let Some(rest) = text.strip_prefix("/jobs ") {
            if rest.trim() == "all" {
                let output = self.list_jobs(true);
                self.push_local(&output);
            } else if let Some(id) = rest.strip_prefix("kill ") {
                if let Ok(id) = id.trim().parse::<u64>() {
                    self.kill_job(id);
                } else {
                    self.push_local("usage: /jobs kill <id>");
                }
            } else if let Ok(id) = rest.trim().parse::<u64>() {
                let output = self.job_output(id);
                self.push_local(&output);
            } else {
                self.push_local("usage: /jobs [all | <id> | kill <id>]");
            }
            return true;
        }
        if text == "/loop" {
            self.push_local("usage: /loop [count|duration|--until '<cmd>'|--while '<cmd>'] <prompt> | /loop off");
            return true;
        }
        if let Some(rest) = text.strip_prefix("/loop ") {
            match parse_loop_spec(rest.trim()) {
                Ok(None) => {
                    self.handle.set_loop(None);
                    self.loop_label = None;
                    self.push_local("loop off");
                    self.dirty = true;
                }
                Ok(Some(spec)) => {
                    if self.active {
                        self.push_local("abort the active run first (Esc)");
                        return true;
                    }
                    let prompt = spec.prompt.clone();
                    self.handle.set_loop(Some(spec));
                    self.push_local("loop started — /loop off stops it");
                    self.startcode_prompt(prompt);
                }
                Err(error) => self.push_local(&error),
            }
            return true;
        }
        if text == "/todos" {
            self.todo_panel = !self.todo_panel;
            if self.todos.is_empty() {
                self.push_local("no todos");
            } else {
                self.push_local(&todo_text(&self.todos));
            }
            self.dirty = true;
            return true;
        }
        if text == "/tasks" {
            self.open_tasks_modal(false);
            return true;
        }
        if let Some(rest) = text.strip_prefix("/tasks ") {
            let rest = rest.trim();
            if rest == "all" {
                self.open_tasks_modal(true);
            } else if let Some(id) = rest.strip_prefix("stop ") {
                if let Ok(id) = id.trim().parse::<u64>() {
                    if self.tasks.cancel(id) {
                        self.push_local(&format!("cancelling task #{id}"));
                    } else {
                        self.push_local(&format!("no active task #{id}"));
                    }
                } else {
                    self.push_local("usage: /tasks stop <id>");
                }
            } else if let Some(args) = rest.strip_prefix("send ") {
                let args = args.trim();
                let (id_text, message) = match args.find(char::is_whitespace) {
                    Some(index) => (&args[..index], args[index..].trim()),
                    None => (args, ""),
                };
                match (id_text.parse::<u64>(), message.is_empty()) {
                    (Ok(id), false) => match self.tasks.follow_up(id, message) {
                        Ok(message) => self.push_local(&message),
                        Err(error) => self.push_local(&error),
                    },
                    _ => self.push_local("usage: /tasks send <id> <message>"),
                }
            } else if let Ok(id) = rest.parse::<u64>() {
                self.open_task_detail_modal(id);
            } else {
                self.push_local(
                    "usage: /tasks [all | <id> | stop <id> | send <id> <message>] (Ctrl+B opens the live panel)",
                );
            }
            return true;
        }
        false
    }

    fn try_meta_command(&mut self, text: &str) -> bool {
        if text == "/rename" {
            self.push_local("usage: /rename <title>");
            return true;
        }
        if let Some(title) = text.strip_prefix("/rename ") {
            self.rename_session(title.trim());
            return true;
        }
        if text == "/compact" {
            self.compact_session(None);
            return true;
        }
        if let Some(focus) = text.strip_prefix("/compact ") {
            self.compact_session(Some(focus.trim().to_string()));
            return true;
        }
        if text == "/export" {
            self.export_transcript(None);
            return true;
        }
        if let Some(path) = text.strip_prefix("/export ") {
            self.export_transcript(Some(path.trim().to_string()));
            return true;
        }
        if text == "/init" {
            if self.active {
                self.push_local("abort the active run first (Esc)");
                return true;
            }
            let mode = self.mode_state.get();
            if mode == ApprovalMode::Plan {
                self.push_local("/init needs write access; switch mode first");
                return true;
            }
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let target = ["AGENTS.override.md", "AGENTS.md"]
                .into_iter()
                .map(|name| cwd.join(name))
                .find(|path| path.is_file())
                .unwrap_or_else(|| cwd.join("AGENTS.md"));
            self.push_local(&format!(
                "initializing project context: {}",
                target.display()
            ));
            self.startcode_prompt(init_prompt(&target));
            return true;
        }
        if text == "/context files" {
            if self.active {
                self.push_local("abort the active run first (Esc)");
            } else {
                self.handle.context_report();
            }
            return true;
        }
        if text == "/usage" || text == "/cache" {
            self.open_usage_modal();
            return true;
        }
        if text == "/context" {
            self.push_local(&self.context_text());
            return true;
        }
        if text == "/permissions" {
            let mut sections = Vec::new();
            let rules = self.rules.list();
            if !rules.is_empty() {
                sections.push(format!("rules:\n{}", rules.join("\n")));
            }
            if self.auto_review {
                sections.push("auto-review: on".to_string());
            }
            let grants = self.grants.list();
            if !grants.is_empty() {
                sections.push(format!("session grants:\n{}", grants.join("\n")));
            }
            let blocked = self.blocked.list();
            if !blocked.is_empty() {
                sections.push(format!("recently blocked:\n{}", blocked.join("\n")));
            }
            if sections.is_empty() {
                self.push_local("no rules, session grants, or blocks");
            } else {
                self.push_local(&sections.join("\n\n"));
            }
            return true;
        }
        if text == "/permissions clear" {
            self.grants.clear();
            self.blocked.clear();
            self.push_local("session grants and recent blocks cleared (rules unchanged)");
            return true;
        }
        if text == "/cache clear" {
            self.cache_events.clear();
            self.push_local("cache diagnostics cleared");
            return true;
        }
        if text == "/doctor" {
            let text = self.doctor_text();
            self.push_local(&text);
            return true;
        }
        if self.handle_update_command(text) {
            return true;
        }
        false
    }

    fn try_extensions_command(&mut self, text: &str) -> bool {
        if text == "/mcp" || text.starts_with("/mcp ") {
            self.handle_mcp_command(text);
            return true;
        }
        if let Some(rest) = text.strip_prefix("/goal") {
            if rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace) {
                self.handle_goal_command(text);
                return true;
            }
        }
        if text.starts_with("/plan") {
            self.handle_plan_command(text);
            return true;
        }
        if text == "/search" {
            self.input = "/search ".to_string();
            self.cursor = self.input.len();
            self.composer_scroll = 0;
            self.dirty = true;
            return true;
        }
        if let Some(query) = text.strip_prefix("/search ") {
            self.push_local(&self.search_transcript(query));
            return true;
        }
        if text == "/skills" {
            let skills = tilde_core::discover_skills(
                &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            );
            if skills.is_empty() {
                self.push_local("no skills found (.tilde/skills/<name>/SKILL.md)");
            } else {
                let lines: Vec<String> = skills
                    .iter()
                    .map(|skill| {
                        if skill.description.is_empty() {
                            format!("- {} ({})", skill.name, skill.scope)
                        } else {
                            format!("- {} ({}) · {}", skill.name, skill.scope, skill.description)
                        }
                    })
                    .collect();
                self.push_local(&format!("skills:\n{}", lines.join("\n")));
            }
            return true;
        }
        if let Some(rest) = text.strip_prefix("/skill ") {
            let rest = rest.trim();
            let (name, args) = match rest.find(char::is_whitespace) {
                Some(index) => (&rest[..index], rest[index..].trim()),
                None => (rest, ""),
            };
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            match tilde_core::find_skill(&cwd, name) {
                Some(skill) => {
                    if self.active {
                        self.push_local("abort the active run first (Esc)");
                        return true;
                    }
                    self.startcode_prompt(tilde_core::skill_prompt(&skill, args));
                }
                None => self.push_local(&format!(
                    "unknown skill {name:?}; use /skills to list installed skills"
                )),
            }
            return true;
        }
        if text == "/commands" {
            let commands = tilde_core::discover_commands(
                &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            );
            if commands.is_empty() {
                self.push_local("no custom commands (.tilde/commands/<name>.md)");
            } else {
                let lines: Vec<String> = commands
                    .iter()
                    .map(|command| {
                        if command.description.is_empty() {
                            format!("- /{} ({})", command.name, command.scope)
                        } else {
                            format!(
                                "- /{} ({}) · {}",
                                command.name, command.scope, command.description
                            )
                        }
                    })
                    .collect();
                self.push_local(&format!("custom commands:\n{}", lines.join("\n")));
            }
            return true;
        }
        false
    }

    fn handle_mcp_command(&mut self, text: &str) {
        let rest = text.strip_prefix("/mcp").unwrap_or("").trim();
        if rest.is_empty() {
            let output = self.mcp_status_text();
            self.push_local(&output);
            return;
        }
        if rest == "reconnect" || rest.starts_with("reconnect ") {
            let name = rest.strip_prefix("reconnect").unwrap_or("").trim();
            if self.mcp.is_none() {
                self.push_local("MCP is unavailable in this session");
                return;
            }
            let target = (!name.is_empty()).then(|| name.to_string());
            self.mcp_reconnect_request = Some(target);
            match name {
                "" => self.push_local("reconnecting MCP servers…"),
                name => self.push_local(&format!("reconnecting MCP server {name}…")),
            }
            return;
        }
        if let Some(path) = rest.strip_prefix("trust ") {
            let path = path.trim();
            if path.is_empty() {
                self.push_local("usage: /mcp trust <path>");
                return;
            }
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let resolved = if Path::new(path).is_absolute() {
                PathBuf::from(path)
            } else {
                cwd.join(path)
            };
            match tilde_tools::mcp::trust_mcp_config(&resolved, None) {
                Ok(record) => self.push_local(&format!(
                    "trusted MCP config {} (sha256 {}); restart tilde to load it",
                    record.path,
                    &record.sha256[..12.min(record.sha256.len())]
                )),
                Err(error) => self.push_local(&format!("cannot trust MCP config: {error}")),
            }
            return;
        }
        self.push_local(&self.mcp_server_detail(rest));
    }

    pub(crate) fn mcp_status_text(&self) -> String {
        let snapshot = self.mcp.as_ref().map(|runtime| runtime.snapshot());
        let Some(snapshot) = snapshot else {
            return "MCP status is unavailable in this session".to_string();
        };
        if snapshot.servers.is_empty() {
            let user = tilde_tools::mcp::default_user_mcp_config_path();
            let project = std::env::current_dir()
                .map(|cwd| tilde_tools::mcp::project_mcp_config_path(&cwd))
                .unwrap_or_else(|_| PathBuf::from(".mcp.json"));
            let mut lines = vec!["no MCP servers configured".to_string()];
            lines.push(format!("  user config: {}", user.display()));
            lines.push(format!(
                "  project config: {} (trust with `/mcp trust {}` or --trust-mcp)",
                project.display(),
                project.display()
            ));
            for warning in &snapshot.warnings {
                lines.push(format!("  warning: {warning}"));
            }
            return lines.join("\n");
        }
        let mut lines = vec![format!("MCP servers: {}", snapshot.servers.len())];
        for server in &snapshot.servers {
            let mut flags = vec![server.transport.clone()];
            flags.push(if server.trusted {
                "trusted".to_string()
            } else {
                "untrusted".to_string()
            });
            if server.oauth {
                flags.push(
                    if server.oauth_authenticated {
                        "oauth authenticated"
                    } else {
                        "oauth login required"
                    }
                    .to_string(),
                );
            }
            lines.push(format!("- {} ({})", server.name, flags.join(", ")));
            lines.push(format!("  source: {}", server.source));
            if server.tools.is_empty() {
                lines.push("  tools: (none)".to_string());
            } else {
                lines.push(format!("  tools: {}", server.tools.join(", ")));
            }
            if let Some(error) = &server.error {
                lines.push(format!("  error: {error}"));
            }
        }
        if !snapshot.warnings.is_empty() {
            lines.push(format!("warnings: {}", snapshot.warnings.join("; ")));
        }
        lines.push("hints: /mcp <name> · /mcp reconnect [name] · /mcp trust <path>".to_string());
        lines.join("\n")
    }

    fn mcp_server_detail(&self, name: &str) -> String {
        let Some(runtime) = self.mcp.as_ref() else {
            return "MCP status is unavailable in this session".to_string();
        };
        let server = runtime
            .snapshot()
            .servers
            .into_iter()
            .find(|server| server.name == name);
        let Some(server) = server else {
            return format!("no MCP server named {name}");
        };
        let mut lines = vec![
            format!("server: {}", server.name),
            format!("source: {}", server.source),
            format!("transport: {}", server.transport),
            format!("trusted: {}", if server.trusted { "yes" } else { "no" }),
        ];
        if server.oauth {
            lines.push(format!(
                "oauth: configured ({})",
                if server.oauth_authenticated {
                    "token ready"
                } else {
                    "login required"
                }
            ));
        }
        lines.push(format!(
            "tools: {}",
            if server.tools.is_empty() {
                "(none)".to_string()
            } else {
                server.tools.join(", ")
            }
        ));
        if let Some(error) = server.error {
            lines.push(format!("error: {error}"));
        }
        lines.join("\n")
    }

    pub(crate) fn handle_goal_command(&mut self, text: &str) {
        let rest = text.strip_prefix("/goal").unwrap_or("").trim();
        match parse_goal_input(rest) {
            GoalInputAction::Show => {
                let summary = match &self.goal {
                    None => "no goal set\nusage: /goal <objective> | /goal pause | /goal resume | /goal drop | /goal budget <N|off>".to_string(),
                    Some(goal) => {
                        let mut lines = vec![
                            format!("goal: {}", goal.id),
                            format!("objective: {}", goal.objective),
                            format!("status: {}", goal.status.as_str()),
                            format!(
                                "tokens: {}{}",
                                goal.tokens_used,
                                goal.budget_detail()
                            ),
                            format!("time: {}s", goal.time_used_seconds),
                        ];
                        if let Some(reason) = goal.stop_reason.as_deref() {
                            lines.push(format!("reason: {reason}"));
                        }
                        lines.push("hints: /goal <objective> replaces the goal · /goal pause · /goal resume · /goal budget <N|off> · /goal drop".to_string());
                        lines.join("\n")
                    }
                };
                self.push_local(&summary);
            }
            GoalInputAction::Pause => self.handle.goal(GoalCommand::Pause),
            GoalInputAction::Resume => self.handle.goal(GoalCommand::Resume),
            GoalInputAction::Drop => self.handle.goal(GoalCommand::Drop),
            GoalInputAction::SetBudget(budget) => {
                self.handle.goal(GoalCommand::SetBudget(budget));
            }
            GoalInputAction::InvalidBudget => {
                self.push_local("usage: /goal budget <positive-tokens|off>");
            }
            GoalInputAction::SetObjective(objective) => {
                if self.mode_state.get() == ApprovalMode::Plan {
                    self.push_local("goal mode is unavailable in plan mode; leave plan mode first");
                    return;
                }
                self.handle.goal(GoalCommand::Set {
                    objective,
                    token_budget: None,
                });
            }
        }
    }

    pub(crate) fn start_review(&mut self, cwd: &Path, args: &str) {
        if self.mode_state.get() == ApprovalMode::Plan {
            self.push_local("/review runs git through bash; leave plan mode first");
            return;
        }
        let scope = match parse_review_target(args).and_then(|target| resolve_review(cwd, &target))
        {
            Ok(scope) => scope,
            Err(error) => {
                self.push_local(&error);
                return;
            }
        };
        let prompt = review_prompt(&scope);
        if !self.subagents {
            if self.active {
                self.push_local("abort the active run first (Esc)");
                return;
            }
            self.push_local(&format!("reviewing {}", scope.label));
            self.startcode_prompt(format!(
                "{}\n\n{prompt}",
                tilde_core::REVIEWER_PROMPT.trim()
            ));
            return;
        }
        self.push_local(&format!("reviewing {}", scope.label));
        self.handle.start_subagent(SubagentLaunch {
            tool: format!("agent_{}", tilde_core::REVIEWER_AGENT),
            prompt,
            context: format!(
                "The user ran /review on {}. A reviewer subagent is working on it in the background. When its report arrives, present the findings with their severity and locations. Do not edit files to fix them unless the user asks.",
                scope.label
            ),
            description: scope.label,
        });
    }

    pub(crate) fn handle_plan_command(&mut self, text: &str) {
        let rest = text.strip_prefix("/plan").unwrap_or("").trim();
        match rest {
            "" => {
                let mode = self.mode_state.get();
                self.push_local(&format!(
                    "plan mode: {}\nusage: /plan <task> · /plan review · /plan approve · /plan discard · /plan off",
                    if mode == ApprovalMode::Plan {
                        "active (read-only; plan writes to .tilde/plans/plan.md)"
                    } else {
                        "inactive"
                    }
                ));
            }
            "off" => {
                if self.mode_state.get() == ApprovalMode::Plan {
                    let previous = self.previous_mode.unwrap_or(ApprovalMode::Manual);
                    self.set_mode(previous);
                    self.push_local(&format!("plan mode off; mode set to {}", previous.label()));
                } else {
                    self.push_local("plan mode is not active");
                }
            }
            "review" | "plan-review" => {
                self.open_plan_modal();
            }
            "discard" => {
                self.discard_plan_file();
            }
            "approve" => {
                if self.active {
                    self.push_local("abort the active run first (Esc)");
                    return;
                }
                let path = plan_file_path();
                let plan = match std::fs::read_to_string(&path) {
                    Ok(plan) if !plan.trim().is_empty() => plan,
                    _ => {
                        self.push_local(&format!(
                            "no plan file at {}; run /plan <task> first",
                            path.display()
                        ));
                        return;
                    }
                };
                self.approve_plan_content(path, plan);
            }
            task => {
                if self.active {
                    self.push_local("abort the active run first (Esc)");
                    return;
                }
                if !self.mode_editable {
                    self.push_local("mode is fixed by the startup flag");
                    return;
                }
                let current = self.mode_state.get();
                if current != ApprovalMode::Plan {
                    self.previous_mode = Some(current);
                }
                self.set_mode(ApprovalMode::Plan);
                self.push_local(&format!(
                    "plan mode: planning \"{}\" · write the plan with the `plan` tool",
                    truncate_text(task, 80)
                ));
                self.startcode_prompt(format!(
                    "Create an implementation plan for the following task. Use the `plan` tool to save it to .tilde/plans/plan.md, then summarize it. Do not modify other files.\n\nTask: {task}"
                ));
            }
        }
    }
}

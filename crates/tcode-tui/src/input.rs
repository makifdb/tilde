//! Terminal input handling, mouse events, toasts and pending-input rows.

use super::*;

/// Keys that edit text rather than trigger a shortcut.
fn is_typing_event(event: &Event) -> bool {
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
            KeyCode::Char(ch) => {
                !ch.is_ascii_control()
                    && (is_altgr(key.modifiers)
                        || !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT))
            }
            KeyCode::Backspace => true,
            _ => false,
        },
        Event::Paste(_) => true,
        _ => false,
    }
}

impl App {
    pub(crate) fn show_toast(&mut self, text: String) {
        self.toast = Some(Toast {
            text,
            until: Instant::now() + Duration::from_secs(2),
        });
        self.dirty = true;
    }

    pub(crate) fn expire_toast(&mut self) {
        if self
            .toast
            .as_ref()
            .is_some_and(|toast| Instant::now() >= toast.until)
        {
            self.toast = None;
            // Quitting takes a second press while the hint is still visible.
            self.quit_armed = false;
            self.dirty = true;
        }
    }

    /// Protects a decision card that opens on its own from keys meant for the
    /// draft: a letter typed mid-sentence must not approve or discard anything.
    pub(crate) fn arm_typing_guard(&mut self) {
        let typing = self
            .last_typed_at
            .is_some_and(|typed| typed.elapsed() < TYPING_GUARD);
        let hold = if typing || !self.input.trim().is_empty() {
            TYPING_GUARD
        } else {
            DECISION_GRACE
        };
        self.typing_guard_until = Some(Instant::now() + hold);
    }

    pub(crate) fn expire_typing_guard(&mut self) {
        if self
            .typing_guard_until
            .is_some_and(|until| Instant::now() >= until)
        {
            self.typing_guard_until = None;
            self.dirty = true;
        }
    }

    /// Remembers when a text field last received a key.
    fn note_typing(&mut self, event: &Event) {
        let decision_card = !self.pending_approvals.is_empty()
            || self
                .plan_modal
                .as_ref()
                .is_some_and(|modal| !modal.typing_comment);
        if decision_card && self.auth_modal.is_none() {
            return;
        }
        if is_typing_event(event) {
            self.last_typed_at = Some(Instant::now());
        } else if matches!(event, Event::Key(key) if key.kind == KeyEventKind::Press && key.code == KeyCode::Enter)
        {
            self.last_typed_at = None;
        }
    }

    /// Sends typed keys to the text field under a guarded decision card. Enter
    /// is swallowed: it neither answers the card nor submits the draft.
    fn handle_guarded_typing(&mut self, event: &Event) -> bool {
        self.expire_typing_guard();
        let approval = !self.pending_approvals.is_empty();
        let plan_comment = self
            .plan_modal
            .as_ref()
            .is_some_and(|modal| modal.typing_comment);
        // The card may cover another keyboard-driven modal, not a text field.
        let covers_modal = !plan_comment
            && (approval && self.plan_modal.is_some()
                || self.tasks_modal.is_some()
                || self.usage_modal.is_some());
        if self.typing_guard_until.is_none() {
            // A letter that is no shortcut of the card starts a sentence.
            let shortcuts = if approval { "yYaAnN" } else { "yYaAcCrRdDxXjk" };
            let starts_text = matches!(event, Event::Key(key)
                if matches!(key.code, KeyCode::Char(ch) if !shortcuts.contains(ch)));
            if !starts_text || covers_modal {
                return false;
            }
        }
        if !approval && (self.plan_modal.is_none() || plan_comment) {
            // No card is waiting for a decision.
            self.typing_guard_until = None;
            return false;
        }
        let enter = matches!(event, Event::Key(key) if key.kind == KeyEventKind::Press && key.code == KeyCode::Enter);
        if !enter && !is_typing_event(event) {
            return false;
        }
        self.typing_guard_until = Some(Instant::now() + TYPING_GUARD);
        self.dirty = true;
        if enter || covers_modal {
            return true;
        }
        if plan_comment {
            self.handle_plan_modal_event(event.clone());
        } else if self.btw_modal.is_some() {
            self.handle_btw_modal_event(event.clone());
        } else if self.shell_modal.is_some() {
            self.handle_shell_modal_event(event.clone());
        } else {
            match event {
                Event::Key(key) if key.code == KeyCode::Backspace => self.delete_backward(),
                Event::Key(key) => {
                    if let KeyCode::Char(ch) = key.code {
                        self.insert_char(ch);
                    }
                }
                Event::Paste(text) => {
                    let text = normalize_paste(text).into_owned();
                    self.handle_pasted_text(&text);
                }
                _ => {}
            }
        }
        true
    }

    pub(crate) fn pending_row_at(&self, column: u16, row: u16) -> Option<u64> {
        self.pending_row_areas.iter().find_map(|(id, area)| {
            (column >= area.x && column < area.right() && row >= area.y && row < area.bottom())
                .then_some(*id)
        })
    }

    pub(crate) fn on_mouse(&mut self, mouse: MouseEvent) {
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            if let Some(submission_id) = self.pending_row_at(mouse.column, mouse.row) {
                self.handle.dequeue(submission_id);
                self.dirty = true;
                return;
            }
        }
        let area = self.transcript_area;
        if area.width == 0 || area.height == 0 {
            return;
        }
        let inside = mouse.column >= area.x
            && mouse.column < area.right()
            && mouse.row >= area.y
            && mouse.row < area.bottom();
        let hovered = self.follow_hint_contains(mouse.column, mouse.row);
        let was_hovered = self
            .follow_hint_pointer
            .is_some_and(|point| self.follow_hint_contains(point.x, point.y));
        self.follow_hint_pointer = Some(Position::new(mouse.column, mouse.row));
        if hovered != was_hovered {
            self.dirty = true;
        }
        match mouse.kind {
            MouseEventKind::Moved => {}
            MouseEventKind::ScrollUp => {
                self.selection = None;
                self.transcript_scroll.up(3);
                self.dirty = true;
            }
            MouseEventKind::ScrollDown => {
                self.selection = None;
                self.transcript_scroll.down(3);
                self.dirty = true;
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if hovered {
                    self.follow_hint_pressed = true;
                    return;
                }
                if !inside {
                    return;
                }
                self.transcript_scroll.freeze_for_selection();
                let point = (mouse.column, mouse.row);
                self.selection = Some(TextSelection {
                    anchor: point,
                    focus: point,
                });
                self.dirty = true;
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(mut selection) = self.selection {
                    selection.focus = (
                        mouse.column.clamp(area.x, area.right().saturating_sub(1)),
                        mouse.row.clamp(area.y, area.bottom().saturating_sub(1)),
                    );
                    self.selection = Some(selection);
                    self.dirty = true;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.follow_hint_pressed {
                    self.follow_hint_pressed = false;
                    if hovered {
                        self.jump_to_latest();
                    }
                    return;
                }
                if let Some(selection) = self.selection.take() {
                    if selection.anchor != selection.focus {
                        if let Some(text) =
                            selected_text(&self.screen_rows, &self.screen_copy, area, selection)
                        {
                            self.pending_copy = Some(text);
                        }
                    }
                    self.transcript_scroll.finish_selection();
                }
                self.dirty = true;
            }
            _ => {}
        }
    }

    pub(crate) fn on_input(&mut self, event: Event) {
        self.dispatch_input(event);
        self.restore_stashed_draft();
    }

    fn dispatch_input(&mut self, mut event: Event) {
        // A running shell command gets its keys unchanged.
        if !self.shell_busy() || self.shell_modal.is_none() {
            if let Event::Key(key) = &mut event {
                normalize_word_chord(key);
            }
        }
        if let Event::Resize(width, _) = &event {
            let width = (*width).max(1);
            self.width = width;
            self.selection = None;
            self.dirty = true;
            return;
        }
        if let Event::Key(key) = &event {
            // Esc and Ctrl+C manage the armed state themselves.
            if key.kind == KeyEventKind::Press && !is_ctrl_c(key) && key.code != KeyCode::Esc {
                self.quit_armed = false;
            }
        }
        self.note_typing(&event);
        if self.auth_modal.is_some() {
            self.handle_auth_modal_event(event);
            return;
        }
        if self.handle_guarded_typing(&event) {
            return;
        }
        match self.active_modal() {
            Some(ActiveModal::Approval) => {
                self.handle_pending_approval_input(&event);
                return;
            }
            Some(ActiveModal::Plan) => {
                self.handle_plan_modal_event(event);
                return;
            }
            Some(ActiveModal::Tasks) => {
                self.handle_tasks_modal_event(event);
                return;
            }
            Some(ActiveModal::Usage) => {
                self.handle_usage_modal_event(event);
                return;
            }
            Some(ActiveModal::Btw) => {
                self.handle_btw_modal_event(event);
                return;
            }
            Some(ActiveModal::Shell) => {
                self.handle_shell_modal_event(event);
                return;
            }
            Some(ActiveModal::Auth) | None => {}
        }

        if self.history_search.is_some() && self.handle_history_search(&event) {
            return;
        }

        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                if let Some(action) = map_global_action(&key) {
                    self.handle_global_action(action);
                    return;
                }

                if key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.insert_newline();
                    return;
                }

                if self.handle_palette_key(&key) {
                    return;
                }

                self.handle_composer_key(&key);
            }
            Event::Paste(text) => {
                let normalized = normalize_paste(&text).into_owned();
                if self
                    .palette
                    .as_ref()
                    .is_some_and(|palette| palette.kind == PaletteKind::Sessions)
                {
                    let mut query = self
                        .palette
                        .as_ref()
                        .map(Palette::session_query)
                        .unwrap_or_default();
                    query.push_str(&normalized.replace('\n', " "));
                    self.update_session_filter(query);
                } else if self.palette.as_ref().is_some_and(|palette| {
                    matches!(palette.kind, PaletteKind::Models | PaletteKind::ModelScopes)
                }) {
                    let mut query = self
                        .palette
                        .as_ref()
                        .map(Palette::model_query)
                        .unwrap_or_default();
                    query.push_str(&normalized.replace('\n', " "));
                    self.update_model_filter(query);
                } else if !self.palette.as_ref().is_some_and(|palette| {
                    matches!(
                        palette.kind,
                        PaletteKind::Settings | PaletteKind::EditDiffStyles
                    )
                }) {
                    self.handle_pasted_text(&normalized);
                }
            }
            Event::Mouse(mouse) => self.on_mouse(mouse),
            _ => {}
        }
    }

    fn handle_pending_approval_input(&mut self, event: &Event) {
        if let Event::Mouse(mouse) = event {
            match mouse.kind {
                MouseEventKind::ScrollUp => self.scroll_approval(-3),
                MouseEventKind::ScrollDown => self.scroll_approval(3),
                _ => {}
            }
            return;
        }
        if let Event::Key(key) = &event {
            if key.kind == KeyEventKind::Press {
                if matches!(map_global_action(key), Some(GlobalAction::CycleMode)) {
                    self.cycle_mode();
                    return;
                }
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                if control && key.code == KeyCode::Char('c') {
                    self.resolve_approval(ApprovalDecision::Deny);
                    self.handle.abort();
                    self.state = "aborting";
                    self.dirty = true;
                    return;
                }
                if control || key.modifiers.contains(KeyModifiers::ALT) {
                    return;
                }
                match key.code {
                    KeyCode::Up => self.move_approval(-1),
                    KeyCode::Down => self.move_approval(1),
                    KeyCode::PageUp => self.scroll_approval(-10),
                    KeyCode::PageDown => self.scroll_approval(10),
                    KeyCode::Home => self.scroll_approval(isize::MIN),
                    KeyCode::End => self.scroll_approval(isize::MAX),
                    KeyCode::Enter => {
                        if let Some(selected) = self
                            .pending_approvals
                            .front()
                            .map(|pending| pending.selected)
                        {
                            self.apply_approval_choice(selected);
                        }
                    }
                    KeyCode::Char('y') | KeyCode::Char('Y') => {
                        self.apply_approval_choice(ApprovalChoice::AllowOnce)
                    }
                    KeyCode::Char('a') => self.apply_approval_choice(ApprovalChoice::AllowSession),
                    KeyCode::Char('A') => self.apply_approval_choice(ApprovalChoice::AlwaysAllow),
                    KeyCode::Char('n') | KeyCode::Char('N') => {
                        self.apply_approval_choice(ApprovalChoice::Deny)
                    }
                    KeyCode::Esc => {
                        self.resolve_approval(ApprovalDecision::Deny);
                        self.handle.abort();
                        self.state = "aborting";
                        self.dirty = true;
                    }
                    _ => {}
                }
            }
        }
    }

    fn handle_palette_key(&mut self, key: &KeyEvent) -> bool {
        if self.palette.is_none() {
            return false;
        }
        if self
            .palette
            .as_ref()
            .is_some_and(|palette| palette.kind == PaletteKind::Sessions)
        {
            match key.code {
                KeyCode::Char(ch) => {
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT)
                    {
                        let mut query = self
                            .palette
                            .as_ref()
                            .map(Palette::session_query)
                            .unwrap_or_default();
                        query.push(ch);
                        self.update_session_filter(query);
                    }
                    return true;
                }
                KeyCode::Backspace => {
                    let mut query = self
                        .palette
                        .as_ref()
                        .map(Palette::session_query)
                        .unwrap_or_default();
                    query.pop();
                    self.update_session_filter(query);
                    return true;
                }
                KeyCode::Delete => {
                    self.delete_selected_session();
                    return true;
                }
                _ => {}
            }
        }
        if self.palette.as_ref().is_some_and(|palette| {
            matches!(palette.kind, PaletteKind::Models | PaletteKind::ModelScopes)
        }) {
            match key.code {
                KeyCode::Char(ch) if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if ch == 'u' {
                        self.update_model_filter(String::new());
                    }
                    return true;
                }
                KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::ALT) => {
                    let mut query = self
                        .palette
                        .as_ref()
                        .map(Palette::model_query)
                        .unwrap_or_default();
                    if !ch.is_control() {
                        query.push(ch);
                        self.update_model_filter(query);
                    }
                    return true;
                }
                KeyCode::Backspace => {
                    let mut query = self
                        .palette
                        .as_ref()
                        .map(Palette::model_query)
                        .unwrap_or_default();
                    query.pop();
                    self.update_model_filter(query);
                    return true;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Up => {
                self.move_palette(-1);
                return true;
            }
            KeyCode::Down => {
                self.move_palette(1);
                return true;
            }
            KeyCode::PageUp => {
                let page = self.palette_page_rows() as isize;
                self.move_palette_clamped(-page);
                return true;
            }
            KeyCode::PageDown => {
                let page = self.palette_page_rows() as isize;
                self.move_palette_clamped(page);
                return true;
            }
            KeyCode::Home => {
                let first = self
                    .palette
                    .as_ref()
                    .and_then(|palette| palette.items.iter().position(|item| !item.header))
                    .unwrap_or(0);
                self.set_palette_selected(first);
                return true;
            }
            KeyCode::End => {
                let last = self
                    .palette
                    .as_ref()
                    .and_then(|palette| palette.items.iter().rposition(|item| !item.header))
                    .unwrap_or(0);
                self.set_palette_selected(last);
                return true;
            }
            KeyCode::Esc => {
                let kind = self.palette.as_ref().map(|palette| palette.kind);
                let model_query = self
                    .palette
                    .as_ref()
                    .filter(|palette| {
                        matches!(palette.kind, PaletteKind::Models | PaletteKind::ModelScopes)
                    })
                    .map(Palette::model_query)
                    .unwrap_or_default();
                if !model_query.is_empty() {
                    self.update_model_filter(String::new());
                    self.dirty = true;
                    return true;
                }
                if kind == Some(PaletteKind::Models) {
                    let preferred = self.model_scope_provider.clone();
                    self.open_model_palette(preferred.as_deref());
                } else if kind == Some(PaletteKind::EditDiffStyles) {
                    self.open_settings_palette(Some("edit_diff_style"));
                } else {
                    self.palette = None;
                    if kind != Some(PaletteKind::Files) {
                        self.clear_input();
                    }
                }
                self.dirty = true;
                return true;
            }
            KeyCode::Tab => {
                if self
                    .palette
                    .as_ref()
                    .is_some_and(|palette| palette.kind == PaletteKind::Commands)
                {
                    self.complete_command();
                } else {
                    self.select_palette();
                }
                return true;
            }
            KeyCode::Enter => {
                self.select_palette();
                return true;
            }
            KeyCode::Char('a') | KeyCode::Char('A')
                if self
                    .palette
                    .as_ref()
                    .is_some_and(|palette| palette.kind == PaletteKind::Diff) =>
            {
                self.accept_selected_hunk();
                return true;
            }
            KeyCode::Char('r') | KeyCode::Char('R')
                if self
                    .palette
                    .as_ref()
                    .is_some_and(|palette| palette.kind == PaletteKind::Diff) =>
            {
                self.reject_selected_hunk();
                return true;
            }
            _ => {}
        }
        if matches!(
            self.palette.as_ref().map(|palette| palette.kind),
            Some(PaletteKind::Settings | PaletteKind::EditDiffStyles)
        ) {
            return true;
        }
        false
    }

    fn handle_composer_key(&mut self, key: &KeyEvent) {
        match key.code {
            KeyCode::Enter => {
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !self.transcript_scroll.is_latest()
                {
                    self.jump_to_latest();
                } else {
                    self.submit();
                }
            }
            KeyCode::Backspace => self.delete_backward(),
            KeyCode::Delete => self.delete_forward(),
            KeyCode::Left => self.move_cursor(-1, 0),
            KeyCode::Right => {
                if !(self.cursor == self.input.len() && self.complete_command()) {
                    self.move_cursor(1, 0);
                }
            }
            KeyCode::Up => {
                if cursor_on_first_row(&self.input, self.cursor, self.composer_width()) {
                    self.recall_previous();
                } else {
                    self.move_cursor(0, -1);
                }
            }
            KeyCode::Down => {
                if cursor_on_last_row(&self.input, self.cursor, self.composer_width()) {
                    self.recall_next();
                } else {
                    self.move_cursor(0, 1);
                }
            }
            KeyCode::Home => self.move_cursor_home(),
            KeyCode::End => self.move_cursor_end(),
            KeyCode::PageUp => {
                self.selection = None;
                self.transcript_scroll.up(10);
                self.dirty = true;
            }
            KeyCode::PageDown => {
                self.selection = None;
                self.transcript_scroll.down(10);
                self.dirty = true;
            }
            KeyCode::Esc => {
                let armed = std::mem::take(&mut self.quit_armed);
                if !self.transcript_scroll.is_latest() {
                    self.jump_to_latest();
                } else if self.active {
                    self.handle.abort();
                    self.state = "aborting";
                    self.dirty = true;
                } else if self.cancel_shell() {
                } else if !self.input.is_empty() || !self.draft_attachments.is_empty() {
                    self.clear_draft();
                    self.show_toast("input cleared · Ctrl+Z to undo".to_string());
                } else if armed {
                    self.quit = true;
                } else {
                    self.quit_armed = true;
                    self.show_toast("press Esc again to quit".to_string());
                }
            }
            KeyCode::Char(ch) => {
                let plain =
                    key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT;
                if !ch.is_ascii_control() && (plain || is_altgr(key.modifiers)) {
                    self.insert_char(ch);
                }
            }
            _ => {}
        }
    }
}

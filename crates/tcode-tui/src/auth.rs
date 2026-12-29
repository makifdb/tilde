//! Provider auth picker state, background auth requests and `/auth` handling.

use super::*;

#[derive(Debug, Clone)]
pub(crate) enum AuthPickRow {
    Header(&'static str),
    Provider {
        spec: &'static ProviderAuthSpec,
        authenticated: bool,
        detail: String,
    },
}

#[derive(Debug)]
pub(crate) struct AuthPicker {
    pub(crate) rows: Vec<AuthPickRow>,
    /// Index of a `Provider` row (headers are skipped by navigation).
    pub(crate) selected: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthReturn {
    Close,
    AuthPicker,
    Models,
}

#[derive(Debug)]
pub(crate) struct AuthKeyPrompt {
    pub(crate) provider: &'static ProviderAuthSpec,
    pub(crate) key: String,
    pub(crate) error: Option<String>,
    pub(crate) verifying: bool,
    pub(crate) submitted: bool,
    pub(crate) no_verify: bool,
    pub(crate) return_to: AuthReturn,
}

#[derive(Debug)]
pub(crate) enum AuthModal {
    Pick(AuthPicker),
    Key(AuthKeyPrompt),
}

pub(crate) struct AuthRequest {
    pub(crate) provider: &'static str,
    pub(crate) key: String,
    pub(crate) base_url: String,
    pub(crate) verify: bool,
    pub(crate) apply_to_current: bool,
    pub(crate) slot: Option<ProviderSlot>,
    pub(crate) store_mode: AuthStoreMode,
}

pub(crate) enum AuthOutcome {
    Rejected {
        provider: &'static str,
        status: u16,
        message: String,
    },
    Saved {
        provider: &'static str,
        display_name: &'static str,
        masked: String,
        path: PathBuf,
        backend: String,
        warning: Option<String>,
        applied: bool,
        api_key: String,
    },
    Failed {
        provider: &'static str,
        display_name: &'static str,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthModalAction {
    None,
    OpenKey(&'static ProviderAuthSpec),
    Logout(&'static str),
    CancelKey,
}

pub(crate) fn env_nonempty(env_var: &str) -> Option<String> {
    if env_var.is_empty() {
        return None;
    }
    std::env::var(env_var)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// Resolves the effective Fireworks key for the authenticated catalog after a
/// credential change (logout or account switch).
fn fireworks_catalog_key(auth: &TuiAuthConfig) -> Option<String> {
    let env_var = if auth.provider == "fireworks" {
        auth.env_var.as_str()
    } else {
        auth_spec("fireworks")
            .map(|spec| spec.env_var)
            .unwrap_or("FIREWORKS_API_KEY")
    };
    tcode_core::resolve_api_key_configured(
        "fireworks",
        env_var,
        auth.store_mode,
        auth.helper.as_deref(),
    )
    .ok()
    .flatten()
    .map(|resolved| resolved.key)
}

pub(crate) fn auth_status_badge(status: &ProviderStatus, current: bool) -> String {
    let mut badge = match (
        status.env_set,
        status.helper_set,
        status.stored_masked.as_deref(),
    ) {
        (true, _, Some(masked)) => format!("env {} overrides stored {masked}", status.env_var),
        (true, _, None) => format!("env {}", status.env_var),
        (false, true, Some(masked)) => format!("api_key_helper overrides stored {masked}"),
        (false, true, None) => "api_key_helper".to_string(),
        (false, false, Some(masked)) => format!("stored {masked}"),
        (false, false, None) => format!("not configured · {}", status.env_var),
    };
    if current {
        badge.push_str(" · current");
    }
    badge
}

pub(crate) fn auth_pick_rows(statuses: &[ProviderStatus], current: &str) -> Vec<AuthPickRow> {
    let mut authenticated = Vec::new();
    let mut missing = Vec::new();
    for status in statuses {
        let row = AuthPickRow::Provider {
            spec: status.spec,
            authenticated: status.is_authenticated(),
            detail: auth_status_badge(status, status.spec.id == current),
        };
        if status.is_authenticated() {
            authenticated.push(row);
        } else {
            missing.push(row);
        }
    }
    let mut rows = Vec::new();
    if !authenticated.is_empty() {
        rows.push(AuthPickRow::Header("Authenticated"));
        rows.extend(authenticated);
    }
    if !missing.is_empty() {
        rows.push(AuthPickRow::Header("Not configured"));
        rows.extend(missing);
    }
    rows
}

pub(crate) fn auth_pick_provider_indices(rows: &[AuthPickRow]) -> Vec<usize> {
    rows.iter()
        .enumerate()
        .filter_map(|(index, row)| matches!(row, AuthPickRow::Provider { .. }).then_some(index))
        .collect()
}

pub(crate) fn auth_pick_select(rows: &[AuthPickRow], preferred: Option<&str>) -> usize {
    let indices = auth_pick_provider_indices(rows);
    if indices.is_empty() {
        return 0;
    }
    if let Some(id) = preferred {
        for &index in &indices {
            if let AuthPickRow::Provider { spec, .. } = &rows[index] {
                if spec.id == id {
                    return index;
                }
            }
        }
    }
    indices[0]
}

pub(crate) fn auth_pick_move(picker: &mut AuthPicker, delta: isize) {
    let indices = auth_pick_provider_indices(&picker.rows);
    if indices.is_empty() {
        return;
    }
    let position = indices
        .iter()
        .position(|index| *index == picker.selected)
        .unwrap_or(0);
    let next = (position as isize + delta).rem_euclid(indices.len() as isize) as usize;
    picker.selected = indices[next];
}

pub(crate) fn auth_pick_selected_spec(picker: &AuthPicker) -> Option<&'static ProviderAuthSpec> {
    match picker.rows.get(picker.selected)? {
        AuthPickRow::Provider { spec, .. } => Some(*spec),
        AuthPickRow::Header(_) => None,
    }
}

pub(crate) fn render_auth_modal(frame: &mut Frame, area: Rect, modal: &AuthModal, spinner: &str) {
    if area.height < 3 || area.width < 8 {
        return;
    }
    let inner_width = area.width.saturating_sub(2) as usize;
    let (title, lines): (String, Vec<Line>) = match modal {
        AuthModal::Pick(picker) => {
            let mut lines = Vec::new();
            for (index, row) in picker.rows.iter().enumerate() {
                match row {
                    AuthPickRow::Header(header) => lines.push(Line::from(Span::styled(
                        format!(" {header}"),
                        theme::warn(),
                    ))),
                    AuthPickRow::Provider {
                        spec,
                        authenticated,
                        detail,
                    } => {
                        let selected = index == picker.selected;
                        let base = if selected {
                            theme::selected()
                        } else {
                            Style::default()
                        };
                        let detail_style = if selected { base } else { theme::muted() };
                        let marker = if selected { " › " } else { "   " };
                        let dot = if *authenticated { "● " } else { "○ " };
                        let label = format!("{dot}{} ", spec.display_name);
                        let used = 3
                            + UnicodeWidthStr::width(label.as_str())
                            + UnicodeWidthStr::width(detail.as_str());
                        let padding = inner_width.saturating_sub(used);
                        let mut spans = vec![
                            Span::styled(marker.to_string(), base),
                            Span::styled(label, base),
                            Span::styled(detail.clone(), detail_style),
                        ];
                        if padding > 0 {
                            spans.push(Span::styled(" ".repeat(padding), base));
                        }
                        lines.push(Line::from(spans));
                    }
                }
            }
            (
                " Authentication · ↑/↓ select · Enter login · d logout · Esc ".to_string(),
                lines,
            )
        }
        AuthModal::Key(prompt) => {
            let mut lines = Vec::new();
            lines.push(Line::from(vec![
                Span::styled(" Create a key: ", theme::muted()),
                Span::styled(prompt.provider.key_url.to_string(), theme::accent()),
            ]));
            let masked = "•".repeat(prompt.key.chars().count());
            lines.push(Line::from(vec![
                Span::styled(
                    format!(" {} API key: ", prompt.provider.display_name),
                    theme::muted(),
                ),
                Span::styled(format!("{masked}▌"), Style::default()),
            ]));
            if let Some(error) = &prompt.error {
                lines.push(Line::from(Span::styled(
                    format!(" ✕ {}", truncate_text(error, inner_width.saturating_sub(4))),
                    theme::error(),
                )));
            } else if prompt.verifying {
                lines.push(Line::from(Span::styled(
                    format!(" {spinner} verifying key…"),
                    theme::accent(),
                )));
            } else {
                lines.push(Line::from(Span::styled(
                    " Ctrl+O open in browser · paste key · Enter save",
                    theme::muted(),
                )));
            }
            (
                format!(
                    " Authentication · {} · Esc cancel ",
                    prompt.provider.display_name
                ),
                lines,
            )
        }
    };
    let height = (lines.len() as u16 + 2).min(area.height);
    let modal_area = Rect::new(
        area.x,
        area.y + area.height.saturating_sub(height),
        area.width,
        height,
    );
    frame.render_widget(Clear, modal_area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::accent())
        .title(title);
    let paragraph = Paragraph::new(Text::from(lines)).block(block);
    frame.render_widget(paragraph, modal_area);
}

/// Fetches OpenCode Go limits. Key lookup may block on the system keyring.
pub(crate) fn spawn_plan_usage(auth: TuiAuthConfig, tx: mpsc::UnboundedSender<PlanUsage>) {
    tokio::spawn(async move {
        let base_url = auth.base_url.clone();
        let key = tokio::task::spawn_blocking(move || {
            tcode_core::auth::resolve_api_key_configured(
                &auth.provider,
                &auth.env_var,
                auth.store_mode,
                auth.helper.as_deref(),
            )
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|key| key);
        let usage = match key {
            Ok(Some(key)) => tcode_providers::opencode::fetch_go_usage(&base_url, &key.key).await,
            Ok(None) => Err("no API key".to_string()),
            Err(error) => Err(error),
        };
        let _ = tx.send(usage);
    });
}

pub(crate) fn spawn_auth_request(request: AuthRequest, tx: mpsc::UnboundedSender<AuthOutcome>) {
    tokio::spawn(async move {
        let outcome = process_auth_request(request).await;
        let _ = tx.send(outcome);
    });
}

pub(crate) async fn process_auth_request(request: AuthRequest) -> AuthOutcome {
    process_auth_request_at(request, None).await
}

pub(crate) async fn process_auth_request_at(
    request: AuthRequest,
    path: Option<&Path>,
) -> AuthOutcome {
    let Some(spec) = auth_spec(request.provider) else {
        return AuthOutcome::Failed {
            provider: request.provider,
            display_name: request.provider,
            message: "unknown provider".to_string(),
        };
    };
    let mut warnings = Vec::new();
    if request.verify {
        match verify_api_key(spec, &request.base_url, &request.key).await {
            VerifyOutcome::Verified { .. } => {}
            VerifyOutcome::Rejected { status, message } => {
                return AuthOutcome::Rejected {
                    provider: spec.id,
                    status,
                    message,
                };
            }
            VerifyOutcome::Unverified { reason } => {
                warnings.push(format!("could not verify key ({reason})"));
            }
        }
    }
    let loaded = match path {
        Some(path) => CredentialStore::load(path),
        None => CredentialStore::load_default_with(request.store_mode),
    };
    let mut store = match loaded {
        Ok(store) => store,
        Err(error) => {
            return AuthOutcome::Failed {
                provider: spec.id,
                display_name: spec.display_name,
                message: format!("auth store: {error}"),
            };
        }
    };
    if let Err(error) = store.set_api_key(spec.id, &request.key) {
        return AuthOutcome::Failed {
            provider: spec.id,
            display_name: spec.display_name,
            message: format!("cannot save API key: {error}"),
        };
    }
    let path = store.path().to_path_buf();
    let backend = store.backend_label().to_string();
    let masked = mask_key(&request.key);
    let mut applied = false;
    if request.apply_to_current {
        match build_api_key_provider(spec.id, &request.base_url, &request.key) {
            Ok(provider) => {
                if let Some(slot) = &request.slot {
                    slot.replace(provider);
                    applied = true;
                } else {
                    warnings.push("saved, but the session provider cannot be switched".to_string());
                }
            }
            Err(error) => warnings.push(format!(
                "saved, but could not switch the session provider: {error}"
            )),
        }
    }
    AuthOutcome::Saved {
        provider: spec.id,
        display_name: spec.display_name,
        masked,
        path,
        backend,
        warning: (!warnings.is_empty()).then(|| warnings.join("; ")),
        applied,
        api_key: request.key,
    }
}

impl App {
    pub(crate) fn auth_verifying(&self) -> bool {
        matches!(
            &self.auth_modal,
            Some(AuthModal::Key(prompt)) if prompt.verifying
        )
    }

    pub(crate) fn auth_status_text(&self) -> String {
        let Some(auth) = self.auth.as_ref() else {
            return "auth is unavailable in this session".to_string();
        };
        let statuses = match provider_statuses_configured(
            Some(&auth.provider),
            Some(&auth.env_var),
            auth.store_mode,
            auth.helper.as_deref(),
        ) {
            Ok(statuses) => statuses,
            Err(error) => return format!("auth status failed: {error}"),
        };
        let mut out = String::new();
        let authenticated: Vec<&ProviderStatus> = statuses
            .iter()
            .filter(|status| status.is_authenticated())
            .collect();
        if !authenticated.is_empty() {
            out.push_str("authenticated:\n");
            for status in authenticated {
                out.push_str(&format!(
                    "  ● {}  {}\n",
                    status.spec.display_name,
                    auth_status_badge(status, status.spec.id == auth.provider)
                ));
            }
        }
        let missing: Vec<&ProviderStatus> = statuses
            .iter()
            .filter(|status| !status.is_authenticated())
            .collect();
        if !missing.is_empty() {
            out.push_str("not configured:\n");
            for status in missing {
                out.push_str(&format!(
                    "  ○ {}  {}\n",
                    status.spec.display_name,
                    auth_status_badge(status, status.spec.id == auth.provider)
                ));
            }
        }
        if let Some(path) = tcode_core::auth::auth_file_path() {
            out.push_str(&format!("auth file: {}\n", path.display()));
        }
        out.push_str("use /auth to connect a provider");
        out.trim_end().to_string()
    }

    pub(crate) fn rebuild_auth_picker(&mut self, preferred: Option<&str>) {
        let Some(auth) = self.auth.clone() else {
            self.auth_modal = None;
            return;
        };
        match provider_statuses_configured(
            Some(&auth.provider),
            Some(&auth.env_var),
            auth.store_mode,
            auth.helper.as_deref(),
        ) {
            Ok(statuses) => {
                let rows = auth_pick_rows(&statuses, &auth.provider);
                let selected = auth_pick_select(&rows, preferred.or(Some(&auth.provider)));
                self.auth_modal = Some(AuthModal::Pick(AuthPicker { rows, selected }));
                self.dirty = true;
            }
            Err(error) => {
                self.auth_modal = None;
                self.push_local(&format!("auth status failed: {error}"));
            }
        }
    }

    pub(crate) fn open_auth_picker(&mut self) {
        if self.active {
            self.push_local("abort the active run first (Esc)");
            return;
        }
        if self.auth.is_none() {
            self.push_local("auth is unavailable in this session");
            return;
        }
        self.palette = None;
        self.rebuild_auth_picker(None);
    }

    pub(crate) fn open_auth_key(
        &mut self,
        spec: &'static ProviderAuthSpec,
        no_browser: bool,
        no_verify: bool,
        return_to: AuthReturn,
    ) {
        if !no_browser {
            open_browser(spec.key_url);
        }
        self.palette = None;
        self.auth_modal = Some(AuthModal::Key(AuthKeyPrompt {
            provider: spec,
            key: String::new(),
            error: None,
            verifying: false,
            submitted: false,
            no_verify,
            return_to,
        }));
        self.dirty = true;
    }

    pub(crate) fn auth_logout(&mut self, target: Option<&str>) {
        let Some(auth) = self.auth.clone() else {
            self.push_local("auth is unavailable in this session");
            return;
        };
        let spec = match target {
            Some(id) => match auth_spec(id) {
                Some(spec) => spec,
                None => {
                    self.push_local(&format!("unknown provider {id:?}"));
                    return;
                }
            },
            None => match auth_spec(&auth.provider) {
                Some(spec) => spec,
                None => {
                    self.push_local(&format!(
                        "current provider {} has no API-key auth; pass a provider: /auth logout deepseek",
                        auth.provider
                    ));
                    return;
                }
            },
        };
        let mut store = match CredentialStore::load_default_with(auth.store_mode) {
            Ok(store) => store,
            Err(error) => {
                self.push_local(&format!("auth store: {error}"));
                return;
            }
        };
        let removed = match store.remove(spec.id) {
            Ok(removed) => removed,
            Err(error) => {
                self.push_local(&format!("cannot remove stored key: {error}"));
                return;
            }
        };
        if spec.id == "fireworks" {
            let key = fireworks_catalog_key(&auth);
            if let Some(catalog) = self.catalog.as_mut() {
                catalog.fireworks = key.map(tcode_core::FireworksCatalogConfig::new);
            }
        }
        let env_var = if spec.id == auth.provider {
            auth.env_var.as_str()
        } else {
            spec.env_var
        };
        let env_key = env_nonempty(env_var);
        let mut text = if removed {
            format!("removed stored {} credential", spec.display_name)
        } else {
            format!("no stored credential for {}", spec.display_name)
        };
        if spec.id == auth.provider && auth.hot_swap {
            match tcode_core::resolve_api_key_configured(
                &auth.provider,
                &auth.env_var,
                auth.store_mode,
                auth.helper.as_deref(),
            ) {
                Ok(Some(resolved)) => {
                    match build_api_key_provider(&auth.provider, &auth.base_url, &resolved.key) {
                        Ok(provider) => {
                            auth.slot.replace(provider);
                            text.push_str("; next turn uses the remaining credential");
                        }
                        Err(error) => {
                            text.push_str(&format!("; could not rebuild provider: {error}"))
                        }
                    }
                }
                Ok(None) => {
                    auth.slot.replace(unconfigured_provider(&auth.provider));
                    text.push_str(&format!("; next turn needs /auth login {}", auth.provider));
                }
                Err(error) => {
                    text.push_str(&format!("; cannot resolve remaining credential: {error}"));
                }
            }
        } else if spec.id == auth.provider {
            if removed {
                text.push_str("; restart to apply");
            }
            if env_key.is_some() {
                text.push_str(&format!("; {env_var} is still set"));
            }
        } else if env_key.is_some() {
            text.push_str(&format!("; {env_var} is still set and remains effective"));
        }
        let preferred = self.auth_modal.as_ref().and_then(|modal| match modal {
            AuthModal::Pick(picker) => auth_pick_selected_spec(picker).map(|spec| spec.id),
            AuthModal::Key(_) => None,
        });
        if matches!(self.auth_modal, Some(AuthModal::Pick(_))) {
            self.rebuild_auth_picker(preferred.or(Some(spec.id)));
        }
        self.push_local(&text);
    }

    pub(crate) fn take_auth_request(&mut self) -> Option<AuthRequest> {
        let auth = self.auth.as_ref()?;
        let auth_provider = auth.provider.clone();
        let auth_base_url = auth.base_url.clone();
        let hot_swap = auth.hot_swap;
        let slot = auth.slot.clone();
        let prompt = match self.auth_modal.as_mut()? {
            AuthModal::Key(prompt) => prompt,
            AuthModal::Pick(_) => return None,
        };
        if !prompt.verifying || prompt.submitted {
            return None;
        }
        prompt.submitted = true;
        let spec = prompt.provider;
        let is_current = spec.id == auth_provider;
        let apply_to_current = is_current && hot_swap;
        Some(AuthRequest {
            provider: spec.id,
            key: prompt.key.clone(),
            base_url: if is_current {
                auth_base_url
            } else {
                spec.default_base_url.to_string()
            },
            verify: !prompt.no_verify,
            apply_to_current,
            slot: apply_to_current.then_some(slot),
            store_mode: auth.store_mode,
        })
    }

    pub(crate) fn on_auth_outcome(&mut self, outcome: AuthOutcome) {
        match outcome {
            AuthOutcome::Rejected {
                provider,
                status,
                message,
            } => {
                if let Some(AuthModal::Key(prompt)) = self.auth_modal.as_mut() {
                    if prompt.provider.id == provider {
                        prompt.verifying = false;
                        prompt.submitted = false;
                        prompt.error = Some(format!("key rejected (HTTP {status}): {message}"));
                    }
                } else {
                    self.push_notice(&format!("✕ key rejected (HTTP {status}): {message}"));
                }
            }
            AuthOutcome::Failed {
                provider,
                display_name,
                message,
            } => {
                if let Some(AuthModal::Key(prompt)) = self.auth_modal.as_mut() {
                    if prompt.provider.id == provider {
                        prompt.verifying = false;
                        prompt.submitted = false;
                        prompt.error = Some(message);
                    }
                } else {
                    self.push_notice(&format!("✕ {display_name}: {message}"));
                }
            }
            AuthOutcome::Saved {
                provider,
                display_name,
                masked,
                path,
                backend,
                warning,
                applied,
                api_key,
            } => {
                let current_provider = self
                    .auth
                    .as_ref()
                    .map(|auth| auth.provider.clone())
                    .unwrap_or_else(|| self.provider.clone());
                let return_to_models = matches!(
                    &self.auth_modal,
                    Some(AuthModal::Key(prompt))
                        if prompt.provider.id == provider && prompt.return_to == AuthReturn::Models
                );
                if matches!(
                    &self.auth_modal,
                    Some(AuthModal::Key(prompt)) if prompt.provider.id == provider
                ) {
                    self.auth_modal = None;
                }
                if matches!(
                    provider,
                    "openrouter" | "opengateway" | "flyrouter" | "opencode"
                ) {
                    let mut request_refresh = false;
                    if let Some(catalog) = self.catalog.as_mut() {
                        let base_url = match provider {
                            "openrouter" => &mut catalog.openrouter_base_url,
                            "opengateway" => &mut catalog.opengateway_base_url,
                            "flyrouter" => &mut catalog.flyrouter_base_url,
                            _ => &mut catalog.opencode_base_url,
                        };
                        if base_url.is_none() {
                            *base_url =
                                auth_spec(provider).map(|spec| spec.default_base_url.to_string());
                        }
                        request_refresh = !catalog.offline;
                    }
                    if request_refresh {
                        self.catalog_refresh_request = Some(CatalogRefreshReason::AuthSaved);
                    }
                }
                if provider == "fireworks" {
                    let mut request_refresh = false;
                    if let Some(catalog) = self.catalog.as_mut() {
                        if api_key.trim().is_empty() {
                            catalog.fireworks = None;
                        } else {
                            catalog.fireworks =
                                Some(tcode_core::FireworksCatalogConfig::new(api_key));
                            request_refresh = !catalog.offline;
                        }
                    }
                    if request_refresh {
                        self.catalog_refresh_request = Some(CatalogRefreshReason::AuthSaved);
                    }
                }
                let location = if backend == "file" {
                    path.display().to_string()
                } else {
                    backend
                };
                let mut text = format!("✓ Saved {display_name} key · {masked} · {location}");
                if applied {
                    text.push_str(" · next turn uses it");
                } else if provider == current_provider {
                    text.push_str(" · restart to use it");
                } else {
                    text.push_str(&format!(
                        " · start a session with --provider {provider} to use it"
                    ));
                }
                if let Some(warning) = warning {
                    text.push_str(&format!("\nwarning: {warning}"));
                }
                self.push_notice(&text);
                if return_to_models {
                    self.open_model_list(Some(provider));
                }
            }
        }
        self.dirty = true;
    }

    pub(crate) fn handle_auth_modal_event(&mut self, event: Event) {
        let Some(mut modal) = self.auth_modal.take() else {
            return;
        };
        let mut restore = true;
        let mut action = AuthModalAction::None;
        match &mut modal {
            AuthModal::Pick(picker) => {
                if let Event::Key(key) = event {
                    if key.kind == KeyEventKind::Press {
                        let control = key.modifiers.contains(KeyModifiers::CONTROL);
                        match key.code {
                            KeyCode::Up => auth_pick_move(picker, -1),
                            KeyCode::Down => auth_pick_move(picker, 1),
                            KeyCode::Enter => {
                                if let Some(spec) = auth_pick_selected_spec(picker) {
                                    action = AuthModalAction::OpenKey(spec);
                                    restore = false;
                                }
                            }
                            KeyCode::Char('d') | KeyCode::Char('D') | KeyCode::Delete
                                if !control =>
                            {
                                if let Some(spec) = auth_pick_selected_spec(picker) {
                                    action = AuthModalAction::Logout(spec.id);
                                }
                            }
                            KeyCode::Esc => restore = false,
                            KeyCode::Char('c') if control => restore = false,
                            _ => {}
                        }
                    }
                }
            }
            AuthModal::Key(prompt) => {
                if !prompt.verifying {
                    match event {
                        Event::Key(key) if key.kind == KeyEventKind::Press => {
                            let control = key.modifiers.contains(KeyModifiers::CONTROL);
                            match key.code {
                                KeyCode::Char('c') if control => {
                                    restore = false;
                                    action = AuthModalAction::CancelKey;
                                }
                                KeyCode::Esc => {
                                    restore = false;
                                    action = AuthModalAction::CancelKey;
                                }
                                KeyCode::Char('o') if control => {
                                    open_browser(prompt.provider.key_url);
                                }
                                KeyCode::Char('u') if control => {
                                    prompt.key.clear();
                                    prompt.error = None;
                                }
                                KeyCode::Enter => {
                                    let trimmed = prompt.key.trim().to_string();
                                    if trimmed.is_empty() {
                                        prompt.error = Some("paste an API key first".to_string());
                                    } else {
                                        prompt.key = trimmed;
                                        prompt.error = None;
                                        prompt.verifying = true;
                                        prompt.submitted = false;
                                        self.dirty = true;
                                    }
                                }
                                KeyCode::Backspace => {
                                    prompt.key.pop();
                                    prompt.error = None;
                                }
                                KeyCode::Char(ch)
                                    if !control && !ch.is_control() && !ch.is_whitespace() =>
                                {
                                    prompt.key.push(ch);
                                    prompt.error = None;
                                }
                                _ => {}
                            }
                        }
                        Event::Paste(text) => {
                            for ch in text.chars() {
                                if !ch.is_control() && !ch.is_whitespace() {
                                    prompt.key.push(ch);
                                }
                            }
                            prompt.error = None;
                        }
                        _ => {}
                    }
                }
            }
        }
        let cancel_return = match action {
            AuthModalAction::CancelKey => match &modal {
                AuthModal::Key(prompt) => match prompt.return_to {
                    AuthReturn::AuthPicker | AuthReturn::Models => {
                        Some((prompt.provider.id, prompt.return_to))
                    }
                    AuthReturn::Close => None,
                },
                _ => None,
            },
            _ => None,
        };
        if restore {
            self.auth_modal = Some(modal);
        }
        match action {
            AuthModalAction::OpenKey(spec) => {
                self.open_auth_key(spec, false, false, AuthReturn::AuthPicker)
            }
            AuthModalAction::Logout(id) => self.auth_logout(Some(id)),
            AuthModalAction::CancelKey => match cancel_return {
                Some((provider, AuthReturn::AuthPicker)) => {
                    self.rebuild_auth_picker(Some(provider))
                }
                Some((provider, AuthReturn::Models)) => self.open_model_palette(Some(provider)),
                _ => self.auth_modal = None,
            },
            AuthModalAction::None => {}
        }
        self.dirty = true;
    }

    pub(crate) fn handle_auth_command(&mut self, text: &str) {
        let args = text.strip_prefix("/auth").unwrap_or("").trim();
        if args.is_empty() {
            self.open_auth_picker();
            return;
        }
        let tokens: Vec<&str> = args.split_whitespace().collect();
        match tokens[0] {
            "status" => {
                if tokens.len() > 1 {
                    self.push_local("usage: /auth status");
                } else {
                    let status = self.auth_status_text();
                    self.push_local(&status);
                }
            }
            "login" => {
                if self.active {
                    self.push_local("abort the active run first (Esc)");
                    return;
                }
                let mut provider: Option<&str> = None;
                let mut no_browser = false;
                let mut no_verify = false;
                for token in &tokens[1..] {
                    match *token {
                        "--no-browser" => no_browser = true,
                        "--no-verify" => no_verify = true,
                        other if other.starts_with('-') => {
                            self.push_local(&format!(
                                "unknown flag: {other}\nusage: /auth login [provider] [--no-browser] [--no-verify]"
                            ));
                            return;
                        }
                        other => {
                            if provider.is_some() {
                                self.push_local(
                                    "usage: /auth login [provider] [--no-browser] [--no-verify]",
                                );
                                return;
                            }
                            provider = Some(other);
                        }
                    }
                }
                let Some(auth) = self.auth.as_ref() else {
                    self.push_local("auth is unavailable in this session");
                    return;
                };
                let spec = match provider {
                    Some(id) => match auth_spec(id) {
                        Some(spec) => spec,
                        None => {
                            let ids: Vec<&str> = tcode_providers::auth::PROVIDER_AUTH_SPECS
                                .iter()
                                .map(|spec| spec.id)
                                .collect();
                            self.push_local(&format!(
                                "unknown provider {id:?}; use one of: {}",
                                ids.join(", ")
                            ));
                            return;
                        }
                    },
                    None => match auth_spec(&auth.provider) {
                        Some(spec) => spec,
                        None => {
                            self.push_local(&format!(
                                "current provider {} has no API-key auth; pass a provider: /auth login deepseek",
                                auth.provider
                            ));
                            return;
                        }
                    },
                };
                self.open_auth_key(spec, no_browser, no_verify, AuthReturn::Close);
            }
            "logout" => {
                if self.active {
                    self.push_local("abort the active run first (Esc)");
                    return;
                }
                let mut provider: Option<&str> = None;
                for token in &tokens[1..] {
                    if token.starts_with('-') || provider.is_some() {
                        self.push_local("usage: /auth logout [provider]");
                        return;
                    }
                    provider = Some(token);
                }
                self.auth_logout(provider);
            }
            "accounts" => {
                if tokens.len() > 2 {
                    self.push_local("usage: /auth accounts [provider]");
                    return;
                }
                let Some(auth) = self.auth.as_ref() else {
                    self.push_local("auth is unavailable in this session");
                    return;
                };
                let store = match CredentialStore::load_default_with(auth.store_mode) {
                    Ok(store) => store,
                    Err(error) => {
                        self.push_local(&format!("auth store: {error}"));
                        return;
                    }
                };
                let specs: Vec<&'static ProviderAuthSpec> = match tokens.get(1) {
                    Some(id) => match auth_spec(id) {
                        Some(spec) => vec![spec],
                        None => {
                            self.push_local(&format!("unknown provider {id:?}"));
                            return;
                        }
                    },
                    None => tcode_providers::auth::PROVIDER_AUTH_SPECS.iter().collect(),
                };
                let mut out = String::new();
                for spec in specs {
                    let accounts = match store.accounts(spec.id) {
                        Ok(accounts) => accounts,
                        Err(error) => {
                            self.push_local(&format!("auth store: {error}"));
                            return;
                        }
                    };
                    let Some(accounts) = accounts else {
                        continue;
                    };
                    out.push_str(&format!("{} ({})\n", spec.id, store.backend_label()));
                    for (label, stored) in &accounts.accounts {
                        out.push_str(&format!(
                            "  {} {:<16} {}\n",
                            if *label == accounts.active { "●" } else { "○" },
                            label,
                            mask_key(stored.api_key())
                        ));
                    }
                }
                if out.is_empty() {
                    out.push_str("no stored accounts");
                }
                self.push_local(out.trim_end());
            }
            "use" => {
                if self.active {
                    self.push_local("abort the active run first (Esc)");
                    return;
                }
                if tokens.len() != 3 {
                    self.push_local("usage: /auth use <provider> <label>");
                    return;
                }
                let Some(auth) = self.auth.clone() else {
                    self.push_local("auth is unavailable in this session");
                    return;
                };
                let Some(spec) = auth_spec(tokens[1]) else {
                    self.push_local(&format!("unknown provider {:?}", tokens[1]));
                    return;
                };
                let mut store = match CredentialStore::load_default_with(auth.store_mode) {
                    Ok(store) => store,
                    Err(error) => {
                        self.push_local(&format!("auth store: {error}"));
                        return;
                    }
                };
                if let Err(error) = store.activate_account(spec.id, tokens[2]) {
                    self.push_local(&error);
                    return;
                }
                let mut text = format!("active {} account: {}", spec.id, tokens[2]);
                if spec.id == "fireworks" {
                    let key = fireworks_catalog_key(&auth);
                    let mut request_refresh = false;
                    if let Some(catalog) = self.catalog.as_mut() {
                        catalog.fireworks = key.map(tcode_core::FireworksCatalogConfig::new);
                        request_refresh = catalog.fireworks.is_some() && !catalog.offline;
                    }
                    if request_refresh {
                        self.catalog_refresh_request = Some(CatalogRefreshReason::AuthSaved);
                    }
                }
                if spec.id == auth.provider && auth.hot_swap {
                    match tcode_core::resolve_api_key_configured(
                        &auth.provider,
                        &auth.env_var,
                        auth.store_mode,
                        auth.helper.as_deref(),
                    ) {
                        Ok(Some(resolved)) => match build_api_key_provider(
                            &auth.provider,
                            &auth.base_url,
                            &resolved.key,
                        ) {
                            Ok(provider) => {
                                auth.slot.replace(provider);
                                text.push_str(" · next turn uses it");
                            }
                            Err(error) => {
                                text.push_str(&format!(" · could not rebuild provider: {error}"));
                            }
                        },
                        Ok(None) => {
                            auth.slot.replace(unconfigured_provider(&auth.provider));
                            text.push_str(" · no effective key remains");
                        }
                        Err(error) => {
                            text.push_str(&format!(" · cannot resolve credential: {error}"));
                        }
                    }
                } else if spec.id == auth.provider {
                    text.push_str(" · restart to use it");
                }
                self.push_local(&text);
            }
            _ => self.push_local(
                "usage: /auth [status|accounts] · /auth login [provider] · /auth logout [provider] · /auth use <provider> <label>",
            ),
        }
    }

    pub(crate) fn render_auth_footer(&self, frame: &mut Frame, area: Rect) {
        let text = if self.auth_verifying() {
            " authentication: verifying key…"
        } else {
            " authentication modal — Esc closes"
        };
        render_modal_footer(frame, area, text);
    }
}

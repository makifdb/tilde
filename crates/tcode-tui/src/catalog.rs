//! Model catalog state for the TUI: refresh requests and outcomes, the
//! snapshot the pickers render from, and the `/models` picker item builders.

use super::*;
use tcode_providers::catalog::{refresh_catalog, CatalogRefreshOutcome, CatalogRefreshReport};

/// Why a catalog refresh was started; decides whether its success line is
/// worth a transcript notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CatalogRefreshReason {
    /// The catalog is missing or stale at launch.
    Startup,
    /// The user ran `/models refresh`.
    Command,
    /// A provider key was just saved and its catalog is now reachable.
    AuthSaved,
}

impl CatalogRefreshReason {
    /// Only refreshes the user asked for report their success line; failures
    /// and warnings surface regardless.
    fn announce(self) -> bool {
        !matches!(self, Self::Startup)
    }
}

#[derive(Debug)]
pub(crate) enum CatalogOutcome {
    Refreshed {
        report: CatalogRefreshReport,
        reason: CatalogRefreshReason,
    },
}

pub(crate) fn catalog_refresh_needed(options: &CatalogOptions, snapshot: &CatalogSnapshot) -> bool {
    if options.offline {
        return false;
    }
    let missing = |provider: &str, base_url: &Option<String>| {
        base_url.is_some()
            && !snapshot
                .models
                .iter()
                .any(|model| model.provider == provider)
    };
    snapshot.meta.stale
        || missing("openrouter", &options.openrouter_base_url)
        || missing("opengateway", &options.opengateway_base_url)
        || missing("flyrouter", &options.flyrouter_base_url)
        || missing("opencode", &options.opencode_base_url)
        || (options.fireworks.is_some()
            && !snapshot
                .models
                .iter()
                .any(|model| model.provider == "fireworks"))
}

pub(crate) fn spawn_catalog_refresh(
    options: CatalogOptions,
    tx: mpsc::UnboundedSender<CatalogOutcome>,
    reason: CatalogRefreshReason,
) {
    tokio::spawn(async move {
        let report = refresh_catalog(&options).await;
        let _ = tx.send(CatalogOutcome::Refreshed { report, reason });
    });
}

pub(crate) fn provider_label(provider: &str) -> String {
    auth_spec(provider)
        .map(|spec| spec.display_name.to_string())
        .unwrap_or_else(|| provider.to_string())
}

pub(crate) fn catalog_subtitle(snapshot: &CatalogSnapshot) -> String {
    let age = tcode_core::catalog_age_label(snapshot.meta.fetched_at, tcode_core::now_secs());
    let mut subtitle = format!("catalog {} · fetched {age}", snapshot.meta.source);
    if snapshot.meta.offline {
        subtitle.push_str(" · offline");
    }
    if snapshot.meta.stale {
        subtitle.push_str(" · stale");
    }
    subtitle
}

pub(crate) fn split_model_ref(value: &str) -> Option<(&str, &str)> {
    let (provider, id) = value.split_once('/')?;
    (!provider.is_empty() && !id.is_empty()).then_some((provider, id))
}

pub(crate) fn remember_recent_model(recent: &mut Vec<String>, provider: &str, id: &str) {
    let entry = format!("{provider}/{id}");
    recent.retain(|item| item != &entry);
    recent.insert(0, entry);
    recent.truncate(tcode_core::RECENT_MODELS_MAX);
}

fn model_detail(model: &tcode_core::ModelInfo) -> String {
    let mut detail = format!(
        "{} · {} ctx · off-peak {}",
        model.name,
        model.context_label(),
        model.off_peak_label()
    );
    if let Some(status) = model.status.as_deref() {
        detail.push_str(&format!(" · {status}"));
    }
    if !model.updated.is_empty() {
        detail.push_str(&format!(" · {}", model.updated));
    }
    detail
}

fn model_list_item(
    model: &tcode_core::ModelInfo,
    show_provider: bool,
    is_current: bool,
) -> PaletteItem {
    let label = if show_provider {
        format!(
            "{}{}/{}",
            if is_current { "● " } else { "  " },
            model.provider,
            model.id
        )
    } else {
        format!("{}{}", if is_current { "● " } else { "  " }, model.id)
    };
    PaletteItem {
        label,
        detail: model_detail(model),
        value: model_choice_value(&model.provider, &model.id),
        header: false,
    }
}

pub(crate) fn model_scope_items(
    models: &[tcode_core::ModelInfo],
    current_provider: &str,
    current_model: &str,
    authenticated: &BTreeMap<String, bool>,
    recent: &[String],
) -> (Vec<PaletteItem>, usize) {
    let current_catalog = tcode_core::catalog_provider(current_provider);
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for model in models {
        *counts.entry(model.provider.as_str()).or_default() += 1;
    }
    let is_authenticated = |provider: &str| authenticated.get(provider).copied().unwrap_or(false);
    let auth_total: usize = counts
        .iter()
        .filter(|(provider, _)| is_authenticated(provider))
        .map(|(_, count)| *count)
        .sum();
    let auth_provider_count = counts
        .keys()
        .filter(|provider| is_authenticated(provider))
        .count();
    let mut items = Vec::with_capacity(counts.len() + 6);
    let mut recent_rows = Vec::new();
    let mut seen: Vec<(&str, &str)> = Vec::new();
    for entry in recent {
        let Some((provider, id)) = split_model_ref(entry) else {
            continue;
        };
        if !is_authenticated(provider)
            || seen
                .iter()
                .any(|(seen_provider, seen_id)| *seen_provider == provider && *seen_id == id)
        {
            continue;
        }
        let Some(model) = models
            .iter()
            .find(|model| model.provider == provider && model.id == id)
        else {
            continue;
        };
        seen.push((provider, id));
        recent_rows.push(model_list_item(
            model,
            true,
            model.provider == current_catalog && model.id == current_model,
        ));
    }
    if !recent_rows.is_empty() {
        items.push(PaletteItem::header("Recent"));
        items.extend(recent_rows);
    }
    let all_selected = items.len();
    items.push(PaletteItem {
        label: "  All models".to_string(),
        detail: format!(
            "{auth_total} model{} · {auth_provider_count} provider{}",
            if auth_total == 1 { "" } else { "s" },
            if auth_provider_count == 1 { "" } else { "s" }
        ),
        value: String::new(),
        header: false,
    });
    let mut authenticated_rows = Vec::new();
    let mut missing_rows = Vec::new();
    for (provider, count) in counts {
        let is_current = provider == current_catalog;
        let is_authed = is_authenticated(provider);
        let display = provider_label(provider);
        let models_label = format!("{count} model{}", if count == 1 { "" } else { "s" });
        let mut detail = if display == provider {
            models_label
        } else {
            format!("{provider} · {models_label}")
        };
        if is_current {
            detail.push_str(" · current");
        }
        if !is_authed {
            detail.push_str(" · Enter to connect");
        }
        let item = PaletteItem {
            label: format!("{}{}", if is_authed { "● " } else { "○ " }, display),
            detail,
            value: provider.to_string(),
            header: false,
        };
        if is_authed {
            authenticated_rows.push(item);
        } else {
            missing_rows.push(item);
        }
    }
    if !authenticated_rows.is_empty() {
        items.push(PaletteItem::header("Authenticated"));
        items.extend(authenticated_rows);
    }
    if !missing_rows.is_empty() {
        items.push(PaletteItem::header("Not configured"));
        items.extend(missing_rows);
    }
    (items, all_selected)
}

pub(crate) fn model_list_items<'a>(
    models: impl IntoIterator<Item = &'a tcode_core::ModelInfo>,
    show_provider: bool,
    current_provider: &str,
    current_model: &str,
    recent: &[String],
) -> (Vec<PaletteItem>, usize) {
    let current_catalog = tcode_core::catalog_provider(current_provider);
    let models: Vec<&tcode_core::ModelInfo> = models.into_iter().collect();
    let is_current = |model: &tcode_core::ModelInfo| {
        model.provider == current_catalog && model.id == current_model
    };
    let mut items = Vec::with_capacity(models.len() + 2);
    let mut recent_refs: Vec<(&str, &str)> = Vec::new();
    let mut recent_items = Vec::new();
    let mut selected = None;
    for entry in recent {
        let Some((provider, id)) = split_model_ref(entry) else {
            continue;
        };
        if recent_refs
            .iter()
            .any(|(seen_provider, seen_id)| *seen_provider == provider && *seen_id == id)
        {
            continue;
        }
        let Some(model) = models
            .iter()
            .copied()
            .find(|model| model.provider == provider && model.id == id)
        else {
            continue;
        };
        recent_refs.push((provider, id));
        let current = is_current(model);
        if current {
            selected = Some(items.len() + 1 + recent_items.len());
        }
        recent_items.push(model_list_item(model, show_provider, current));
    }
    if !recent_items.is_empty() {
        items.push(PaletteItem::header("Recent"));
        items.extend(recent_items);
    }
    for model in models {
        if recent_refs
            .iter()
            .any(|(provider, id)| *provider == model.provider && *id == model.id)
        {
            continue;
        }
        let current = is_current(model);
        if current {
            selected = Some(items.len());
        }
        items.push(model_list_item(model, show_provider, current));
    }
    let selected = selected
        .or_else(|| items.iter().position(|item| !item.header))
        .unwrap_or(0);
    (items, selected)
}

impl App {
    pub(crate) fn open_model_palette(&mut self, preferred: Option<&str>) {
        let snapshot = self.catalog_snapshot.clone();
        if snapshot.models.is_empty() {
            let message = match tcode_core::catalog_hint(&self.provider) {
                Some(hint) => format!("no model catalog available: {hint}"),
                None => "no model catalog available".to_string(),
            };
            self.push_local(&message);
            return;
        }
        let authenticated = self.provider_auth_map();
        let (items, default_selected) = model_scope_items(
            &snapshot.models,
            &self.provider,
            &self.model,
            &authenticated,
            &self.recent_models,
        );
        let selected = preferred
            .and_then(|provider| {
                items
                    .iter()
                    .position(|item| !item.value.is_empty() && item.value == provider)
            })
            .unwrap_or(default_selected);
        let mut palette = Palette::new(PaletteKind::ModelScopes, "Models", items, selected)
            .with_subtitle(catalog_subtitle(&snapshot));
        palette.model_auth = authenticated;
        self.palette = Some(palette);
        self.clear_input();
        self.dirty = true;
    }

    pub(crate) fn open_model_list(&mut self, provider: Option<&str>) {
        self.model_scope_provider = provider.map(str::to_string);
        let authenticated = self.provider_auth_map();
        let snapshot = self.catalog_snapshot.clone();
        let models: Vec<&tcode_core::ModelInfo> = match provider {
            Some(provider) => snapshot
                .models
                .iter()
                .filter(|model| model.provider == provider)
                .collect(),
            None => snapshot
                .models
                .iter()
                .filter(|model| authenticated.get(&model.provider).copied().unwrap_or(false))
                .collect(),
        };
        if models.is_empty() {
            let message = match provider {
                Some(provider) => format!("no models in the catalog for provider {provider}"),
                None => {
                    "no models from authenticated providers: run /auth to connect one".to_string()
                }
            };
            self.push_local(&message);
            return;
        }
        let show_provider = provider.is_none();
        let (items, selected) = model_list_items(
            models.iter().copied(),
            show_provider,
            &self.provider,
            &self.model,
            &self.recent_models,
        );
        let subtitle = match provider {
            Some(provider) => format!(
                "{} · {}",
                provider_label(provider),
                catalog_subtitle(&self.catalog_snapshot)
            ),
            None => format!("All models · {}", catalog_subtitle(&self.catalog_snapshot)),
        };
        self.palette = Some(
            Palette::new(PaletteKind::Models, "Models", items, selected).with_subtitle(subtitle),
        );
        self.dirty = true;
    }

    pub(crate) fn take_catalog_refresh_request(&mut self) -> Option<CatalogRefreshReason> {
        self.catalog_refresh_request.take()
    }

    pub(crate) fn on_catalog_outcome(&mut self, outcome: CatalogOutcome) {
        let CatalogOutcome::Refreshed { report, reason } = outcome;
        self.catalog_snapshot = std::sync::Arc::new(report.snapshot.clone());
        let snapshot = &report.snapshot;
        let age = tcode_core::catalog_age_label(snapshot.meta.fetched_at, tcode_core::now_secs());
        let mut text = match report.outcome {
            CatalogRefreshOutcome::Updated => format!(
                "model catalog refreshed: {} model(s) from {} (fetched {age})",
                snapshot.models.len(),
                snapshot.meta.source
            ),
            CatalogRefreshOutcome::Unchanged => format!(
                "model catalog up to date ({} model(s), fetched {age})",
                snapshot.models.len()
            ),
            CatalogRefreshOutcome::Failed => format!(
                "model catalog refresh failed; using {} ({} model(s))",
                snapshot.meta.source,
                snapshot.models.len()
            ),
        };
        for error in &report.errors {
            text.push_str(&format!("\nwarning: {error}"));
        }
        // A successful automatic refresh stays out of the transcript: there is
        // nothing to act on and the line lands on an otherwise empty screen.
        // Failures and warnings always surface.
        if reason.announce() || !report.errors.is_empty() {
            self.push_notice(&text);
            self.dirty = true;
        }
        // A failed refresh proves nothing about what the catalog still holds.
        if report.outcome != CatalogRefreshOutcome::Failed && report.errors.is_empty() {
            if let Some(notice) = self.missing_catalog_model_notice(snapshot) {
                self.apply_variant(None);
                self.push_notice(&notice);
                self.dirty = true;
            }
        }
    }

    /// Catalog metadata from the TUI snapshot rather than the process-wide one.
    pub(crate) fn catalog_model(&self, provider: &str, id: &str) -> Option<tcode_core::ModelInfo> {
        match tcode_core::lookup_model_in(&self.catalog_snapshot, provider, id) {
            tcode_core::ModelLookup::Found(model) => Some(*model),
            tcode_core::ModelLookup::Missing | tcode_core::ModelLookup::UnknownProvider => None,
        }
    }

    /// Models that vanish from a refreshed catalog would otherwise surface only
    /// as a provider error on the next turn. Providers the catalog does not
    /// cover (mock, custom) get no opinion.
    pub(crate) fn missing_catalog_model_notice(
        &self,
        snapshot: &tcode_core::CatalogSnapshot,
    ) -> Option<String> {
        match tcode_core::lookup_model_in(snapshot, &self.provider, &self.model) {
            tcode_core::ModelLookup::Missing => Some(format!(
                "model {} is no longer in the model catalog; pick another with /models",
                self.model
            )),
            tcode_core::ModelLookup::Found(_) | tcode_core::ModelLookup::UnknownProvider => None,
        }
    }
}

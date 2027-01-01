use clap::{Args, Subcommand};
use serde_json::json;
use std::io::{self, IsTerminal, Read, Write};
use std::process::ExitCode;
use tilde_core::auth::{auth_file_path, AuthStoreMode, CredentialStore, DEFAULT_ACCOUNT};
use tilde_providers::auth::{
    auth_spec, open_browser, provider_statuses_configured, provider_statuses_for_configured,
    verify_api_key, verify_url, AuthSource, ProviderAuthSpec, ProviderStatus, VerifyOutcome,
    PROVIDER_AUTH_SPECS,
};

#[derive(Debug, Args)]
pub(crate) struct AuthArgs {
    #[command(subcommand)]
    pub(crate) command: AuthCommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum AuthCommand {
    /// Connect a provider by pasting an API key
    Login(LoginArgs),
    /// Show provider credential status
    Status(StatusArgs),
    /// Remove stored provider credentials
    Logout(LogoutArgs),
    /// List saved accounts for a provider
    Accounts(AccountsArgs),
    /// Switch the active account for a provider
    Use(UseArgs),
}

#[derive(Debug, Args)]
pub(crate) struct LoginArgs {
    /// Provider: deepseek | openai | openrouter | opengateway | flyrouter | opencode | fireworks | ... (prompts when omitted)
    provider: Option<String>,
    /// Read the API key from stdin instead of prompting
    #[arg(long)]
    with_api_key: bool,
    /// Print the key page URL without opening a browser
    #[arg(long)]
    no_browser: bool,
    /// Save without verifying the key over the network
    #[arg(long)]
    no_verify: bool,
    /// Base URL to verify the key against (provider default when omitted)
    #[arg(long, value_name = "URL")]
    base_url: Option<String>,
    /// Account label saved for this provider (default: `default`)
    #[arg(long, value_name = "LABEL")]
    label: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct StatusArgs {
    /// Show only this provider (exit 1 when it has no effective key)
    provider: Option<String>,
    /// Emit machine-readable JSON without secret values
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct LogoutArgs {
    /// Provider to remove (prompts when omitted on a TTY)
    provider: Option<String>,
    /// Remove only this labeled account instead of every account
    #[arg(long, value_name = "LABEL")]
    label: Option<String>,
    /// Remove stored credentials for every provider
    #[arg(long)]
    all: bool,
}

#[derive(Debug, Args)]
pub(crate) struct AccountsArgs {
    /// Provider to inspect (defaults to every provider)
    provider: Option<String>,
    /// Emit machine-readable JSON without secret values
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct UseArgs {
    /// Provider id
    provider: String,
    /// Account label to activate
    label: String,
}

pub(crate) async fn run(
    args: AuthArgs,
    mode: AuthStoreMode,
    helper: Option<&str>,
) -> Result<ExitCode, String> {
    match args.command {
        AuthCommand::Login(args) => {
            login(args, mode, helper).await?;
            Ok(ExitCode::SUCCESS)
        }
        AuthCommand::Status(args) => {
            let (text, ok) = status(args, mode, helper)?;
            print!("{text}");
            let _ = io::stdout().flush();
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            })
        }
        AuthCommand::Logout(args) => {
            let text = logout(args, mode, helper)?;
            if !text.is_empty() {
                println!("{text}");
            }
            Ok(ExitCode::SUCCESS)
        }
        AuthCommand::Accounts(args) => {
            let text = accounts(args, mode)?;
            print!("{text}");
            let _ = io::stdout().flush();
            Ok(ExitCode::SUCCESS)
        }
        AuthCommand::Use(args) => {
            use_account(args, mode)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn provider_ids() -> String {
    PROVIDER_AUTH_SPECS
        .iter()
        .map(|spec| spec.id)
        .collect::<Vec<_>>()
        .join(", ")
}

fn unknown_provider_error(id: &str) -> String {
    format!("unknown provider {id:?}; supported: {}", provider_ids())
}

fn env_is_set(env_var: &str) -> bool {
    !env_var.is_empty()
        && std::env::var(env_var)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
}

fn status_detail(status: &ProviderStatus, mode: AuthStoreMode) -> String {
    let stored_suffix = match status.stored_masked.as_deref() {
        Some(masked) => {
            let label = status
                .stored_account
                .as_deref()
                .map(|label| format!("[{label}] "))
                .unwrap_or_default();
            let count = if status.stored_account_count > 1 {
                format!(" ({} accounts)", status.stored_account_count)
            } else {
                String::new()
            };
            Some(format!("{label}{masked}{count}"))
        }
        None => None,
    };
    let base = match (status.env_set, status.helper_set, stored_suffix.as_deref()) {
        (true, _, Some(stored)) => format!("env {} overrides stored {stored}", status.env_var),
        (true, _, None) => format!("env {}", status.env_var),
        (false, true, Some(stored)) => format!("api_key_helper overrides stored {stored}"),
        (false, true, None) => "api_key_helper command".to_string(),
        (false, false, Some(stored)) => format!("stored {stored}"),
        (false, false, None) => format!(
            "not configured (set {} or run `tilde auth login {}`)",
            status.env_var, status.spec.id
        ),
    };
    format!("{base}{}", store_note(mode))
}

fn store_note(mode: AuthStoreMode) -> String {
    match mode {
        AuthStoreMode::File => String::new(),
        AuthStoreMode::Ephemeral => " [ephemeral]".to_string(),
        AuthStoreMode::Keyring => " [keyring]".to_string(),
        AuthStoreMode::Auto => " [auto]".to_string(),
    }
}

fn pick_provider(
    mode: AuthStoreMode,
    helper: Option<&str>,
) -> Result<&'static ProviderAuthSpec, String> {
    let statuses = provider_statuses_configured(None, None, mode, helper)
        .map_err(|error| format!("auth store: {error}"))?;
    if !io::stdin().is_terminal() {
        return Err(format!(
            "provider required ({}); pass one as an argument",
            provider_ids()
        ));
    }
    println!("Choose a provider:");
    for (index, status) in statuses.iter().enumerate() {
        println!(
            "  {}. {}  ({})",
            index + 1,
            status.spec.display_name,
            status_detail(status, mode)
        );
    }
    eprint!("Selection [1-{}]: ", statuses.len());
    let _ = io::stderr().flush();
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|error| format!("cannot read selection: {error}"))?;
    let trimmed = line.trim();
    if let Ok(index) = trimmed.parse::<usize>() {
        if index >= 1 && index <= statuses.len() {
            return Ok(statuses[index - 1].spec);
        }
    }
    let lower = trimmed.to_lowercase();
    if let Some(status) = statuses
        .iter()
        .find(|status| status.spec.id == lower || status.spec.display_name.to_lowercase() == lower)
    {
        return Ok(status.spec);
    }
    Err("invalid provider selection".to_string())
}

fn next_command(spec: &ProviderAuthSpec) -> String {
    match spec.id {
        "deepseek" => "tilde --provider deepseek --model deepseek-flash".to_string(),
        "openai" => "tilde --provider openai --model gpt-4o-mini".to_string(),
        "openrouter" => "tilde --provider openrouter --model <vendor/model>".to_string(),
        "opengateway" => "tilde --provider opengateway --model <creator/model>".to_string(),
        "flyrouter" => "tilde --provider flyrouter --model <model>".to_string(),
        "opencode" => "tilde --provider opencode --model <model | go/model>".to_string(),
        "fireworks" => "tilde --provider fireworks --model auto".to_string(),
        other => format!("tilde --provider {other}"),
    }
}

fn read_stdin_key() -> Result<String, String> {
    let mut raw = String::new();
    io::stdin()
        .read_to_string(&mut raw)
        .map_err(|error| format!("cannot read API key from stdin: {error}"))?;
    let key = raw.trim().to_string();
    if key.is_empty() {
        return Err("empty API key on stdin".to_string());
    }
    if key.chars().any(char::is_whitespace) {
        return Err("API key must be a single token without whitespace".to_string());
    }
    Ok(key)
}

struct RawModeGuard;

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn read_secret_line(prompt: &str) -> Result<String, String> {
    use crossterm::event::{read, Event, KeyCode, KeyEventKind, KeyModifiers};

    eprint!("{prompt}");
    let _ = io::stderr().flush();
    crossterm::terminal::enable_raw_mode()
        .map_err(|error| format!("cannot read hidden input: {error}"))?;
    let guard = RawModeGuard;
    let mut key = String::new();
    loop {
        match read().map_err(|error| format!("cannot read hidden input: {error}"))? {
            Event::Key(event) if event.kind == KeyEventKind::Press => match event.code {
                KeyCode::Enter => break,
                KeyCode::Esc => return Err("cancelled".to_string()),
                KeyCode::Char('c') if event.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Err("cancelled".to_string());
                }
                KeyCode::Backspace => {
                    key.pop();
                }
                KeyCode::Char(ch) if !ch.is_control() && !ch.is_whitespace() => key.push(ch),
                _ => {}
            },
            Event::Paste(text) => {
                for ch in text.chars() {
                    if !ch.is_control() && !ch.is_whitespace() {
                        key.push(ch);
                    }
                }
            }
            _ => {}
        }
    }
    drop(guard);
    eprintln!();
    Ok(key)
}

fn save_key(
    spec: &ProviderAuthSpec,
    key: &str,
    label: &str,
    mode: AuthStoreMode,
) -> Result<(), String> {
    let mut store =
        CredentialStore::load_default_with(mode).map_err(|error| format!("auth store: {error}"))?;
    store
        .set_account_key(spec.id, label, key, true)
        .map_err(|error| format!("cannot save API key: {error}"))?;
    match store.mode() {
        AuthStoreMode::Ephemeral => println!(
            "✓ Saved {} key ({label}) in memory only (ephemeral auth store)",
            spec.display_name
        ),
        AuthStoreMode::Keyring => println!(
            "✓ Saved {} key ({label}) to OS keyring ({})",
            spec.display_name,
            store.backend_label()
        ),
        AuthStoreMode::File => println!(
            "✓ Saved {} key ({label}) to {} (mode 0600)",
            spec.display_name,
            store.path().display()
        ),
        AuthStoreMode::Auto => {
            if store.keyring_available() {
                println!(
                    "✓ Saved {} key ({label}) to OS keyring ({})",
                    spec.display_name,
                    store.backend_label()
                );
            } else {
                println!(
                    "✓ Saved {} key ({label}) to {} (mode 0600)",
                    spec.display_name,
                    store.path().display()
                );
            }
        }
    }
    Ok(())
}

async fn login(args: LoginArgs, mode: AuthStoreMode, helper: Option<&str>) -> Result<(), String> {
    let spec = match args.provider.as_deref() {
        Some(id) => auth_spec(id).ok_or_else(|| unknown_provider_error(id))?,
        None => pick_provider(mode, helper)?,
    };
    let label = args.label.as_deref().unwrap_or(DEFAULT_ACCOUNT);
    let base_url = args
        .base_url
        .clone()
        .unwrap_or_else(|| spec.default_base_url.to_string());
    if !args.with_api_key {
        println!("Create a {} API key at:", spec.display_name);
        println!("  {}", spec.key_url);
        if !args.no_browser && io::stdout().is_terminal() {
            open_browser(spec.key_url);
            println!("Opening it in your browser...");
        } else {
            println!("Open it in your browser, then paste the key below.");
        }
    }
    let interactive = !args.with_api_key;
    let key = loop {
        let key = if args.with_api_key {
            read_stdin_key()?
        } else {
            if !io::stdin().is_terminal() {
                return Err(
                    "stdin is not a terminal; pass --with-api-key and pipe the key on stdin"
                        .to_string(),
                );
            }
            read_secret_line(&format!("{} API key: ", spec.display_name))?
        };
        if key.trim().is_empty() {
            if interactive {
                eprintln!("error: empty API key");
                continue;
            }
            return Err("empty API key".to_string());
        }
        let key = key.trim().to_string();
        if key.chars().any(char::is_whitespace) {
            return Err("API key must be a single token without whitespace".to_string());
        }
        if args.no_verify {
            println!("✓ Skipped verification (--no-verify)");
            break key;
        }
        match verify_api_key(spec, &base_url, &key).await {
            VerifyOutcome::Verified { status } => {
                let verified_url = verify_url(spec, &base_url).unwrap_or_else(|_| base_url.clone());
                println!("✓ Verified with GET {verified_url} (HTTP {status})");
                break key;
            }
            VerifyOutcome::Rejected { status, message } => {
                if !interactive {
                    return Err(format!(
                        "API key rejected by {} (HTTP {status}): {message}",
                        spec.display_name
                    ));
                }
                eprintln!(
                    "✕ API key rejected (HTTP {status}): {message}; try again or press Esc/Ctrl+C"
                );
            }
            VerifyOutcome::Unverified { reason } => {
                eprintln!("warning: could not verify key ({reason}); saving anyway");
                break key;
            }
        }
    };
    save_key(spec, &key, label, mode)?;
    if env_is_set(spec.env_var) {
        eprintln!(
            "note: {} is set and takes precedence over the stored key in this shell",
            spec.env_var
        );
    }
    if helper.is_some_and(|helper| !helper.trim().is_empty()) {
        eprintln!("note: api_key_helper is configured and takes precedence over stored keys");
    }
    println!("Next: {}", next_command(spec));
    Ok(())
}

fn status(
    args: StatusArgs,
    mode: AuthStoreMode,
    helper: Option<&str>,
) -> Result<(String, bool), String> {
    // A single-provider query only reads that provider's credential, instead
    // of loading every provider's OS keyring entry.
    let statuses = match args.provider.as_deref() {
        Some(id) => {
            let spec = auth_spec(id).ok_or_else(|| unknown_provider_error(id))?;
            provider_statuses_for_configured(&[spec.id], None, None, mode, helper)
                .map_err(|error| format!("auth store: {error}"))?
        }
        None => provider_statuses_configured(None, None, mode, helper)
            .map_err(|error| format!("auth store: {error}"))?,
    };
    let selected: Vec<&ProviderStatus> = statuses.iter().collect();
    let ok = args.provider.is_none()
        || selected
            .iter()
            .any(|status| status.source != AuthSource::None);
    if args.json {
        let items: Vec<serde_json::Value> = selected
            .iter()
            .map(|status| {
                json!({
                    "provider": status.spec.id,
                    "env_var": status.env_var,
                    "env_set": status.env_set,
                    "helper_set": status.helper_set,
                    "stored": status.stored,
                    "masked": status.stored_masked,
                    "account": status.stored_account,
                    "accounts": status.stored_account_count,
                    "source": status.source_label(),
                    "overridden_stored": status.overridden_stored,
                    "key_url": status.spec.key_url,
                })
            })
            .collect();
        let auth_file = auth_file_path().map(|path| path.display().to_string());
        let value = json!({
            "auth_file": auth_file,
            "auth_store": mode.label(),
            "providers": items
        });
        let text = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;
        return Ok((format!("{text}\n"), ok));
    }
    let mut out = String::new();
    out.push_str(&format!("auth store: {mode}\n"));
    for status in &selected {
        out.push_str(&format!(
            "{:<11} {:<7} {}\n",
            status.spec.id,
            status.source_label(),
            status_detail(status, mode)
        ));
    }
    if let Some(path) = auth_file_path() {
        out.push_str(&format!("auth file: {}\n", path.display()));
    }
    Ok((out, ok))
}

fn logout(args: LogoutArgs, mode: AuthStoreMode, helper: Option<&str>) -> Result<String, String> {
    if args.all && args.provider.is_some() {
        return Err("--all cannot be combined with a provider".to_string());
    }
    if args.label.is_some() && args.all {
        return Err("--label cannot be combined with --all".to_string());
    }
    let targets: Vec<&'static ProviderAuthSpec> = if args.all {
        PROVIDER_AUTH_SPECS.iter().collect()
    } else if let Some(id) = args.provider.as_deref() {
        vec![auth_spec(id).ok_or_else(|| unknown_provider_error(id))?]
    } else if io::stdin().is_terminal() {
        vec![pick_provider(mode, helper)?]
    } else {
        return Err(format!(
            "provider required ({}); pass one or --all",
            provider_ids()
        ));
    };
    let mut store =
        CredentialStore::load_default_with(mode).map_err(|error| format!("auth store: {error}"))?;
    let mut out = String::new();
    for spec in targets {
        let removed = match args.label.as_deref() {
            Some(label) => store
                .remove_account(spec.id, label)
                .map_err(|error| format!("auth store: {error}"))?,
            None => store
                .remove(spec.id)
                .map_err(|error| format!("auth store: {error}"))?,
        };
        if let Some(label) = args.label.as_deref() {
            if removed {
                out.push_str(&format!(
                    "removed stored {} account {label:?}\n",
                    spec.display_name
                ));
            } else {
                out.push_str(&format!(
                    "no stored {} account {label:?}\n",
                    spec.display_name
                ));
            }
        } else if removed {
            out.push_str(&format!(
                "removed stored {} credential\n",
                spec.display_name
            ));
        } else {
            out.push_str(&format!("no stored credential for {}\n", spec.display_name));
        }
        if env_is_set(spec.env_var) {
            out.push_str(&format!(
                "note: {} is still set in the environment and remains effective\n",
                spec.env_var
            ));
        }
    }
    Ok(out.trim_end().to_string())
}

fn accounts(args: AccountsArgs, mode: AuthStoreMode) -> Result<String, String> {
    let store =
        CredentialStore::load_default_with(mode).map_err(|error| format!("auth store: {error}"))?;
    let specs: Vec<&'static ProviderAuthSpec> = match args.provider.as_deref() {
        Some(id) => vec![auth_spec(id).ok_or_else(|| unknown_provider_error(id))?],
        None => PROVIDER_AUTH_SPECS.iter().collect(),
    };
    if args.json {
        let mut out = Vec::new();
        for spec in specs {
            let accounts = store
                .accounts(spec.id)
                .map_err(|error| format!("auth store: {error}"))?;
            let Some(accounts) = accounts else {
                continue;
            };
            let items: Vec<serde_json::Value> = accounts
                .accounts
                .iter()
                .map(|(label, auth)| {
                    json!({
                        "label": label,
                        "active": *label == accounts.active,
                        "masked": tilde_core::auth::mask_key(auth.api_key()),
                    })
                })
                .collect();
            out.push(json!({
                "provider": spec.id,
                "active": accounts.active,
                "accounts": items,
            }));
        }
        let text = serde_json::to_string_pretty(&out).map_err(|error| error.to_string())?;
        return Ok(format!("{text}\n"));
    }
    let mut out = String::new();
    for spec in specs {
        let accounts = store
            .accounts(spec.id)
            .map_err(|error| format!("auth store: {error}"))?;
        let Some(accounts) = accounts else {
            continue;
        };
        out.push_str(&format!("{} ({})\n", spec.id, mode));
        for (label, auth) in &accounts.accounts {
            out.push_str(&format!(
                "  {} {:<16} {}\n",
                if *label == accounts.active {
                    "●"
                } else {
                    "○"
                },
                label,
                tilde_core::auth::mask_key(auth.api_key())
            ));
        }
    }
    if out.is_empty() {
        out.push_str("no stored accounts\n");
    }
    Ok(out)
}

fn use_account(args: UseArgs, mode: AuthStoreMode) -> Result<(), String> {
    auth_spec(&args.provider).ok_or_else(|| unknown_provider_error(&args.provider))?;
    let mut store =
        CredentialStore::load_default_with(mode).map_err(|error| format!("auth store: {error}"))?;
    store
        .activate_account(&args.provider, &args.label)
        .map_err(|error| format!("auth store: {error}"))?;
    println!("✓ Active {} account: {}", args.provider, args.label);
    Ok(())
}

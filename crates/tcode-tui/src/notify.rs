//! Terminal notifications when a TUI run finishes.
//!
//! Mirrors the terminal-side subset of omp's notifications: a BEL, OSC 9 or
//! OSC 99 sequence chosen from the outer terminal, wrapped in a tmux
//! passthrough envelope (plus BEL) when running inside tmux so the window bell
//! flag is set and the toast reaches the emulator behind tmux.

use std::io::{IsTerminal, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const NOTIFY_ENV: &str = "TCODE_NOTIFY";
const TMUX_QUERY_TIMEOUT: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyProtocol {
    Bell,
    Osc9,
    Osc99,
}

pub struct Notifier {
    protocol: NotifyProtocol,
    in_tmux: bool,
    in_zellij: bool,
    suppressed: bool,
}

impl Notifier {
    /// Resolves the outer terminal once at TUI startup. Inside tmux this may
    /// query the attached client, so it must not be called per frame.
    pub fn from_env() -> Self {
        let env = |name: &str| std::env::var(name).ok();
        let in_tmux = env("TMUX").is_some();
        let in_zellij = env("ZELLIJ").is_some();
        let client_names = if in_tmux {
            tmux_client_names()
        } else {
            Vec::new()
        };
        Self {
            protocol: detect_protocol(&env, &client_names),
            in_tmux,
            in_zellij,
            suppressed: env_override() == Some(false),
        }
    }

    pub fn send(&self, title: &str, body: &str) {
        let mut stdout = std::io::stdout();
        if self.suppressed || !stdout.is_terminal() {
            return;
        }
        let bytes = notification_bytes(self.protocol, self.in_tmux, self.in_zellij, title, body);
        let _ = stdout.write_all(&bytes);
        let _ = stdout.flush();
    }
}

/// `TCODE_NOTIFY` override: `off|0|false` disables, `on|1|true` enables.
pub fn env_override() -> Option<bool> {
    std::env::var(NOTIFY_ENV)
        .ok()
        .and_then(|value| parse_toggle(&value))
}

fn parse_toggle(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "off" | "0" | "false" => Some(false),
        "on" | "1" | "true" => Some(true),
        _ => None,
    }
}

fn detect_protocol(
    env: &dyn Fn(&str) -> Option<String>,
    tmux_client_names: &[String],
) -> NotifyProtocol {
    if env("KITTY_WINDOW_ID").is_some() {
        return NotifyProtocol::Osc99;
    }
    if env("GHOSTTY_RESOURCES_DIR").is_some()
        || env("WEZTERM_PANE").is_some()
        || env("ITERM_SESSION_ID").is_some()
    {
        return NotifyProtocol::Osc9;
    }
    if let Some(program) = env("TERM_PROGRAM") {
        if let Some(protocol) = protocol_for_program(&program) {
            return protocol;
        }
    }
    if let Some(term) = env("TERM") {
        if let Some(protocol) = protocol_for_name(&term) {
            return protocol;
        }
    }
    for name in tmux_client_names {
        if let Some(protocol) = protocol_for_name(name) {
            return protocol;
        }
    }
    NotifyProtocol::Bell
}

fn protocol_for_program(program: &str) -> Option<NotifyProtocol> {
    match program.trim().to_ascii_lowercase().as_str() {
        "kitty" => Some(NotifyProtocol::Osc99),
        "ghostty" | "wezterm" | "iterm.app" | "iterm2" | "warpterminal" => {
            Some(NotifyProtocol::Osc9)
        }
        _ => None,
    }
}

fn protocol_for_name(name: &str) -> Option<NotifyProtocol> {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "tmux" {
        return None;
    }
    if lower.contains("kitty") {
        return Some(NotifyProtocol::Osc99);
    }
    if lower.contains("ghostty")
        || lower.contains("wezterm")
        || lower.contains("iterm")
        || lower.contains("warp")
    {
        return Some(NotifyProtocol::Osc9);
    }
    None
}

/// omp's parser for `#{client_termtype}\t#{client_termname}`: leading word of
/// the termtype, the termname as-is, and the `xterm-`-stripped termname.
fn parse_tmux_client_names(report: &str) -> Vec<String> {
    let mut parts = report.trim().split('\t');
    let termtype = parts.next().unwrap_or("").trim();
    let termname = parts.next().unwrap_or("").trim();
    let mut names = Vec::new();
    if let Some(word) = termtype.split_whitespace().next() {
        if !word.is_empty() {
            names.push(word.to_string());
        }
    }
    if !termname.is_empty() {
        names.push(termname.to_string());
        if let Some(stripped) = termname.strip_prefix("xterm-") {
            names.push(stripped.to_string());
        }
    }
    names
}

fn tmux_client_names() -> Vec<String> {
    let Ok(mut child) = Command::new("tmux")
        .args([
            "display-message",
            "-p",
            "#{client_termtype}\t#{client_termname}",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    let deadline = Instant::now() + TMUX_QUERY_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Vec::new();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Vec::new();
            }
        }
    };
    if !status.success() {
        return Vec::new();
    }
    let mut output = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        use std::io::Read;
        let _ = stdout.read_to_string(&mut output);
    }
    parse_tmux_client_names(&output)
}

fn sanitize_text(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_control()).collect()
}

fn format_notification(protocol: NotifyProtocol, title: &str, body: &str) -> String {
    if protocol == NotifyProtocol::Bell {
        return "\x07".to_string();
    }
    let title = sanitize_text(title.trim());
    let body = sanitize_text(body.trim());
    let line = match (title.is_empty(), body.is_empty()) {
        (true, true) => String::new(),
        (true, false) => body,
        (false, true) => title,
        (false, false) => format!("{title}: {body}"),
    };
    match protocol {
        NotifyProtocol::Bell => unreachable!(),
        NotifyProtocol::Osc9 => format!("\x1b]9;{line}\x1b\\"),
        NotifyProtocol::Osc99 => format!("\x1b]99;;{line}\x1b\\"),
    }
}

fn wrap_tmux_passthrough(sequence: &str) -> String {
    let mut out = String::with_capacity(sequence.len() + 16);
    out.push_str("\x1bPtmux;");
    for ch in sequence.chars() {
        if ch == '\x1b' {
            out.push('\x1b');
        }
        out.push(ch);
    }
    out.push_str("\x1b\\");
    out
}

fn notification_bytes(
    protocol: NotifyProtocol,
    in_tmux: bool,
    in_zellij: bool,
    title: &str,
    body: &str,
) -> Vec<u8> {
    let sequence = format_notification(protocol, title, body);
    if in_tmux {
        if protocol == NotifyProtocol::Bell {
            return b"\x07".to_vec();
        }
        let mut bytes = wrap_tmux_passthrough(&sequence).into_bytes();
        bytes.push(0x07);
        return bytes;
    }
    if in_zellij && protocol != NotifyProtocol::Bell {
        let mut bytes = sequence.into_bytes();
        bytes.push(0x07);
        return bytes;
    }
    sequence.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn protocol_matrix_from_environment() {
        let cases: &[(&[(&str, &str)], NotifyProtocol)] = &[
            (&[("KITTY_WINDOW_ID", "1")], NotifyProtocol::Osc99),
            (&[("TERM", "xterm-kitty")], NotifyProtocol::Osc99),
            (
                &[("GHOSTTY_RESOURCES_DIR", "/ghostty")],
                NotifyProtocol::Osc9,
            ),
            (&[("TERM", "xterm-ghostty")], NotifyProtocol::Osc9),
            (&[("WEZTERM_PANE", "3")], NotifyProtocol::Osc9),
            (&[("ITERM_SESSION_ID", "w0t0p0")], NotifyProtocol::Osc9),
            (&[("TERM_PROGRAM", "iTerm.app")], NotifyProtocol::Osc9),
            (&[("TERM_PROGRAM", "WarpTerminal")], NotifyProtocol::Osc9),
            (
                &[("TERM_PROGRAM", "vscode"), ("TERM", "xterm-256color")],
                NotifyProtocol::Bell,
            ),
            (
                &[
                    ("TERM_PROGRAM", "Apple_Terminal"),
                    ("TERM", "xterm-256color"),
                ],
                NotifyProtocol::Bell,
            ),
            (
                &[("TERM_PROGRAM", "tmux"), ("TERM", "tmux-256color")],
                NotifyProtocol::Bell,
            ),
            (&[("TERM", "alacritty")], NotifyProtocol::Bell),
        ];
        for (pairs, expected) in cases {
            let env = env_from(pairs);
            assert_eq!(detect_protocol(&env, &[]), *expected, "env {pairs:?}");
        }
    }

    #[test]
    fn tmux_client_names_select_outer_terminal_protocol() {
        let env = env_from(&[
            ("TMUX", "/tmp/tmux-1/default,1,0"),
            ("TERM_PROGRAM", "tmux"),
        ]);
        assert_eq!(
            detect_protocol(
                &env,
                &parse_tmux_client_names("ghostty 1.4.0\txterm-ghostty")
            ),
            NotifyProtocol::Osc9
        );
        assert_eq!(
            detect_protocol(&env, &parse_tmux_client_names("kitty 0.40\txterm-kitty")),
            NotifyProtocol::Osc99
        );
        assert_eq!(
            detect_protocol(&env, &parse_tmux_client_names("xterm\txterm-256color")),
            NotifyProtocol::Bell
        );
        assert_eq!(parse_tmux_client_names(""), Vec::<String>::new());
    }

    #[test]
    fn formatting_per_protocol_and_control_stripping() {
        assert_eq!(
            format_notification(NotifyProtocol::Bell, "repo", "Complete"),
            "\x07"
        );
        assert_eq!(
            format_notification(NotifyProtocol::Osc9, "repo", "Complete"),
            "\x1b]9;repo: Complete\x1b\\"
        );
        assert_eq!(
            format_notification(NotifyProtocol::Osc99, "repo", "Complete"),
            "\x1b]99;;repo: Complete\x1b\\"
        );
        assert_eq!(
            format_notification(NotifyProtocol::Osc9, "re\x1bpo\x07", "Comp\nlete"),
            "\x1b]9;repo: Complete\x1b\\"
        );
    }

    #[test]
    fn tmux_passthrough_doubles_escapes() {
        assert_eq!(
            wrap_tmux_passthrough("\x1b]9;repo: Complete\x1b\\"),
            "\x1bPtmux;\x1b\x1b]9;repo: Complete\x1b\x1b\\\x1b\\"
        );
        assert_eq!(wrap_tmux_passthrough("plain"), "\x1bPtmux;plain\x1b\\");
    }

    #[test]
    fn delivery_bytes_per_environment() {
        assert_eq!(
            notification_bytes(NotifyProtocol::Osc9, true, false, "repo", "Complete"),
            b"\x1bPtmux;\x1b\x1b]9;repo: Complete\x1b\x1b\\\x1b\\\x07".to_vec()
        );
        assert_eq!(
            notification_bytes(NotifyProtocol::Bell, true, false, "repo", "Complete"),
            b"\x07".to_vec()
        );
        assert_eq!(
            notification_bytes(NotifyProtocol::Osc9, false, true, "repo", "Complete"),
            b"\x1b]9;repo: Complete\x1b\\\x07".to_vec()
        );
        assert_eq!(
            notification_bytes(NotifyProtocol::Bell, false, true, "repo", "Complete"),
            b"\x07".to_vec()
        );
        assert_eq!(
            notification_bytes(NotifyProtocol::Osc9, false, false, "repo", "Complete"),
            b"\x1b]9;repo: Complete\x1b\\".to_vec()
        );
        assert_eq!(
            notification_bytes(NotifyProtocol::Osc99, false, false, "repo", "Complete"),
            b"\x1b]99;;repo: Complete\x1b\\".to_vec()
        );
    }

    #[test]
    fn toggle_parsing() {
        assert_eq!(parse_toggle("off"), Some(false));
        assert_eq!(parse_toggle("0"), Some(false));
        assert_eq!(parse_toggle(" FALSE "), Some(false));
        assert_eq!(parse_toggle("on"), Some(true));
        assert_eq!(parse_toggle("1"), Some(true));
        assert_eq!(parse_toggle("True"), Some(true));
        assert_eq!(parse_toggle("maybe"), None);
    }
}

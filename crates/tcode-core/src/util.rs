//! Small helpers shared by the workspace crates.

use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

/// Cuts `text` to at most `max` bytes on a character boundary and appends
/// `marker` when anything was removed.
pub fn truncate_bytes_with(text: &str, max: usize, marker: &str) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{marker}", &text[..end])
}

/// [`truncate_bytes_with`] using `…` as the marker.
pub fn truncate_bytes(text: &str, max: usize) -> String {
    truncate_bytes_with(text, max, "…")
}

/// Cuts `text` to at most `max` characters and appends `…` when anything was
/// removed.
pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    text.chars().take(max).collect::<String>() + "…"
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Whether an environment variable is set to `1`, `true`, `yes` or `on`.
pub fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_counts_bytes_or_characters_and_marks_the_cut() {
        assert_eq!(truncate_bytes("héllo", 6), "héllo");
        // Byte 2 is inside `é`, so the cut moves back to the boundary.
        assert_eq!(truncate_bytes("héllo", 2), "h…");
        assert_eq!(truncate_bytes_with("hello", 2, "..."), "he...");
        assert_eq!(truncate_chars("héllo", 5), "héllo");
        assert_eq!(truncate_chars("héllo", 2), "hé…");
    }
}

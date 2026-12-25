/// Longest title in the session list, in bytes. The index file has fixed-width rows.
pub const MAX_TITLE: usize = 24;

/// The first line of a prompt, cut to at most `MAX_TITLE` bytes.
pub fn session_title(prompt: &str) -> &str {
    let line = prompt.lines().next().unwrap_or("").trim();
    if line.len() > MAX_TITLE {
        &line[..MAX_TITLE]
    } else {
        line
    }
}

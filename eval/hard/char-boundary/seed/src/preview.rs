const MARK: &str = "[...]";

/// Keeps the start and the end of `output` and replaces the middle with `[...]`, so the
/// result is at most `max` bytes. `max` is at least the length of the mark.
pub fn preview(output: &str, max: usize) -> String {
    if output.len() <= max {
        return output.to_string();
    }
    let room = max - MARK.len();
    let head = room / 2;
    let tail = output.len() - (room - head);
    format!("{}{MARK}{}", &output[..head], &output[tail..])
}

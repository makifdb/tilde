/// Joins the parts with ` | ` and drops what does not fit into `width` bytes.
pub fn status_line(parts: &[&str], width: usize) -> String {
    let mut line = String::new();
    for part in parts.iter().filter(|part| !part.is_empty()) {
        if !line.is_empty() {
            line.push_str(" | ");
        }
        line.push_str(part);
    }
    if line.len() > width {
        line.truncate(width);
    }
    line
}

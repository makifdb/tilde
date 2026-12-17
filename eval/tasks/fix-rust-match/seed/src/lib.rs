pub fn label(value: i32) -> &'static str {
    match value {
        0 => "zero",
        1 => "one",
        _ => "zero",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_many() {
        assert_eq!(label(7), "many");
    }
}

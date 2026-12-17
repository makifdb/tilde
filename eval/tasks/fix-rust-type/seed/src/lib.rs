pub fn parse(value: &str) -> i32 {
    value
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_number() {
        assert_eq!(super::parse("42"), 42);
    }
}

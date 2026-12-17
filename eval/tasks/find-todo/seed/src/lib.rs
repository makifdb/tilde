pub fn value() -> i32 {
    // TODO: return 7
    1
}

#[cfg(test)]
mod tests {
    #[test]
    fn value_is_seven() {
        assert_eq!(super::value(), 7);
    }
}

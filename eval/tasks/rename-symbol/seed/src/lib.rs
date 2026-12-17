pub fn old_name(value: i32) -> i32 {
    value + 1
}

#[cfg(test)]
mod tests {
    #[test]
    fn new_name_works() {
        assert_eq!(super::new_name(1), 2);
    }
}

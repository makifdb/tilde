pub fn add(a: i32, b: i32) -> i32 {
    a - b
}

#[cfg(test)]
mod tests {
    #[test]
    fn adds_positive_numbers() {
        assert_eq!(super::add(2, 3), 5);
    }
}

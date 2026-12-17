pub fn multiply(a: i32, b: i32) -> i32 {
    a + b
}

#[cfg(test)]
mod tests {
    #[test]
    fn multiplies_small_numbers() {
        assert_eq!(super::multiply(2, 3), 6);
    }
}

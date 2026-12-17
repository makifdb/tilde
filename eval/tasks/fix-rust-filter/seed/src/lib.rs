pub fn evens(values: &[i32]) -> Vec<i32> {
    values.iter().copied().filter(|value| value % 2 == 1).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_even_values() {
        assert_eq!(evens(&[1, 2, 3, 4]), vec![2, 4]);
    }
}

pub fn positives(values: &[i32]) -> Vec<i32> {
    values.iter().copied().filter(|value| *value <= 0).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_positive_values() {
        assert_eq!(positives(&[-1, 0, 2, 3]), vec![2, 3]);
    }
}

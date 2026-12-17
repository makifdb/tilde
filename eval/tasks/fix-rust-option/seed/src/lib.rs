pub fn first_even(values: &[i32]) -> Option<i32> {
    values.iter().find(|value| *value % 2 == 0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn finds_first_even() {
        assert_eq!(super::first_even(&[1, 2, 3]), Some(2));
    }
}

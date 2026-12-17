pub fn sum_to(n: u32) -> u32 {
    (0..n).sum()
}

#[cfg(test)]
mod tests {
    #[test]
    fn includes_the_upper_bound() {
        assert_eq!(super::sum_to(3), 6);
    }
}

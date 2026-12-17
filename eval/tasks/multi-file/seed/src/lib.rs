pub fn run() -> i32 {
    math::value()
}

#[cfg(test)]
mod tests {
    #[test]
    fn run_works() {
        assert_eq!(super::run(), 7);
    }
}

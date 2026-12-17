pub fn make_map() -> std::collections::HashMap<&'static str, i32> {
    let mut map = HashMap::new();
    map.insert("answer", 42);
    map
}

#[cfg(test)]
mod tests {
    #[test]
    fn map_has_answer() {
        assert_eq!(super::make_map()["answer"], 42);
    }
}

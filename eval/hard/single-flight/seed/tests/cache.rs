use eval_single_flight::Cache;

#[test]
fn loads_once_and_does_not_cache_errors() {
    let cache = Cache::new();
    assert_eq!(cache.get_or_load("a", || Err("offline")), Err("offline"));
    assert_eq!(cache.get("a"), None);
    assert_eq!(cache.get_or_load::<()>("a", || Ok("1".into())), Ok("1".into()));
    assert_eq!(cache.get_or_load::<()>("a", || panic!("cached")), Ok("1".into()));
}

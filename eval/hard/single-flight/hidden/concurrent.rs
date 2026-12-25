use eval_single_flight::Cache;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier};
use std::thread;
use std::time::Duration;

/// Fails instead of hanging when `test` deadlocks.
fn within_limit(test: impl FnOnce() + Send + 'static) {
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        test();
        let _ = done.send(());
    });
    finished
        .recv_timeout(Duration::from_secs(10))
        .expect("failed or timed out");
}

#[test]
fn concurrent_callers_share_one_load() {
    within_limit(|| {
        let (cache, loads) = (Arc::new(Cache::new()), Arc::new(AtomicUsize::new(0)));
        let start = Arc::new(Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (cache, loads, start) = (cache.clone(), loads.clone(), start.clone());
                thread::spawn(move || {
                    start.wait();
                    cache.get_or_load::<()>("a", || {
                        loads.fetch_add(1, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(100));
                        Ok("1".into())
                    })
                })
            })
            .collect();
        for thread in threads {
            assert_eq!(thread.join().unwrap(), Ok("1".to_string()));
        }
        assert_eq!(loads.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn a_loader_can_use_other_keys() {
    within_limit(|| {
        let cache = Cache::new();
        let value = cache.get_or_load::<()>("outer", || {
            assert_eq!(cache.get("inner"), None);
            assert_eq!(cache.get("outer"), None);
            let inner = cache.get_or_load("inner", || Ok("1".into()))?;
            Ok(format!("{inner}2"))
        });
        assert_eq!(value, Ok("12".to_string()));
    });
}

/// The first loader fails through `fail` while several threads wait for it.
fn waiters_recover(fail: fn() -> Result<String, &'static str>) {
    let (cache, loads) = (Arc::new(Cache::new()), Arc::new(AtomicUsize::new(0)));
    let (started, loading) = mpsc::channel();
    let first = {
        let cache = cache.clone();
        thread::spawn(move || {
            cache.get_or_load("a", || {
                started.send(()).unwrap();
                thread::sleep(Duration::from_millis(200));
                fail()
            })
        })
    };
    loading.recv().unwrap();
    let waiting: Vec<_> = (0..4)
        .map(|_| {
            let (cache, loads) = (cache.clone(), loads.clone());
            thread::spawn(move || {
                cache.get_or_load::<&'static str>("a", || {
                    loads.fetch_add(1, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(50));
                    Ok("2".into())
                })
            })
        })
        .collect();
    assert_ne!(first.join().ok(), Some(Ok("2".to_string())));
    for thread in waiting {
        assert_eq!(thread.join().unwrap(), Ok("2".to_string()));
    }
    assert_eq!(loads.load(Ordering::SeqCst), 1);
    assert_eq!(cache.get("a"), Some("2".to_string()));
}

#[test]
fn waiters_recover_from_an_error() {
    within_limit(|| waiters_recover(|| Err("offline")));
}

#[test]
fn waiters_recover_from_a_panic() {
    within_limit(|| waiters_recover(|| panic!("loader")));
}

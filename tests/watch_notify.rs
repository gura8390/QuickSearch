#![cfg(windows)]
use std::{
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};
use wanwu_search::{engine, query, watch};

#[test]
fn kernel_notifications_update_names_and_stop_cleanly() {
    let fixture = tempfile::tempdir().unwrap();
    let options = engine::ScanOptions {
        roots: vec![fixture.path().to_path_buf()],
        excluded: vec![],
        include_hidden: true,
    };
    let index = Arc::new(Mutex::new(
        engine::build(&options, &AtomicBool::new(false), &|_| {}).unwrap(),
    ));
    let target = index.clone();
    let update_options = options.clone();
    let errors = Arc::new(Mutex::new(Vec::new()));
    let update_errors = errors.clone();
    let watcher = watch::start(&options.roots, move |paths| {
        if let Err(error) = target
            .lock()
            .unwrap()
            .refresh_paths(&paths, &update_options)
        {
            update_errors.lock().unwrap().push(error.to_string());
        }
    })
    .unwrap();
    let file = fixture.path().join("变更测试 alpha.txt");
    std::fs::write(&file, b"abc").unwrap();
    let count = |text: &str| {
        query::search(
            &index.lock().unwrap(),
            text,
            &query::SearchOptions::default(),
            100,
        )
        .unwrap()
        .total
    };
    let wait = |name: &str, wanted| {
        let started = Instant::now();
        while count(name) != wanted {
            assert!(
                started.elapsed() < Duration::from_secs(8),
                "目录变化未生效：{name}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait("alpha", 1);
    let next = fixture.path().join("变更测试 beta.txt");
    std::fs::rename(&file, &next).unwrap();
    wait("alpha", 0);
    wait("beta", 1);
    std::fs::remove_file(next).unwrap();
    wait("beta", 0);
    let stop = Instant::now();
    drop(watcher);
    assert!(stop.elapsed() < Duration::from_secs(3));
    assert!(errors.lock().unwrap().is_empty());
}

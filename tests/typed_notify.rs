#![cfg(windows)]

use std::{
    fs::{self, OpenOptions},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::Path,
    sync::{Arc, Mutex, atomic::AtomicBool, mpsc},
    time::{Duration, Instant, UNIX_EPOCH},
};
use quick_search::{
    engine::{self, ATTR_DELETED, Index, ScanOptions},
    watch::{self, Change, ChangeKind},
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_ARCHIVE, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
    SetFileAttributesW,
};

struct Observed {
    index: Index,
    changes: Vec<Change>,
    errors: Vec<String>,
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('/', "\\")
        .to_lowercase()
}

fn active_id(index: &Index, path: &Path) -> Option<usize> {
    let wanted = path_key(path);
    index.entries().iter().enumerate().find_map(|(id, entry)| {
        (entry.attributes & ATTR_DELETED == 0 && path_key(&index.full_path(id)) == wanted)
            .then_some(id)
    })
}

fn modified_seen(state: &Observed, after: usize, path: &Path) -> bool {
    let wanted = path_key(path);
    state.changes[after..]
        .iter()
        .any(|change| change.kind == ChangeKind::Modified && path_key(&change.path) == wanted)
}

fn wait_for(state: &Mutex<Observed>, description: &str, condition: impl Fn(&Observed) -> bool) {
    // The deadline detects a missing notification, not a throughput target.
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        {
            let observed = state.lock().unwrap();
            assert!(
                observed.errors.is_empty(),
                "{description}: {:?}",
                observed.errors
            );
            if condition(&observed) {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "未收到预期的目录通知：{description}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn set_directory_modified(path: &Path, unix_seconds: u64) {
    let handle = OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .unwrap();
    handle
        .set_modified(UNIX_EPOCH + Duration::from_secs(unix_seconds))
        .unwrap();
}

fn attributes(path: &Path) -> u32 {
    let wide: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
    assert_ne!(
        attributes,
        INVALID_FILE_ATTRIBUTES,
        "{:?}",
        std::io::Error::last_os_error()
    );
    attributes
}

fn set_attributes(path: &Path, attributes: u32) {
    let wide: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    assert_ne!(
        unsafe { SetFileAttributesW(wide.as_ptr(), attributes) },
        0,
        "{:?}",
        std::io::Error::last_os_error()
    );
}

#[test]
fn typed_kernel_changes_preserve_directory_children_and_update_namespace() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let directory = root.join("已知子目录");
    let nested = directory.join("嵌套目录");
    fs::create_dir_all(&nested).unwrap();
    let kept = directory.join("保留文件.txt");
    let nested_kept = nested.join("嵌套保留.txt");
    fs::write(&kept, b"kept").unwrap();
    fs::write(&nested_kept, b"nested").unwrap();
    let options = ScanOptions {
        roots: vec![root.clone()],
        excluded: vec![],
        include_hidden: true,
    };
    let index = engine::build(&options, &AtomicBool::new(false), &|_| {}).unwrap();
    let directory_id = active_id(&index, &directory).unwrap();
    let kept_id = active_id(&index, &kept).unwrap();
    let nested_kept_id = active_id(&index, &nested_kept).unwrap();
    let initial_entry_count = index.entries().len();
    let state = Arc::new(Mutex::new(Observed {
        index,
        changes: Vec::new(),
        errors: Vec::new(),
    }));
    let callback_state = state.clone();
    let callback_options = options.clone();
    let watcher = watch::start_typed(&options.roots, move |batch| {
        let mut observed = callback_state.lock().unwrap();
        observed.errors.extend(
            batch
                .errors
                .iter()
                .map(|error| format!("{}: Windows {}", error.root.display(), error.os_error)),
        );
        if let Err(error) = observed
            .index
            .refresh_changes(&batch.changes, &callback_options)
        {
            observed.errors.push(format!("{error:#}"));
        }
        observed.changes.extend(batch.changes);
    })
    .unwrap();

    let modified: u32 = 1_700_000_123;
    let after = state.lock().unwrap().changes.len();
    set_directory_modified(&directory, u64::from(modified));
    wait_for(&state, "目录修改时间的真实Action=3", |observed| {
        modified_seen(observed, after, &directory)
            && observed.index.entries()[directory_id].modified == modified
    });
    {
        let observed = state.lock().unwrap();
        assert_eq!(active_id(&observed.index, &directory), Some(directory_id));
        assert_eq!(active_id(&observed.index, &kept), Some(kept_id));
        assert_eq!(
            active_id(&observed.index, &nested_kept),
            Some(nested_kept_id)
        );
        assert_eq!(
            observed.index.entries().len(),
            initial_entry_count,
            "纯目录元数据通知不得复制或重建子项"
        );
    }

    // Archive is a non-semantic directory attribute: no hidden/type/reparse change.
    let original_attributes = attributes(&directory);
    let changed_attributes = original_attributes ^ FILE_ATTRIBUTE_ARCHIVE;
    let after = state.lock().unwrap().changes.len();
    set_attributes(&directory, changed_attributes);
    wait_for(&state, "目录属性的真实Action=3", |observed| {
        modified_seen(observed, after, &directory)
            && observed.index.entries()[directory_id].attributes & FILE_ATTRIBUTE_ARCHIVE as u16
                == (changed_attributes & FILE_ATTRIBUTE_ARCHIVE) as u16
    });
    {
        let observed = state.lock().unwrap();
        assert_eq!(active_id(&observed.index, &directory), Some(directory_id));
        assert_eq!(active_id(&observed.index, &kept), Some(kept_id));
        assert_eq!(
            active_id(&observed.index, &nested_kept),
            Some(nested_kept_id)
        );
        assert_eq!(observed.index.entries().len(), initial_entry_count);
    }

    let created = nested.join("新增 alpha.txt");
    // Parent metadata and a child namespace change can be delivered together.
    set_attributes(&directory, original_attributes);
    fs::write(&created, b"abc").unwrap();
    wait_for(&state, "新增嵌套文件", |observed| {
        active_id(&observed.index, &created)
            .is_some_and(|id| observed.index.entries()[id].size == 3)
    });
    fs::write(&created, b"changed contents").unwrap();
    wait_for(&state, "修改嵌套文件大小", |observed| {
        active_id(&observed.index, &created)
            .is_some_and(|id| observed.index.entries()[id].size == 16)
    });
    let renamed_file = nested.join("重命名 beta.txt");
    fs::rename(&created, &renamed_file).unwrap();
    wait_for(&state, "文件重命名的旧新路径", |observed| {
        active_id(&observed.index, &created).is_none()
            && active_id(&observed.index, &renamed_file).is_some()
    });
    fs::remove_file(&renamed_file).unwrap();
    wait_for(&state, "删除嵌套文件", |observed| {
        active_id(&observed.index, &renamed_file).is_none()
    });

    let renamed_directory = root.join("重命名后的目录");
    fs::rename(&directory, &renamed_directory).unwrap();
    wait_for(&state, "目录重命名后的整个子树", |observed| {
        active_id(&observed.index, &directory).is_none()
            && active_id(&observed.index, &kept).is_none()
            && active_id(&observed.index, &nested_kept).is_none()
            && active_id(&observed.index, &renamed_directory.join("保留文件.txt")).is_some()
            && active_id(
                &observed.index,
                &renamed_directory.join("嵌套目录/嵌套保留.txt"),
            )
            .is_some()
            && observed.index.stats.files == 2
            && observed.index.stats.folders == 2
    });

    // Functional completion and release of the callback, without a speed assertion.
    let (stopped_tx, stopped_rx) = mpsc::channel();
    let dropper = std::thread::spawn(move || {
        drop(watcher);
        stopped_tx.send(()).unwrap();
    });
    stopped_rx
        .recv_timeout(Duration::from_secs(12))
        .expect("取消静默目录等待并停止监听应能完成");
    dropper.join().unwrap();
    assert_eq!(
        Arc::strong_count(&state),
        1,
        "停止后不得遗留持有回调的后台线程"
    );
    let observed = state.lock().unwrap();
    assert!(observed.errors.is_empty(), "{:?}", observed.errors);
}

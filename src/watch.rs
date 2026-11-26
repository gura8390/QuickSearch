//! 目录变化通知：内核等待，无空闲扫描；事件先聚合，再刷新受影响路径。
use anyhow::{Context, Result, bail};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChangeKind {
    Modified,
    Namespace,
    Rescan,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub path: PathBuf,
    pub kind: ChangeKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchError {
    pub root: PathBuf,
    pub os_error: u32,
}

#[derive(Clone, Default, Debug)]
pub struct ChangeBatch {
    pub changes: Vec<Change>,
    pub errors: Vec<WatchError>,
}

pub fn coalesce_changes(changes: impl IntoIterator<Item = Change>) -> Vec<Change> {
    let mut paths = HashMap::<PathBuf, ChangeKind>::new();
    for change in changes {
        paths
            .entry(change.path)
            .and_modify(|kind| *kind = (*kind).max(change.kind))
            .or_insert(change.kind);
    }
    let mut changes: Vec<_> = paths
        .into_iter()
        .map(|(path, kind)| Change { path, kind })
        .collect();
    changes.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    changes
}

#[derive(Default)]
struct Pending {
    roots: HashSet<PathBuf>,
    errors: Vec<WatchError>,
}

#[cfg(windows)]
fn rescan(root: &Path) -> ChangeBatch {
    ChangeBatch {
        changes: vec![Change {
            path: root.to_owned(),
            kind: ChangeKind::Rescan,
        }],
        errors: Vec::new(),
    }
}

#[cfg(windows)]
fn needs_rescan_retry(error: u32) -> bool {
    error == windows_sys::Win32::Foundation::ERROR_NOTIFY_ENUM_DIR
}

#[cfg(windows)]
fn enqueue(
    sender: &mpsc::SyncSender<ChangeBatch>,
    pending: &Mutex<Pending>,
    root: &Path,
    batch: ChangeBatch,
) -> bool {
    match sender.try_send(batch) {
        Ok(()) => true,
        Err(mpsc::TrySendError::Full(batch)) => {
            // Never block a worker during Drop. Preserve terminal errors even
            // if ordinary notifications have exhausted the bounded queue.
            let mut pending = pending.lock().unwrap_or_else(|error| error.into_inner());
            pending.roots.insert(root.to_owned());
            pending.errors.extend(batch.errors);
            true
        }
        Err(mpsc::TrySendError::Disconnected(_)) => false,
    }
}

#[cfg(windows)]
fn parse_notifications(root: &Path, bytes: &[u8]) -> ChangeBatch {
    use std::os::windows::ffi::OsStringExt;
    if bytes.is_empty() {
        return rescan(root);
    }
    let mut changes = Vec::new();
    let mut offset = 0usize;
    loop {
        if offset + 12 > bytes.len() {
            return rescan(root);
        }
        let next = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        let action = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap());
        let length =
            u32::from_le_bytes(bytes[offset + 8..offset + 12].try_into().unwrap()) as usize;
        if length == 0 || !length.is_multiple_of(2) || offset + 12 + length > bytes.len() {
            return rescan(root);
        }
        let kind = match action {
            3 => ChangeKind::Modified,
            1 | 2 | 4 | 5 => ChangeKind::Namespace,
            _ => return rescan(root),
        };
        let units: Vec<u16> = bytes[offset + 12..offset + 12 + length]
            .chunks_exact(2)
            .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
            .collect();
        changes.push(Change {
            path: root.join(std::ffi::OsString::from_wide(&units)),
            kind,
        });
        if next == 0 {
            break;
        }
        if next < 12 + length || !next.is_multiple_of(4) || offset + next > bytes.len() {
            return rescan(root);
        }
        offset += next;
    }
    ChangeBatch {
        changes,
        errors: Vec::new(),
    }
}

pub struct Watcher {
    stop: Arc<AtomicBool>,
    event: isize,
    workers: Vec<JoinHandle<()>>,
    collector: Option<JoinHandle<()>>,
}

pub fn start(
    roots: &[PathBuf],
    callback: impl Fn(Vec<PathBuf>) + Send + Sync + 'static,
) -> Result<Watcher> {
    start_typed(roots, move |batch| {
        for error in batch.errors {
            eprintln!(
                "目录变化监测已停止：{}（Windows {}）",
                error.root.display(),
                error.os_error
            );
        }
        callback(
            batch
                .changes
                .into_iter()
                .map(|change| change.path)
                .collect(),
        );
    })
}

#[cfg(windows)]
pub fn start_typed(
    roots: &[PathBuf],
    callback: impl Fn(ChangeBatch) + Send + Sync + 'static,
) -> Result<Watcher> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::*,
        Storage::FileSystem::*,
        System::{IO::*, Threading::*},
    };
    let stop = Arc::new(AtomicBool::new(false));
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if event.is_null() {
        return Err(std::io::Error::last_os_error()).context("无法创建目录监测停止事件");
    }
    let (tx, rx) = mpsc::sync_channel::<ChangeBatch>(256);
    let overflow = Arc::new(Mutex::new(Pending::default()));
    let mut watcher = Watcher {
        stop: stop.clone(),
        event: event as isize,
        workers: Vec::new(),
        collector: None,
    };
    let mut watched = std::collections::HashSet::new();
    for root in roots {
        let root = root
            .canonicalize()
            .with_context(|| format!("无法监测目录：{}", root.display()))?;
        if !watched.insert(root.clone()) {
            continue;
        }
        let wide: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("无法监测目录变化：{}", root.display()));
        }
        let notify_event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if notify_event.is_null() {
            unsafe { CloseHandle(handle) };
            bail!("无法创建目录变化事件");
        }
        let handle = handle as isize;
        let notify_event = notify_event as isize;
        let stop_event = event as isize;
        let thread_stop = stop.clone();
        let sender = tx.clone();
        let thread_overflow = overflow.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        watcher
            .workers
            .push(
                thread::Builder::new()
                    .name("目录通知".into())
                    .spawn(move || unsafe {
                        let handle = handle as HANDLE;
                        let notify_event = notify_event as HANDLE;
                        let mut buffer = vec![0u8; 64 * 1024];
                        let mut ready = Some(ready_tx);
                        while !thread_stop.load(Ordering::Acquire) {
                            ResetEvent(notify_event);
                            let mut overlapped: OVERLAPPED = std::mem::zeroed();
                            overlapped.hEvent = notify_event;
                            let result = ReadDirectoryChangesW(
                                handle,
                                buffer.as_mut_ptr().cast(),
                                buffer.len() as u32,
                                1,
                                FILE_NOTIFY_CHANGE_FILE_NAME
                                    | FILE_NOTIFY_CHANGE_DIR_NAME
                                    | FILE_NOTIFY_CHANGE_SIZE
                                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                                    | FILE_NOTIFY_CHANGE_ATTRIBUTES,
                                std::ptr::null_mut(),
                                &mut overlapped,
                                None,
                            );
                            let error = if result == 0 { GetLastError() } else { 0 };
                            if let Some(ready) = ready.take() {
                                let _ = ready.send(
                                    if result == 0
                                        && error != ERROR_IO_PENDING
                                        && !needs_rescan_retry(error)
                                    {
                                        Err(error)
                                    } else {
                                        Ok(())
                                    },
                                );
                            }
                            if result == 0 && error != ERROR_IO_PENDING {
                                if thread_stop.load(Ordering::Acquire) {
                                    break;
                                }
                                if needs_rescan_retry(error) {
                                    if !enqueue(&sender, &thread_overflow, &root, rescan(&root)) {
                                        break;
                                    }
                                    if WaitForSingleObject(stop_event as HANDLE, 20)
                                        == WAIT_OBJECT_0
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                let mut batch = rescan(&root);
                                batch.errors.push(WatchError {
                                    root: root.clone(),
                                    os_error: error,
                                });
                                enqueue(&sender, &thread_overflow, &root, batch);
                                break;
                            }
                            let handles = [stop_event as HANDLE, notify_event];
                            if WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE)
                                == WAIT_OBJECT_0
                            {
                                CancelIoEx(handle, &overlapped);
                                let mut ignored = 0;
                                GetOverlappedResult(handle, &overlapped, &mut ignored, 1);
                                break;
                            }
                            let mut bytes = 0;
                            if GetOverlappedResult(handle, &overlapped, &mut bytes, 0) == 0 {
                                let error = GetLastError();
                                if thread_stop.load(Ordering::Acquire) {
                                    break;
                                }
                                if needs_rescan_retry(error) {
                                    if !enqueue(&sender, &thread_overflow, &root, rescan(&root)) {
                                        break;
                                    }
                                    continue;
                                }
                                let mut batch = rescan(&root);
                                batch.errors.push(WatchError {
                                    root: root.clone(),
                                    os_error: error,
                                });
                                enqueue(&sender, &thread_overflow, &root, batch);
                                break;
                            }
                            let batch = parse_notifications(&root, &buffer[..bytes as usize]);
                            if !enqueue(&sender, &thread_overflow, &root, batch) {
                                break;
                            }
                        }
                        CloseHandle(notify_event);
                        CloseHandle(handle);
                    })?,
            );
        match ready_rx
            .recv_timeout(Duration::from_secs(5))
            .context("目录通知线程未及时完成订阅")?
        {
            Ok(()) => {}
            Err(error) => {
                return Err(std::io::Error::from_raw_os_error(error as i32))
                    .context("目录变化订阅失败");
            }
        }
    }
    drop(tx);
    let collect_stop = stop;
    watcher.collector = Some(thread::Builder::new().name("目录变化聚合".into()).spawn(
        move || {
            while let Ok(first) = rx.recv() {
                if collect_stop.load(Ordering::Acquire) {
                    break;
                }
                let started = Instant::now();
                let mut batch = first;
                while started.elapsed() < Duration::from_millis(750) {
                    match rx.recv_timeout(Duration::from_millis(120)) {
                        Ok(next) => {
                            batch.changes.extend(next.changes);
                            batch.errors.extend(next.errors);
                        }
                        Err(_) => break,
                    }
                    if batch.changes.len() > 100_000 {
                        break;
                    }
                }
                let mut pending = overflow.lock().unwrap_or_else(|error| error.into_inner());
                batch
                    .changes
                    .extend(pending.roots.drain().map(|path| Change {
                        path,
                        kind: ChangeKind::Rescan,
                    }));
                batch.errors.append(&mut pending.errors);
                drop(pending);
                if !collect_stop.load(Ordering::Acquire) {
                    batch.changes = coalesce_changes(batch.changes);
                    callback(batch);
                }
            }
        },
    )?);
    Ok(watcher)
}

#[cfg(not(windows))]
pub fn start_typed(
    _roots: &[PathBuf],
    _callback: impl Fn(ChangeBatch) + Send + Sync + 'static,
) -> Result<Watcher> {
    bail!("当前系统不支持 Windows 目录变化通知")
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Threading::SetEvent(self.event as _);
        }
        for thread in self.workers.drain(..) {
            let _ = thread.join();
        }
        if let Some(thread) = self.collector.take() {
            let _ = thread.join();
        }
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.event as _);
        }
    }
}

pub fn belongs_to(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
        || path
            .to_string_lossy()
            .trim_start_matches("\\\\?\\")
            .to_lowercase()
            .starts_with(
                &(root
                    .to_string_lossy()
                    .trim_start_matches("\\\\?\\")
                    .trim_end_matches('\\')
                    .to_lowercase()
                    + "\\"),
            )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregation_preserves_namespace_and_rescan_severity() {
        let path = PathBuf::from("parent");
        let changes = coalesce_changes([
            Change {
                path: path.clone(),
                kind: ChangeKind::Modified,
            },
            Change {
                path: path.clone(),
                kind: ChangeKind::Namespace,
            },
            Change {
                path: path.clone(),
                kind: ChangeKind::Modified,
            },
        ]);
        assert_eq!(
            changes,
            vec![Change {
                path: path.clone(),
                kind: ChangeKind::Namespace
            }]
        );
        let changes = coalesce_changes(changes.into_iter().chain([
            Change {
                path: path.clone(),
                kind: ChangeKind::Rescan,
            },
            Change {
                path: path.clone(),
                kind: ChangeKind::Namespace,
            },
        ]));
        assert_eq!(
            changes,
            vec![Change {
                path,
                kind: ChangeKind::Rescan
            }]
        );
        assert_eq!(
            coalesce_changes([
                Change {
                    path: PathBuf::from("a.txt"),
                    kind: ChangeKind::Namespace
                },
                Change {
                    path: PathBuf::from("A.txt"),
                    kind: ChangeKind::Namespace
                },
            ])
            .len(),
            2
        );
    }

    #[cfg(windows)]
    fn raw_notification(action: u32, name: &str) -> Vec<u8> {
        let units: Vec<_> = name.encode_utf16().collect();
        let mut bytes = vec![0; 12];
        bytes[4..8].copy_from_slice(&action.to_le_bytes());
        bytes[8..12].copy_from_slice(&(units.len() as u32 * 2).to_le_bytes());
        for unit in units {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes
    }

    #[cfg(windows)]
    #[test]
    fn parser_keeps_directory_metadata_and_namespace_actions_distinct() {
        let root = Path::new("D:\\fixture");
        let mut first = raw_notification(3, "父目录");
        let aligned = first.len().next_multiple_of(4);
        first.resize(aligned, 0);
        first[..4].copy_from_slice(&(aligned as u32).to_le_bytes());
        first.extend(raw_notification(1, "父目录\\子文件.txt"));
        let batch = parse_notifications(root, &first);
        assert!(batch.errors.is_empty());
        assert_eq!(batch.changes.len(), 2);
        assert_eq!(batch.changes[0].kind, ChangeKind::Modified);
        assert_eq!(batch.changes[1].kind, ChangeKind::Namespace);
        assert_eq!(batch.changes[1].path, root.join("父目录\\子文件.txt"));
        for action in [1, 2, 4, 5] {
            assert_eq!(
                parse_notifications(root, &raw_notification(action, "x")).changes[0].kind,
                ChangeKind::Namespace
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn overflow_and_bad_packets_request_rescan_without_terminal_error() {
        let root = Path::new("D:\\fixture");
        for bytes in [
            Vec::new(),
            vec![1, 2],
            raw_notification(999, "x"),
            raw_notification(3, ""),
        ] {
            let batch = parse_notifications(root, &bytes);
            assert_eq!(
                batch.changes,
                vec![Change {
                    path: root.to_owned(),
                    kind: ChangeKind::Rescan
                }]
            );
            assert!(batch.errors.is_empty());
        }
        assert!(needs_rescan_retry(1022));
        assert!(!needs_rescan_retry(5));
        // Recovery remains able to process the next valid notification.
        assert_eq!(
            parse_notifications(root, &raw_notification(3, "after-overflow")).changes[0].kind,
            ChangeKind::Modified
        );
    }

    #[cfg(windows)]
    #[test]
    fn idle_native_watchers_finish_shutdown_without_new_file_events() {
        let fixture = tempfile::tempdir().unwrap();
        let roots: Vec<_> = (0..5)
            .map(|id| {
                let path = fixture.path().join(format!("root-{id}"));
                std::fs::create_dir(&path).unwrap();
                path
            })
            .collect();
        let watcher = start_typed(&roots, |_| {}).unwrap();
        let (done, finished) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            drop(watcher);
            let _ = done.send(());
        });
        finished
            .recv_timeout(Duration::from_secs(2))
            .expect("空闲目录订阅没有响应退出事件");
        worker.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn full_queue_retains_terminal_error_without_blocking_worker() {
        let root = PathBuf::from("D:\\fixture");
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.try_send(ChangeBatch::default()).unwrap();
        let pending = Arc::new(Mutex::new(Pending::default()));
        let worker_pending = pending.clone();
        let worker_root = root.clone();
        let worker_sender = sender.clone();
        let (done, finished) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let mut batch = rescan(&worker_root);
            batch.errors.push(WatchError {
                root: worker_root.clone(),
                os_error: 5,
            });
            let _ = done.send(enqueue(
                &worker_sender,
                &worker_pending,
                &worker_root,
                batch,
            ));
        });
        assert!(finished.recv_timeout(Duration::from_secs(2)).unwrap());
        worker.join().unwrap();
        let state = pending.lock().unwrap();
        assert!(state.roots.contains(&root));
        assert_eq!(
            state.errors,
            vec![WatchError {
                root: root.clone(),
                os_error: 5
            }]
        );
        drop(state);
        drop(receiver);
        assert!(!enqueue(&sender, &pending, &root, rescan(&root)));
    }
}

//! Preview-only continuous host feed. The host owns no Index or search cache.
//! A barrier describes delivered user-mode events, not a fictitious kernel
//! notification fence. Late events remain in this same feed until acknowledged.
use crate::{
    engine::{Index, ScanOptions},
    ntfs::JournalCursor,
    query::SortOrder,
    watch::{self, Change, ChangeBatch, ChangeKind, WatchError},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub const RPC_MESSAGE: u32 = 0x8000 + 62;
const MAX_PATHS: usize = 4096;
const MAX_PENDING_BYTES: usize = 2 * 1024 * 1024;
const MAX_RPC_BYTES: usize = 8 * 1024 * 1024;
const MAX_UI_BYTES: usize = 32 * 1024;
const RPC_TIMEOUT_MS: u32 = 3000;
const STARTUP_RECEIPT: &str = "startup-snapshot.json";
const WAKE_NAME_ORDER: &str = "wake-name-order.bin";

pub fn save_wake_name_order(
    data_dir: &Path,
    index: &Index,
    checksum: u64,
    sort: SortOrder,
) -> Result<bool> {
    let (_database_guard, fingerprint) = open_snapshot(&data_dir.join("index.db"))?;
    ensure!(
        fingerprint.wire_checksum == checksum,
        "休眠排序与已保存索引不符"
    );
    index.write_wake_order(&data_dir.join(WAKE_NAME_ORDER), checksum, sort)
}

pub fn discard_wake_name_order(data_dir: &Path) {
    let _ = std::fs::remove_file(data_dir.join(WAKE_NAME_ORDER));
}

fn event_name(pid: u32, nonce: &str) -> String {
    let token: String = nonce.chars().filter(char::is_ascii_hexdigit).collect();
    format!("Local\\QuickSearchPreviewWake-{pid}-{token}")
}
struct OwnedHandle(isize);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.0 != 0 && self.0 != -1 {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0 as _) };
        }
    }
}
#[derive(Clone)]
struct WakeEvent(Arc<OwnedHandle>);
impl WakeEvent {
    #[cfg(windows)]
    fn create(name: &str) -> Result<Self> {
        use windows_sys::Win32::{Foundation::*, System::Threading::*};
        let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
        let error = unsafe { GetLastError() };
        ensure!(
            !raw.is_null(),
            "无法创建后台通知事件：{}",
            std::io::Error::from_raw_os_error(error as i32)
        );
        let result = Self(Arc::new(OwnedHandle(raw as isize)));
        ensure!(error != ERROR_ALREADY_EXISTS, "后台通知事件标识已被占用");
        Ok(result)
    }
    #[cfg(windows)]
    fn open(name: &str) -> Result<Self> {
        use windows_sys::Win32::System::Threading::*;
        let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let raw = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
        ensure!(
            !raw.is_null(),
            "无法打开后台通知事件：{}",
            std::io::Error::last_os_error()
        );
        Ok(Self(Arc::new(OwnedHandle(raw as isize))))
    }
    #[cfg(windows)]
    fn set(&self) -> Result<()> {
        ensure!(
            unsafe { windows_sys::Win32::System::Threading::SetEvent(self.0.0 as _) } != 0,
            "无法设置后台通知事件"
        );
        Ok(())
    }
    #[cfg(windows)]
    fn reset(&self) -> Result<()> {
        ensure!(
            unsafe { windows_sys::Win32::System::Threading::ResetEvent(self.0.0 as _) } != 0,
            "无法重置后台通知事件"
        );
        Ok(())
    }
    #[cfg(windows)]
    fn wait(&self, timeout: u32) -> Result<bool> {
        use windows_sys::Win32::{Foundation::*, System::Threading::*};
        match unsafe { WaitForSingleObject(self.0.0 as _, timeout) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(std::io::Error::last_os_error()).context("等待后台通知事件失败"),
        }
    }
    #[cfg(not(windows))]
    fn create(_: &str) -> Result<Self> {
        bail!("当前系统不支持后台通知事件")
    }
    #[cfg(not(windows))]
    fn open(_: &str) -> Result<Self> {
        bail!("当前系统不支持后台通知事件")
    }
    #[cfg(not(windows))]
    fn set(&self) -> Result<()> {
        bail!("当前系统不支持后台通知事件")
    }
    #[cfg(not(windows))]
    fn reset(&self) -> Result<()> {
        bail!("当前系统不支持后台通知事件")
    }
    #[cfg(not(windows))]
    fn wait(&self, _: u32) -> Result<bool> {
        bail!("当前系统不支持后台通知事件")
    }
}
struct OwnerProcess(OwnedHandle);
impl OwnerProcess {
    #[cfg(windows)]
    fn open(pid: u32, expected_created: u64) -> Result<Self> {
        use windows_sys::Win32::System::Threading::*;
        let raw = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        ensure!(!raw.is_null(), "后台宿主进程不可读");
        let result = Self(OwnedHandle(raw as isize));
        let mut created = unsafe { std::mem::zeroed() };
        let mut exit = created;
        let mut kernel = created;
        let mut user = created;
        ensure!(
            unsafe { GetProcessTimes(raw, &mut created, &mut exit, &mut kernel, &mut user) } != 0,
            "无法读取后台宿主创建时间"
        );
        ensure!(
            (((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64)
                == expected_created
                && result.alive()?,
            "后台宿主进程身份已变化"
        );
        Ok(result)
    }
    #[cfg(windows)]
    fn alive(&self) -> Result<bool> {
        use windows_sys::Win32::{Foundation::*, System::Threading::*};
        match unsafe { WaitForSingleObject(self.0.0 as _, 0) } {
            WAIT_OBJECT_0 => Ok(false),
            WAIT_TIMEOUT => Ok(true),
            _ => Err(std::io::Error::last_os_error()).context("无法等待后台宿主退出"),
        }
    }
    #[cfg(not(windows))]
    fn open(_: u32, _: u64) -> Result<Self> {
        bail!("当前系统不支持后台恢复")
    }
    #[cfg(not(windows))]
    fn alive(&self) -> Result<bool> {
        bail!("当前系统不支持后台恢复")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub created: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Endpoint {
    pub hwnd: isize,
    pub host_pid: u32,
    pub host_created: u64,
    pub nonce: String,
    pub scope_key: String,
    pub profile: PathBuf,
    pub event_name: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DatabaseFingerprint {
    pub bytes: u64,
    pub volume_serial32: u32,
    pub file_index: u64,
    pub created: u64,
    pub modified: u64,
    pub wire_checksum: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SnapshotReceipt {
    pub schema: String,
    pub host: ProcessIdentity,
    pub nonce: String,
    pub scope_key: String,
    pub database: DatabaseFingerprint,
    pub applied_seq: u64,
    #[serde(default)]
    pub prepared_name_bytes: Option<u64>,
    #[serde(default)]
    pub name_order_saved: bool,
    pub ui_state: serde_json::Value,
    pub fast_resume: bool,
    pub reason: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct StartupReceipt {
    schema: String,
    scope_key: String,
    database: DatabaseFingerprint,
    cursors: Vec<JournalCursor>,
    prepared_name_bytes: Option<u64>,
}

pub struct DurableSnapshot {
    pub index: Index,
    pub cursors: Vec<JournalCursor>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResumeHint {
    pub fast_resume: bool,
    pub reason: Option<String>,
    pub receipt: Option<SnapshotReceipt>,
}
#[derive(Clone, Debug, Serialize)]
pub struct MonitorCoverage {
    pub root: String,
    pub root_was_lossy: bool,
    pub watched: bool,
    pub os_error: Option<u32>,
    pub message: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct FeedStatus {
    pub enabled: bool,
    pub watcher_healthy: bool,
    pub fast_eligible: bool,
    pub latest_seq: u64,
    pub acknowledged_seq: u64,
    pub pending_paths: usize,
    pub pending_bytes: usize,
    pub received_batches: u64,
    pub overflows: u64,
    pub reason: Option<String>,
    pub worker: Option<ProcessIdentity>,
    pub monitor_coverage: Vec<MonitorCoverage>,
}

// Preserve Windows names, including unpaired UTF-16. Never replay a lossy path.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct WirePath(Vec<u16>);
impl WirePath {
    fn encode(path: &Path) -> Self {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            Self(path.as_os_str().encode_wide().collect())
        }
        #[cfg(not(windows))]
        {
            Self(path.to_string_lossy().encode_utf16().collect())
        }
    }
    fn decode(&self) -> Result<PathBuf> {
        ensure!(
            self.0.len() <= 32768 && !self.0.contains(&0),
            "恢复路径长度或内容无效"
        );
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            Ok(std::ffi::OsString::from_wide(&self.0).into())
        }
        #[cfg(not(windows))]
        {
            Ok(String::from_utf16(&self.0)
                .context("恢复路径编码无效")?
                .into())
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct WireChange {
    path: WirePath,
    kind: u8,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct WireError {
    root: WirePath,
    os_error: u32,
}
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
struct WireBatch {
    changes: Vec<WireChange>,
    errors: Vec<WireError>,
    through: u64,
    fast_valid: bool,
    reason: Option<String>,
}
impl WireBatch {
    fn decode(self) -> Result<ChangeBatch> {
        ensure!(
            self.changes.len() <= MAX_PATHS && self.errors.len() <= 256,
            "恢复通知数量超过上限"
        );
        let changes = self
            .changes
            .into_iter()
            .map(|c| {
                Ok(Change {
                    path: c.path.decode()?,
                    kind: match c.kind {
                        0 => ChangeKind::Modified,
                        1 => ChangeKind::Namespace,
                        2 => ChangeKind::Rescan,
                        _ => bail!("恢复通知类型无效"),
                    },
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let errors = self
            .errors
            .into_iter()
            .map(|e| {
                Ok(WatchError {
                    root: e.root.decode()?,
                    os_error: e.os_error,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(ChangeBatch { changes, errors })
    }
}
#[derive(Clone)]
struct PendingChange {
    kind: ChangeKind,
    seq: u64,
}
struct State {
    roots: Vec<PathBuf>,
    enabled: bool,
    healthy: bool,
    eligible: bool,
    reason: Option<String>,
    invalid_seq: u64,
    latest: u64,
    acknowledged: u64,
    delivered: u64,
    pending: HashMap<PathBuf, PendingChange>,
    pending_rescans: HashSet<PathBuf>,
    pending_bytes: usize,
    errors: Vec<(u64, WatchError)>,
    batches: u64,
    overflows: u64,
    exiting: bool,
    worker: Option<ProcessIdentity>,
    receipt: Option<SnapshotReceipt>,
    hint: Option<ResumeHint>,
    signal: Option<WakeEvent>,
    terminal_errors: HashMap<PathBuf, WatchError>,
    root_messages: HashMap<PathBuf, String>,
    watched: HashMap<PathBuf, bool>,
}
fn normalized_path_key(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    if let Some(unc) = text.strip_prefix("\\\\?\\UNC\\") {
        Some(crate::engine::path_key(&format!("\\\\{unc}")))
    } else {
        Some(crate::engine::path_key(
            text.strip_prefix("\\\\?\\").unwrap_or(text),
        ))
    }
}
fn charge(path: &Path) -> usize {
    path.as_os_str().len().saturating_add(256)
}
impl State {
    fn new(roots: Vec<PathBuf>, enabled: bool) -> Self {
        Self {
            roots,
            enabled,
            healthy: enabled,
            eligible: false,
            reason: Some("本次宿主尚无已验证的休眠快照".into()),
            invalid_seq: 0,
            latest: 0,
            acknowledged: 0,
            delivered: 0,
            pending: HashMap::new(),
            pending_rescans: HashSet::new(),
            pending_bytes: 0,
            errors: Vec::new(),
            batches: 0,
            overflows: 0,
            exiting: false,
            worker: None,
            receipt: None,
            hint: None,
            signal: None,
            terminal_errors: HashMap::new(),
            root_messages: HashMap::new(),
            watched: HashMap::new(),
        }
    }
    fn invalidate(&mut self, reason: &str) {
        self.eligible = false;
        self.reason = Some(reason.into());
        self.invalid_seq = self.latest;
        self.receipt = None;
    }
    fn add(&mut self, batch: ChangeBatch) {
        if batch.changes.is_empty() && batch.errors.is_empty() {
            return;
        }
        self.latest = self.latest.saturating_add(1);
        self.batches = self.batches.saturating_add(1);
        if !batch.errors.is_empty() {
            self.healthy = false;
            self.invalidate("目录监测已报告失败，必须重新建立监测并校准索引");
            for error in batch.errors.into_iter().take(256) {
                self.watched.insert(error.root.clone(), false);
                self.terminal_errors
                    .insert(error.root.clone(), error.clone());
                self.errors.push((self.latest, error));
            }
            if self.errors.len() > 256 {
                self.errors.drain(..self.errors.len() - 256);
            }
        }
        for change in batch.changes {
            // While no worker has polled a pending subtree rescan, that scan
            // already covers every later change below it. Keep one marker
            // instead of filling the sleeping host with paths and overflowing
            // into the same whole-root scan again. A delivered marker must
            // never absorb later changes: its scan may already have passed
            // the changed entry before the worker acknowledges that batch.
            let covered = self
                .pending_rescans
                .iter()
                .find(|path| {
                    self.pending
                        .get(*path)
                        .is_some_and(|pending| pending.seq > self.delivered)
                        && change.path.starts_with(path)
                })
                .cloned();
            if let Some(path) = covered {
                self.pending
                    .get_mut(&path)
                    .expect("重扫标记必须仍在待处理队列")
                    .seq = self.latest;
                continue;
            }
            if change.kind == ChangeKind::Rescan {
                self.pending_rescans.insert(change.path.clone());
            }
            if let Some(old) = self.pending.get_mut(&change.path) {
                old.kind = old.kind.max(change.kind);
                old.seq = self.latest;
            } else {
                self.pending_bytes = self.pending_bytes.saturating_add(charge(&change.path));
                self.pending.insert(
                    change.path,
                    PendingChange {
                        kind: change.kind,
                        seq: self.latest,
                    },
                );
            }
            if self.pending.len() > MAX_PATHS || self.pending_bytes > MAX_PENDING_BYTES {
                self.overflows = self.overflows.saturating_add(1);
                self.invalidate("后台变更缓冲已满，需完整校准后才能快速恢复");
                self.pending.clear();
                self.pending_rescans.clear();
                self.pending_bytes = 0;
                for root in &self.roots {
                    self.pending_rescans.insert(root.clone());
                    self.pending_bytes += charge(root);
                    self.pending.insert(
                        root.clone(),
                        PendingChange {
                            kind: ChangeKind::Rescan,
                            seq: self.latest,
                        },
                    );
                }
                break;
            }
        }
        if self
            .signal
            .as_ref()
            .is_some_and(|signal| signal.set().is_err())
        {
            self.healthy = false;
            self.invalidate("后台通知事件无法发出，必须重新建立监测");
        }
    }
    fn poll(&mut self) -> Result<WireBatch> {
        // No cut-over: even callbacks delayed in the native/coalescing queue
        // after this point remain assigned later sequences and are forwarded.
        self.receipt = None;
        if let Some(signal) = &self.signal {
            signal.reset()?;
        }
        let mut changes: Vec<_> = self.pending.iter().collect();
        changes.sort_unstable_by(|a, b| a.0.cmp(b.0));
        self.delivered = self.latest;
        Ok(WireBatch {
            through: self.delivered,
            fast_valid: self.enabled && self.healthy && self.eligible,
            reason: self.reason.clone(),
            changes: changes
                .into_iter()
                .map(|(p, c)| WireChange {
                    path: WirePath::encode(p),
                    kind: match c.kind {
                        ChangeKind::Modified => 0,
                        ChangeKind::Namespace => 1,
                        ChangeKind::Rescan => 2,
                    },
                })
                .collect(),
            errors: self
                .errors
                .iter()
                .map(|(_, e)| WireError {
                    root: WirePath::encode(&e.root),
                    os_error: e.os_error,
                })
                .collect(),
        })
    }
    fn ack(&mut self, seq: u64) -> Result<()> {
        ensure!(
            seq >= self.acknowledged && seq <= self.delivered,
            "恢复确认序号越界"
        );
        self.pending.retain(|_, c| c.seq > seq);
        self.pending_rescans
            .retain(|path| self.pending.contains_key(path));
        self.errors.retain(|(s, _)| *s > seq);
        self.pending_bytes = self.pending.keys().map(|p| charge(p)).sum();
        self.acknowledged = seq;
        Ok(())
    }
    fn reissue_terminal_errors(&mut self) {
        if self.terminal_errors.is_empty() {
            return;
        }
        self.latest = self.latest.saturating_add(1);
        self.errors = self
            .terminal_errors
            .values()
            .cloned()
            .map(|error| (self.latest, error))
            .collect();
        if let Some(signal) = &self.signal {
            let _ = signal.set();
        }
    }
    fn status(&self) -> FeedStatus {
        FeedStatus {
            enabled: self.enabled,
            watcher_healthy: self.healthy,
            fast_eligible: self.eligible,
            latest_seq: self.latest,
            acknowledged_seq: self.acknowledged,
            pending_paths: self.pending.len(),
            pending_bytes: self.pending_bytes,
            received_batches: self.batches,
            overflows: self.overflows,
            reason: self.reason.clone(),
            worker: self.worker.clone(),
            monitor_coverage: self
                .roots
                .iter()
                .map(|root| MonitorCoverage {
                    root: root.to_string_lossy().into_owned(),
                    root_was_lossy: root.to_str().is_none(),
                    watched: self.watched.get(root).copied().unwrap_or(false),
                    os_error: self.terminal_errors.get(root).map(|e| e.os_error),
                    message: self.root_messages.get(root).cloned(),
                })
                .collect(),
        }
    }
    fn monitor_ready(&self) -> bool {
        // Overflow invalidates an old snapshot, not the live native watches.
        // A separate USN replay proves and repairs the missing history; a
        // lifetime diagnostic counter cannot permanently forbid that replay.
        self.enabled
            && self.healthy
            && self
                .roots
                .iter()
                .all(|root| self.watched.get(root) == Some(&true))
    }
}

pub fn scope_key(options: &ScanOptions) -> Result<String> {
    serde_json::to_string(&(
        options
            .roots
            .iter()
            .map(|p| WirePath::encode(p))
            .collect::<Vec<_>>(),
        options
            .excluded
            .iter()
            .map(|p| WirePath::encode(p))
            .collect::<Vec<_>>(),
        options.include_hidden,
    ))
    .context("无法编码恢复范围")
}
pub struct HostFeed {
    state: Arc<Mutex<State>>,
    _watchers: Vec<watch::Watcher>,
    data_dir: PathBuf,
    host: ProcessIdentity,
    nonce: String,
    scope: String,
    signal: WakeEvent,
}
impl HostFeed {
    pub fn start(options: &ScanOptions, enabled: bool, data_dir: &Path) -> Result<Self> {
        crate::engine::prepare_path_keys()?;
        ensure!(
            !options.roots.is_empty()
                && options.roots.len() <= 256
                && options.roots.iter().map(|p| charge(p)).sum::<usize>() <= MAX_PENDING_BYTES,
            "后台监测范围数量或大小无效"
        );
        let data_dir = data_dir.canonicalize().context("恢复配置目录不存在")?;
        let scope = scope_key(options)?;
        let host = current_identity()?;
        let nonce = new_nonce()?;
        let signal = WakeEvent::create(&event_name(host.pid, &nonce))?;
        let state = Arc::new(Mutex::new(State::new(
            options
                .roots
                .iter()
                .map(|root| root.canonicalize().unwrap_or_else(|_| root.clone()))
                .collect(),
            enabled,
        )));
        state
            .lock()
            .map_err(|_| anyhow::anyhow!("后台恢复锁不可用"))?
            .signal = Some(signal.clone());
        let own = normalized_path_key(&data_dir).context("恢复目录编码无效")?;
        let own_prefix = own.clone() + "\\";
        let excluded: Vec<_> = options
            .excluded
            .iter()
            .filter_map(|p| normalized_path_key(p))
            .collect();
        let callback_state = state.clone();
        let callback: Arc<dyn Fn(ChangeBatch) + Send + Sync> = Arc::new(move |mut batch| {
            batch.changes.retain(|c| {
                let Some(key) = normalized_path_key(&c.path) else {
                    return true;
                };
                key != own
                    && !key.starts_with(&own_prefix)
                    && !excluded
                        .iter()
                        .any(|p| key == *p || key.starts_with(&(p.clone() + "\\")))
            });
            callback_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .add(batch);
        });
        let mut watchers = Vec::new();
        if enabled {
            let receiver = callback.clone();
            match watch::start_typed(&options.roots, move |batch| receiver(batch)) {
                Ok(watcher) => {
                    watchers.push(watcher);
                    let mut state = state
                        .lock()
                        .map_err(|_| anyhow::anyhow!("后台恢复锁不可用"))?;
                    state.watched = state
                        .roots
                        .iter()
                        .cloned()
                        .map(|root| {
                            let watched = !state.terminal_errors.contains_key(&root);
                            (root, watched)
                        })
                        .collect();
                }
                Err(_) => {
                    // A failed bulk start drops all its native workers. Keep
                    // settings reachable and retry separately so good roots
                    // are monitored rather than misreporting global coverage.
                    for root in &options.roots {
                        let receiver = callback.clone();
                        match watch::start_typed(std::slice::from_ref(root), move |batch| {
                            receiver(batch)
                        }) {
                            Ok(watcher) => {
                                watchers.push(watcher);
                                let root = root.canonicalize().unwrap_or_else(|_| root.clone());
                                let mut state = state
                                    .lock()
                                    .map_err(|_| anyhow::anyhow!("后台恢复锁不可用"))?;
                                let watched = !state.terminal_errors.contains_key(&root);
                                state.watched.insert(root, watched);
                            }
                            Err(error) => {
                                let code = error
                                    .chain()
                                    .find_map(|cause| {
                                        cause
                                            .downcast_ref::<std::io::Error>()
                                            .and_then(|io| io.raw_os_error())
                                    })
                                    .unwrap_or(31)
                                    as u32;
                                let root = root.canonicalize().unwrap_or_else(|_| root.clone());
                                let mut state = state
                                    .lock()
                                    .map_err(|_| anyhow::anyhow!("后台恢复锁不可用"))?;
                                state
                                    .root_messages
                                    .insert(root.clone(), format!("无法监测此根目录：{error:#}"));
                                state.add(ChangeBatch {
                                    changes: Vec::new(),
                                    errors: vec![WatchError {
                                        root,
                                        os_error: code,
                                    }],
                                });
                            }
                        }
                    }
                }
            }
        }
        Ok(Self {
            state,
            _watchers: watchers,
            data_dir,
            host,
            nonce,
            scope,
            signal,
        })
    }
    pub fn endpoint(&self, hwnd: isize) -> Endpoint {
        Endpoint {
            hwnd,
            host_pid: self.host.pid,
            host_created: self.host.created,
            nonce: self.nonce.clone(),
            scope_key: self.scope.clone(),
            profile: self.data_dir.clone(),
            event_name: event_name(self.host.pid, &self.nonce),
        }
    }
    pub fn register_worker(&mut self, pid: u32) -> Result<()> {
        let identity = process_identity(pid)?;
        ensure_same_image(pid)?;
        let mut s = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("后台恢复锁不可用"))?;
        s.worker = Some(identity);
        s.hint = None;
        s.delivered = s.acknowledged;
        s.reissue_terminal_errors();
        Ok(())
    }
    pub fn status(&self) -> FeedStatus {
        let _keep_event_alive = &self.signal;
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status()
    }
    pub fn invalidate_snapshot(&self, reason: &str) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .invalidate(reason);
    }
    pub fn begin_exit(&mut self) -> Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("后台恢复锁不可用"))?;
        state.exiting = true;
        state.invalidate("应用正在退出，未完成的休眠快照不可快速恢复");
        Ok(())
    }
    /// Root's supervisor WindowProc calls this only for RPC_MESSAGE. The
    /// message carries no sender-owned pointer; all paths are fixed below.
    pub fn on_request(&mut self) -> isize {
        match self.handle_request() {
            Ok(()) => 1,
            Err(_) => 0,
        }
    }
    fn handle_request(&mut self) -> Result<()> {
        let worker = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("后台恢复锁不可用"))?
            .worker
            .clone()
            .context("尚未登记搜索进程")?;
        let request: Request = read_json(&request_path(&self.data_dir, worker.pid))?;
        ensure!(
            request.worker == worker
                && request.host == self.host
                && request.nonce == self.nonce
                && request.scope_key == self.scope,
            "恢复请求身份或范围不符"
        );
        ensure!(
            process_identity(worker.pid)? == worker,
            "搜索进程身份已变化"
        );
        ensure_same_image(worker.pid)?;
        let mut response = Response {
            request_id: request.request_id,
            host: self.host.clone(),
            nonce: self.nonce.clone(),
            hint: None,
            batch: None,
            receipt: None,
            monitor_ready: None,
            error: None,
        };
        let result = (|| -> Result<()> {
            match request.operation {
                Operation::Hello => {
                    let mut s = self
                        .state
                        .lock()
                        .map_err(|_| anyhow::anyhow!("后台恢复锁不可用"))?;
                    if s.hint.is_none() {
                        let receipt = s.receipt.take();
                        let fast = s.enabled
                            && s.healthy
                            && s.eligible
                            && receipt.as_ref().is_some_and(|r| r.fast_resume);
                        s.hint = Some(ResumeHint {
                            fast_resume: fast,
                            reason: if fast { None } else { s.reason.clone() },
                            receipt,
                        });
                    }
                    response.hint = s.hint.clone();
                }
                Operation::ResumeValidity => {
                    let state = self
                        .state
                        .lock()
                        .map_err(|_| anyhow::anyhow!("后台恢复锁不可用"))?;
                    let mut hint = state.hint.clone().context("尚未发放恢复凭据")?;
                    hint.fast_resume &= state.enabled && state.healthy && state.eligible;
                    if !hint.fast_resume {
                        hint.reason = state.reason.clone();
                    }
                    response.hint = Some(hint);
                }
                Operation::MonitorReady => {
                    let state = self
                        .state
                        .lock()
                        .map_err(|_| anyhow::anyhow!("后台恢复锁不可用"))?;
                    response.monitor_ready = Some(state.monitor_ready());
                }
                Operation::Poll => {
                    response.batch = Some(
                        self.state
                            .lock()
                            .map_err(|_| anyhow::anyhow!("后台恢复锁不可用"))?
                            .poll()?,
                    )
                }
                Operation::Ack { seq } => self
                    .state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("后台恢复锁不可用"))?
                    .ack(seq)?,
                Operation::Commit {
                    seq,
                    database,
                    ui_state,
                    full_rebuild,
                    prepared_name_bytes,
                    name_order_saved,
                } => {
                    ensure!(
                        serde_json::to_vec(&ui_state)?.len() <= MAX_UI_BYTES,
                        "界面恢复状态过大"
                    );
                    let (_guard, actual) = open_snapshot(&self.data_dir.join("index.db"))?;
                    ensure!(database == actual, "休眠保存的索引已变化");
                    let mut s = self
                        .state
                        .lock()
                        .map_err(|_| anyhow::anyhow!("后台恢复锁不可用"))?;
                    ensure!(!s.exiting, "应用正在退出，不再确认休眠快照");
                    ensure!(seq == s.acknowledged, "休眠快照与已处理通知边界不符");
                    if full_rebuild && s.enabled && s.healthy && seq >= s.invalid_seq {
                        s.eligible = true;
                        s.reason = None;
                    }
                    let fast = s.enabled && s.healthy && s.eligible;
                    let receipt = SnapshotReceipt {
                        schema: "quicksearch.preview-resume.v1".into(),
                        host: self.host.clone(),
                        nonce: self.nonce.clone(),
                        scope_key: self.scope.clone(),
                        database,
                        applied_seq: seq,
                        prepared_name_bytes,
                        name_order_saved,
                        ui_state,
                        fast_resume: fast,
                        reason: s.reason.clone(),
                    };
                    write_json(&self.data_dir.join("preview-resume-receipt.json"), &receipt)?;
                    s.receipt = Some(receipt.clone());
                    response.receipt = Some(receipt);
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            response.error = Some(format!("{error:#}"));
        }
        write_json(&response_path(&self.data_dir, worker.pid), &response)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op")]
enum Operation {
    Hello,
    ResumeValidity,
    MonitorReady,
    Poll,
    Ack {
        seq: u64,
    },
    Commit {
        seq: u64,
        database: DatabaseFingerprint,
        ui_state: serde_json::Value,
        full_rebuild: bool,
        #[serde(default)]
        prepared_name_bytes: Option<u64>,
        #[serde(default)]
        name_order_saved: bool,
    },
}
#[derive(Serialize, Deserialize)]
struct Request {
    request_id: u64,
    host: ProcessIdentity,
    worker: ProcessIdentity,
    nonce: String,
    scope_key: String,
    operation: Operation,
}
#[derive(Serialize, Deserialize)]
struct Response {
    request_id: u64,
    host: ProcessIdentity,
    nonce: String,
    hint: Option<ResumeHint>,
    batch: Option<WireBatch>,
    receipt: Option<SnapshotReceipt>,
    #[serde(default)]
    monitor_ready: Option<bool>,
    error: Option<String>,
}
struct Client {
    endpoint: Endpoint,
    data_dir: PathBuf,
    worker: ProcessIdentity,
    next_request: u64,
    hint: ResumeHint,
}
#[derive(Clone)]
pub struct ResumeClient {
    inner: Arc<Mutex<Client>>,
}
impl ResumeClient {
    pub fn connect(endpoint: &Endpoint, data_dir: &Path) -> Result<Self> {
        crate::engine::prepare_path_keys()?;
        let profile = data_dir.canonicalize().context("恢复配置目录不存在")?;
        ensure!(
            crate::engine::path_key(&profile.to_string_lossy())
                == crate::engine::path_key(&endpoint.profile.to_string_lossy()),
            "恢复配置目录不符"
        );
        validate_endpoint(endpoint)?;
        let mut client = Client {
            endpoint: endpoint.clone(),
            data_dir: profile,
            worker: current_identity()?,
            next_request: 0,
            hint: ResumeHint {
                fast_resume: false,
                reason: Some("尚未取得恢复凭据".into()),
                receipt: None,
            },
        };
        let mut last = None;
        for _ in 0..25 {
            match client.request(Operation::Hello) {
                Ok(reply) => {
                    client.hint = reply.hint.context("后台未返回恢复凭据")?;
                    return Ok(Self {
                        inner: Arc::new(Mutex::new(client)),
                    });
                }
                Err(error) => {
                    last = Some(error);
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("后台恢复连接失败")))
    }
    pub fn hint(&self) -> ResumeHint {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .hint
            .clone()
    }
    pub fn startup_monitor_ready(&self) -> Result<bool> {
        self.inner
            .lock()
            .map_err(|_| anyhow::anyhow!("恢复客户端锁不可用"))?
            .request(Operation::MonitorReady)?
            .monitor_ready
            .context("后台未确认监测范围")
    }
    /// Recheck host eligibility after the worker has attached its journal.
    pub fn confirm_loaded_snapshot(&self, snapshot: LoadedHandoff) -> Result<Option<Index>> {
        let mut client = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("恢复客户端锁不可用"))?;
        let current = client
            .request(Operation::ResumeValidity)?
            .hint
            .context("后台未返回恢复有效性")?;
        if !current.fast_resume {
            client.hint.fast_resume = false;
            client.hint.reason = current.reason;
        }
        Ok(current.fast_resume.then_some(snapshot.index))
    }
    pub fn commit_snapshot(
        &self,
        applied_seq: u64,
        ui_state: serde_json::Value,
        full_rebuild: bool,
        prepared_name_bytes: Option<u64>,
        name_order_saved: bool,
    ) -> Result<SnapshotReceipt> {
        let mut c = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("恢复客户端锁不可用"))?;
        let (_guard, database) = open_snapshot(&c.data_dir.join("index.db"))?;
        c.request(Operation::Commit {
            seq: applied_seq,
            database,
            ui_state,
            full_rebuild,
            prepared_name_bytes,
            name_order_saved,
        })?
        .receipt
        .context("后台未返回休眠收据")
    }
    fn poll(&self) -> Result<WireBatch> {
        let mut client = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("恢复客户端锁不可用"))?;
        let batch = client
            .request(Operation::Poll)?
            .batch
            .context("后台未返回通知批次")?;
        if !batch.fast_valid {
            client.hint.fast_resume = false;
            client.hint.reason = batch.reason.clone();
        }
        Ok(batch)
    }
    fn ack(&self, seq: u64) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| anyhow::anyhow!("恢复客户端锁不可用"))?
            .request(Operation::Ack { seq })?;
        Ok(())
    }
}
impl Client {
    fn request(&mut self, operation: Operation) -> Result<Response> {
        validate_endpoint(&self.endpoint)?;
        self.next_request = self
            .next_request
            .checked_add(1)
            .context("恢复请求序号耗尽")?;
        let request = Request {
            request_id: self.next_request,
            host: ProcessIdentity {
                pid: self.endpoint.host_pid,
                created: self.endpoint.host_created,
            },
            worker: self.worker.clone(),
            nonce: self.endpoint.nonce.clone(),
            scope_key: self.endpoint.scope_key.clone(),
            operation,
        };
        write_json(&request_path(&self.data_dir, self.worker.pid), &request)?;
        signal(&self.endpoint)?;
        let response: Response = read_json(&response_path(&self.data_dir, self.worker.pid))?;
        ensure!(
            response.request_id == self.next_request
                && response.host == request.host
                && response.nonce == self.endpoint.nonce,
            "恢复响应身份或序号不符"
        );
        if let Some(error) = &response.error {
            bail!("后台恢复请求失败：{error}");
        }
        Ok(response)
    }
}

pub struct LoadedHandoff {
    index: Index,
    pub startup_cursors: Vec<JournalCursor>,
    // Keep Windows deny-write/delete sharing through the validity recheck.
    _guard: File,
}

/// Validates on-disk data only. The caller must confirm the handoff after
/// attaching its journal, then replay and publish before serving results.
pub fn load_handoff_snapshot(
    client: &ResumeClient,
    options: &ScanOptions,
    empty_sort: Option<SortOrder>,
) -> Result<Option<LoadedHandoff>> {
    let (path, expected, prepared_name_bytes, name_order_saved) = {
        let c = client
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("恢复客户端锁不可用"))?;
        if !c.hint.fast_resume {
            return Ok(None);
        }
        let receipt = c.hint.receipt.as_ref().context("快速恢复缺少快照收据")?;
        ensure!(
            receipt.schema == "quicksearch.preview-resume.v1"
                && receipt.fast_resume
                && receipt.nonce == c.endpoint.nonce
                && receipt.scope_key == scope_key(options)?
                && receipt.host
                    == ProcessIdentity {
                        pid: c.endpoint.host_pid,
                        created: c.endpoint.host_created
                    },
            "恢复收据身份或范围无效"
        );
        (
            c.data_dir.join("index.db"),
            receipt.database.clone(),
            receipt.prepared_name_bytes,
            receipt.name_order_saved,
        )
    };
    let (mut guard, actual) = open_snapshot(&path)?;
    ensure!(actual == expected, "索引文件与休眠收据不符，必须重新校准");
    let startup_cursors = path
        .parent()
        .and_then(|dir| read_startup_receipt(dir, options).ok().flatten())
        .filter(|receipt| receipt.database == actual)
        .map_or_else(Vec::new, |receipt| receipt.cursors);
    let order_path = path.with_file_name(WAKE_NAME_ORDER);
    let index = load_pinned_index(
        &path,
        &mut guard,
        &expected,
        prepared_name_bytes,
        empty_sort
            .filter(|_| name_order_saved)
            .map(|sort| (order_path.as_path(), sort)),
    )
    .context("休眠索引验证失败")?;
    Ok(Some(LoadedHandoff {
        index,
        startup_cursors,
        _guard: guard,
    }))
}

fn load_pinned_index(
    path: &Path,
    guard: &mut File,
    expected: &DatabaseFingerprint,
    prepared_name_bytes: Option<u64>,
    order: Option<(&Path, SortOrder)>,
) -> Result<Index> {
    guard.rewind()?;
    // A Windows guard opened with read sharing blocks writes and replacement.
    // Open a separate cursor only while this guard pins the same file identity.
    let verifier = if cfg!(windows)
        && prepared_name_bytes.is_some()
        && expected.bytes >= 64 * 1024 * 1024
        && let Ok((mut file, second)) = open_snapshot(path)
    {
        ensure!(&second == expected, "快照的第二个读取句柄身份不符");
        file.rewind()?;
        Some(file)
    } else {
        None
    };
    Index::load_hibernation(guard, prepared_name_bytes, verifier, order)
}

fn read_startup_receipt(data_dir: &Path, options: &ScanOptions) -> Result<Option<StartupReceipt>> {
    let receipt: StartupReceipt = match read_json(&data_dir.join(STARTUP_RECEIPT)) {
        Ok(receipt) => receipt,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    ensure!(
        receipt.schema == "quicksearch.startup-snapshot.v1"
            && receipt.scope_key == scope_key(options)?
            && !receipt.cursors.is_empty()
            && receipt.cursors.len() <= 26,
        "启动快照收据或索引范围无效"
    );
    Ok(Some(receipt))
}

/// Persist a lower bound from the last proven index build/replay. A cursor
/// sampled while saving or exiting cannot prove the index saw those changes.
pub fn save_startup_receipt(
    data_dir: &Path,
    options: &ScanOptions,
    cursors: &[JournalCursor],
    prepared_name_bytes: Option<u64>,
) -> Result<()> {
    if cursors.is_empty() {
        return Ok(());
    }
    let (_guard, database) = open_snapshot(&data_dir.join("index.db"))?;
    write_json(
        &data_dir.join(STARTUP_RECEIPT),
        &StartupReceipt {
            schema: "quicksearch.startup-snapshot.v1".into(),
            scope_key: scope_key(options)?,
            database,
            cursors: cursors.to_vec(),
            prepared_name_bytes,
        },
    )
}

/// Validate the persisted payload. A new host must also replay every saved
/// volume from its lower bound before publishing this Index to users.
pub fn load_startup_snapshot(
    data_dir: &Path,
    options: &ScanOptions,
) -> Result<Option<DurableSnapshot>> {
    let Some(receipt) = read_startup_receipt(data_dir, options)? else {
        return Ok(None);
    };
    let path = data_dir.join("index.db");
    let (mut guard, actual) = open_snapshot(&path)?;
    ensure!(actual == receipt.database, "启动快照文件与收据不符");
    let index = load_pinned_index(
        &path,
        &mut guard,
        &actual,
        receipt.prepared_name_bytes,
        None,
    )
    .context("启动快照验证失败")?;
    ensure!(index.stats.errors == 0, "启动快照含索引诊断错误");
    Ok(Some(DurableSnapshot {
        index,
        cursors: receipt.cursors,
    }))
}
pub struct RemoteWatcher {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    acked: Arc<AtomicU64>,
}
fn deliver_batch(
    wire: WireBatch,
    callback: &impl Fn(ChangeBatch) -> Result<()>,
    acknowledge: impl FnOnce(u64) -> Result<()>,
) -> Result<u64> {
    let seq = wire.through;
    let batch = wire.decode()?;
    if !batch.changes.is_empty() || !batch.errors.is_empty() {
        callback(batch)?;
    }
    acknowledge(seq)?;
    Ok(seq)
}
impl RemoteWatcher {
    pub fn start(
        client: ResumeClient,
        callback: impl Fn(ChangeBatch) -> Result<()> + Send + Sync + 'static,
        on_failure: impl Fn(String) + Send + 'static,
    ) -> Result<Self> {
        let endpoint = client
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("恢复客户端锁不可用"))?
            .endpoint
            .clone();
        let signal = WakeEvent::open(&endpoint.event_name)?;
        let owner = OwnerProcess::open(endpoint.host_pid, endpoint.host_created)?;
        let callback = Arc::new(callback);
        let acked = Arc::new(AtomicU64::new(0));
        let deliver = |client: &ResumeClient| -> Result<u64> {
            deliver_batch(client.poll()?, callback.as_ref(), |seq| client.ack(seq))
        };
        acked.store(deliver(&client)?, Ordering::Release);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let sequence = acked.clone();
        let worker = thread::Builder::new()
            .name("后台通知接收".into())
            .spawn(move || {
                while !stopped.load(Ordering::Acquire) {
                    let notified = signal.wait(250);
                    if stopped.load(Ordering::Acquire) {
                        return;
                    }
                    let result = (|| -> Result<Option<u64>> {
                        ensure!(owner.alive()?, "后台宿主已退出");
                        if !notified? {
                            return Ok(None);
                        }
                        let seq = deliver_batch(client.poll()?, callback.as_ref(), |seq| {
                            if seq > sequence.load(Ordering::Acquire) {
                                client.ack(seq)?;
                            }
                            Ok(())
                        })?;
                        Ok(Some(seq))
                    })();
                    match result {
                        Ok(Some(seq)) => sequence.store(seq, Ordering::Release),
                        Ok(None) => {}
                        Err(error) => {
                            // A failed mutation/RPC must not consume the
                            // host's queue. Keep the original diagnostic for
                            // the UI instead of inventing a native pipe error.
                            on_failure(format!(
                                "后台文件变化接收已停止：{error:#}。未确认的变化仍保留，请重新建立索引。"
                            ));
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
            acked,
        })
    }
    pub fn last_acked_seq(&self) -> u64 {
        self.acked.load(Ordering::Acquire)
    }
    pub fn stop(mut self) -> Result<u64> {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("后台通知接收线程异常退出"))?;
        }
        Ok(self.last_acked_seq())
    }
}
impl Drop for RemoteWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn request_path(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("preview-resume-request-{pid}.json"))
}
fn response_path(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("preview-resume-response-{pid}.json"))
}
fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(7).custom_flags(0x0020_0000);
    }
    let file = options.open(path)?;
    ensure!(
        !file.metadata()?.file_type().is_symlink(),
        "恢复文件不能为符号链接"
    );
    let mut bytes = Vec::new();
    file.take(MAX_RPC_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_RPC_BYTES, "恢复文件超过大小上限");
    serde_json::from_slice(&bytes).context("恢复文件内容无效")
}
fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= MAX_RPC_BYTES, "恢复文件超过大小上限");
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    {
        let mut file = File::create(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    atomic_replace(&temporary, path)
}
#[cfg(windows)]
fn atomic_replace(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::*;
    let a: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let b: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    for attempt in 0..4 {
        if unsafe {
            MoveFileExW(
                a.as_ptr(),
                b.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } != 0
        {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(5 | 32 | 33)) || attempt == 3 {
            return Err(error.into());
        }
        thread::sleep(Duration::from_millis([10, 25, 50][attempt]));
    }
    unreachable!()
}
#[cfg(not(windows))]
fn atomic_replace(from: &Path, to: &Path) -> Result<()> {
    std::fs::rename(from, to)?;
    Ok(())
}
fn open_snapshot(path: &Path) -> Result<(File, DatabaseFingerprint)> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1).custom_flags(0x0020_0000);
    }
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink() && metadata.len() >= 72,
        "恢复索引文件无效"
    );
    let mut magic = [0; 8];
    file.read_exact(&mut magic)?;
    ensure!(
        &magic == b"WWSSIDX1" || &magic == b"WWSSIDX2",
        "恢复索引格式无效"
    );
    file.seek(SeekFrom::End(-8))?;
    let mut tail = [0; 8];
    file.read_exact(&mut tail)?;
    let (volume_serial32, file_index, created, modified) = file_identity(&file)?;
    Ok((
        file,
        DatabaseFingerprint {
            bytes: metadata.len(),
            volume_serial32,
            file_index,
            created,
            modified,
            wire_checksum: u64::from_le_bytes(tail),
        },
    ))
}
#[cfg(windows)]
fn file_identity(file: &File) -> Result<(u32, u64, u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::*;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    ensure!(
        unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0,
        "无法取得恢复索引身份：{}",
        std::io::Error::last_os_error()
    );
    Ok((
        info.dwVolumeSerialNumber,
        ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
        ((info.ftCreationTime.dwHighDateTime as u64) << 32)
            | info.ftCreationTime.dwLowDateTime as u64,
        ((info.ftLastWriteTime.dwHighDateTime as u64) << 32)
            | info.ftLastWriteTime.dwLowDateTime as u64,
    ))
}
#[cfg(not(windows))]
fn file_identity(file: &File) -> Result<(u32, u64, u64, u64)> {
    let m = file.metadata()?;
    Ok((
        0,
        0,
        0,
        m.modified()?
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos() as u64,
    ))
}
#[cfg(windows)]
fn process_identity(pid: u32) -> Result<ProcessIdentity> {
    use windows_sys::Win32::{Foundation::*, System::Threading::*};
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    ensure!(!handle.is_null(), "恢复所属进程不存在");
    let mut created = unsafe { std::mem::zeroed() };
    let mut exit = created;
    let mut kernel = created;
    let mut user = created;
    let ok = unsafe { GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) };
    let alive = unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
    unsafe { CloseHandle(handle) };
    ensure!(ok != 0 && alive, "恢复所属进程已退出或时间不可读");
    Ok(ProcessIdentity {
        pid,
        created: ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64,
    })
}
#[cfg(not(windows))]
fn process_identity(_: u32) -> Result<ProcessIdentity> {
    bail!("当前系统不支持后台恢复")
}
fn current_identity() -> Result<ProcessIdentity> {
    process_identity(std::process::id())
}
#[cfg(windows)]
fn ensure_same_image(pid: u32) -> Result<()> {
    use windows_sys::Win32::{Foundation::*, System::Threading::*};
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    ensure!(!handle.is_null(), "恢复所属进程不可读");
    let mut buf = vec![0u16; 32768];
    let mut count = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut count) };
    unsafe { CloseHandle(handle) };
    ensure!(ok != 0, "无法验证恢复进程程序路径");
    let image = String::from_utf16(&buf[..count as usize])?;
    ensure!(
        crate::engine::path_key(&image)
            == crate::engine::path_key(&std::env::current_exe()?.to_string_lossy()),
        "恢复进程程序路径不符"
    );
    Ok(())
}
#[cfg(not(windows))]
fn ensure_same_image(_: u32) -> Result<()> {
    bail!("当前系统不支持后台恢复")
}
#[cfg(windows)]
fn new_nonce() -> Result<String> {
    Ok(format!("{:?}", unsafe {
        windows::Win32::System::Com::CoCreateGuid()
    }?))
}
#[cfg(not(windows))]
fn new_nonce() -> Result<String> {
    bail!("当前系统不支持后台恢复")
}
fn validate_endpoint(endpoint: &Endpoint) -> Result<()> {
    ensure!(
        endpoint.event_name == event_name(endpoint.host_pid, &endpoint.nonce),
        "后台通知事件身份不符"
    );
    ensure!(
        endpoint.hwnd != 0 && !endpoint.nonce.is_empty() && endpoint.nonce.len() <= 128,
        "后台恢复端点无效"
    );
    ensure!(
        process_identity(endpoint.host_pid)?
            == ProcessIdentity {
                pid: endpoint.host_pid,
                created: endpoint.host_created
            },
        "后台宿主身份已变化"
    );
    ensure_same_image(endpoint.host_pid)?;
    #[cfg(windows)]
    {
        let mut pid = 0;
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
                endpoint.hwnd as _,
                &mut pid,
            )
        };
        ensure!(pid == endpoint.host_pid, "后台恢复窗口所属进程不符");
    }
    Ok(())
}
#[cfg(windows)]
fn signal(endpoint: &Endpoint) -> Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    let mut answer = 0usize;
    ensure!(
        unsafe {
            SendMessageTimeoutW(
                endpoint.hwnd as _,
                RPC_MESSAGE,
                0,
                0,
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                RPC_TIMEOUT_MS,
                &mut answer,
            )
        } != 0
            && answer == 1,
        "后台恢复请求超时或被拒绝"
    );
    Ok(())
}
#[cfg(not(windows))]
fn signal(_: &Endpoint) -> Result<()> {
    bail!("当前系统不支持后台恢复")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn change(path: &str, kind: ChangeKind) -> ChangeBatch {
        ChangeBatch {
            changes: vec![Change {
                path: path.into(),
                kind,
            }],
            errors: Vec::new(),
        }
    }
    #[test]
    fn late_same_path_after_delivery_survives_ack_and_severity_is_not_lost() {
        let mut state = State::new(vec!["C:\\".into()], true);
        state.add(change("C:\\a", ChangeKind::Namespace));
        let first = state.poll().unwrap();
        state.add(change("C:\\a", ChangeKind::Modified));
        state.ack(first.through).unwrap();
        let next = state.poll().unwrap();
        assert_eq!(next.changes.len(), 1);
        assert_eq!(next.changes[0].kind, 1);
        assert!(next.through > first.through);
        state.ack(next.through).unwrap();
        assert!(state.poll().unwrap().changes.is_empty());
        assert!(state.ack(u64::MAX).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn manual_reset_event_preserves_late_notifications_across_poll_and_ack() {
        let name = event_name(std::process::id(), &new_nonce().unwrap());
        let signal = WakeEvent::create(&name).unwrap();
        let remote = WakeEvent::open(&name).unwrap();
        let mut state = State::new(vec!["C:\\".into()], true);
        state.signal = Some(signal.clone());
        assert!(!remote.wait(0).unwrap());
        state.add(change("C:\\before", ChangeKind::Modified));
        assert!(remote.wait(0).unwrap());
        let first = state.poll().unwrap();
        assert!(!remote.wait(0).unwrap());
        // This models a native callback that acquires the same state mutex
        // immediately after Poll released it, but before the worker ACK.
        state.add(change("C:\\after", ChangeKind::Namespace));
        state.ack(first.through).unwrap();
        assert!(remote.wait(0).unwrap(), "ACK must never clear a later wake");
        let second = state.poll().unwrap();
        assert_eq!(second.changes.len(), 1);
        assert!(second.through > first.through);
        assert!(!remote.wait(1).unwrap());
    }

    #[test]
    fn terminal_watch_failure_is_retained_and_reissued_once_for_each_worker() {
        let mut state = State::new(vec!["C:\\".into(), "D:\\".into()], true);
        state.eligible = true;
        state.watched.insert("C:\\".into(), true);
        state.watched.insert("D:\\".into(), true);
        state.add(ChangeBatch {
            changes: Vec::new(),
            errors: vec![WatchError {
                root: "D:\\".into(),
                os_error: 5,
            }],
        });
        let first = state.poll().unwrap();
        assert!(!first.fast_valid);
        assert_eq!(first.errors.len(), 1);
        state.ack(first.through).unwrap();
        assert!(state.poll().unwrap().errors.is_empty());
        assert!(!state.healthy);
        assert!(!state.eligible);
        let coverage = state.status().monitor_coverage;
        assert!(coverage[0].watched);
        assert!(!coverage[1].watched);
        assert_eq!(coverage[1].os_error, Some(5));

        // register_worker invokes this once for each new worker generation.
        // ACK only clears its delivery, never the native terminal failure.
        state.reissue_terminal_errors();
        let second = state.poll().unwrap();
        assert!(second.through > first.through);
        assert_eq!(second.errors[0].os_error, 5);
        assert_eq!(
            second.errors[0].root.decode().unwrap(),
            PathBuf::from("D:\\")
        );
        state.ack(second.through).unwrap();
        assert!(state.poll().unwrap().errors.is_empty());
        state.reissue_terminal_errors();
        assert_eq!(state.poll().unwrap().errors.len(), 1);
        assert!(!state.healthy);
        assert!(!state.eligible);
    }

    #[cfg(windows)]
    #[test]
    fn host_retains_settings_and_monitors_good_roots_when_another_root_cannot_start() {
        let temp = tempfile::tempdir().unwrap();
        let watched = temp.path().join("watched");
        let missing = temp.path().join("missing");
        let profile = temp.path().join("profile");
        std::fs::create_dir(&watched).unwrap();
        std::fs::create_dir(&profile).unwrap();
        let options = ScanOptions {
            roots: vec![watched.clone(), missing.clone()],
            excluded: vec![profile.clone()],
            ..Default::default()
        };
        let host = HostFeed::start(&options, true, &profile).unwrap();
        assert_eq!(host._watchers.len(), 1);
        let status = host.status();
        assert!(!status.watcher_healthy);
        assert!(!status.fast_eligible);
        assert_eq!(status.monitor_coverage.len(), 2);
        assert!(status.monitor_coverage[0].watched);
        assert!(!status.monitor_coverage[1].watched);
        assert_eq!(
            status.monitor_coverage[1].os_error,
            Some(
                std::fs::canonicalize(&missing)
                    .unwrap_err()
                    .raw_os_error()
                    .unwrap() as u32
            )
        );
        assert!(status.monitor_coverage[1].message.is_some());
        let batch = host.state.lock().unwrap().poll().unwrap();
        assert_eq!(batch.errors.len(), 1);
        assert_eq!(batch.errors[0].root.decode().unwrap(), missing);
        assert!(!batch.fast_valid);
        drop(host);
    }

    #[test]
    fn issued_fast_hint_is_downgraded_when_feed_overflows_before_resume() {
        let mut state = State::new(vec!["C:\\".into()], true);
        state.eligible = true;
        assert!(state.poll().unwrap().fast_valid);
        for id in 0..MAX_PATHS + 1 {
            state.add(change(&format!("C:\\late-{id}"), ChangeKind::Modified));
        }
        let batch = state.poll().unwrap();
        assert!(!batch.fast_valid);
        assert!(batch.reason.is_some());
        state.ack(batch.through).unwrap();
        assert!(
            !state.eligible,
            "draining an overflow cannot certify freshness"
        );
    }
    #[test]
    fn background_overflow_is_bounded_and_invalidates_fast_resume() {
        let mut state = State::new(vec!["C:\\".into(), "D:\\".into()], true);
        state.eligible = true;
        for id in 0..MAX_PATHS + 1 {
            state.add(change(&format!("C:\\file-{id}"), ChangeKind::Modified));
        }
        assert!(!state.eligible);
        assert!(state.overflows > 0);
        assert!(state.pending.len() <= MAX_PATHS);
        assert!(state.pending_bytes <= MAX_PENDING_BYTES);
        assert!(state.poll().unwrap().changes.iter().any(|c| c.kind == 2));
        state.add(ChangeBatch {
            changes: Vec::new(),
            errors: vec![WatchError {
                root: "C:\\".into(),
                os_error: 5,
            }],
        });
        assert!(!state.healthy);
        assert!(!state.eligible);
    }
    #[test]
    fn sleeping_overflow_retains_one_rescan_until_delivery() {
        let mut state = State::new(vec!["C:\\".into(), "D:\\".into()], true);
        state.eligible = true;
        for id in 0..MAX_PATHS * 4 {
            state.add(change(&format!("C:\\file-{id}"), ChangeKind::Modified));
        }
        assert_eq!(state.overflows, 1);
        assert_eq!(state.pending.len(), 2);
        assert!(!state.eligible);
        let before_scan = state.poll().unwrap();
        assert_eq!(before_scan.changes.len(), 2);
        assert!(before_scan.changes.iter().all(|change| change.kind == 2));

        // A change after delivery may happen after the root scanner passed
        // this file. It must survive ACK and be delivered separately.
        state.add(change("C:\\after-delivery", ChangeKind::Namespace));
        state.ack(before_scan.through).unwrap();
        let after_scan = state.poll().unwrap();
        assert_eq!(after_scan.changes.len(), 1);
        assert_eq!(
            after_scan.changes[0].path.decode().unwrap(),
            PathBuf::from("C:\\after-delivery")
        );
        assert_eq!(after_scan.changes[0].kind, 1);
    }
    #[test]
    fn historical_overflow_allows_proven_replay_but_not_fast_handoff() {
        let mut state = State::new(vec!["C:\\".into()], true);
        state.watched.insert("C:\\".into(), true);
        state.eligible = true;
        for id in 0..MAX_PATHS + 1 {
            state.add(change(&format!("C:\\file-{id}"), ChangeKind::Modified));
        }
        assert!(state.overflows > 0);
        assert!(
            state.monitor_ready(),
            "native watch coverage is still intact"
        );
        assert!(
            !state.poll().unwrap().fast_valid,
            "overflow still needs proof"
        );

        state.add(ChangeBatch {
            changes: Vec::new(),
            errors: vec![WatchError {
                root: "C:\\".into(),
                os_error: 5,
            }],
        });
        assert!(
            !state.monitor_ready(),
            "a stopped native watch remains a failure"
        );
    }
    #[test]
    fn undelivered_subtree_rescan_does_not_swallow_other_root_or_sibling() {
        let mut state = State::new(vec!["C:\\".into(), "D:\\".into()], true);
        state.add(change("C:\\watched", ChangeKind::Rescan));
        state.add(change("C:\\watched\\inside", ChangeKind::Namespace));
        state.add(change("C:\\watched-other\\sibling", ChangeKind::Namespace));
        state.add(change("D:\\outside", ChangeKind::Modified));
        let batch = state.poll().unwrap();
        assert_eq!(batch.changes.len(), 3);
        assert!(batch.changes.iter().any(|change| {
            change.path.decode().unwrap() == Path::new("C:\\watched-other\\sibling")
        }));
        assert!(
            batch
                .changes
                .iter()
                .any(|change| { change.path.decode().unwrap() == Path::new("D:\\outside") })
        );
    }
    #[test]
    fn failed_change_application_is_not_acknowledged_and_can_be_retried() {
        let mut state = State::new(vec!["C:\\".into()], true);
        state.add(change("C:\\retained.txt", ChangeKind::Namespace));
        let failed = deliver_batch(
            state.poll().unwrap(),
            &|_| bail!("模拟刷新中断"),
            |seq| state.ack(seq),
        );
        assert!(failed.is_err());
        assert_eq!(state.acknowledged, 0);
        assert_eq!(state.pending.len(), 1);

        let delivered = deliver_batch(
            state.poll().unwrap(),
            &|batch| {
                assert_eq!(batch.changes[0].path, PathBuf::from("C:\\retained.txt"));
                Ok(())
            },
            |seq| state.ack(seq),
        )
        .unwrap();
        assert_eq!(state.acknowledged, delivered);
        assert!(state.pending.is_empty());
    }
    #[test]
    fn wire_roundtrip_preserves_unicode_and_refuses_unknown_kind() {
        let mut state = State::new(vec!["C:\\".into()], true);
        state.add(change("C:\\中文\\陈.txt", ChangeKind::Modified));
        let wire = state.poll().unwrap();
        let bytes = serde_json::to_vec(&wire).unwrap();
        let decoded: WireBatch = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            decoded.decode().unwrap().changes[0].path,
            PathBuf::from("C:\\中文\\陈.txt")
        );
        let mut bad = wire;
        bad.changes[0].kind = 99;
        assert!(bad.decode().is_err());
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let p = PathBuf::from(std::ffi::OsString::from_wide(&[67, 58, 92, 0xd800, 97]));
            assert_eq!(WirePath::encode(&p).decode().unwrap(), p);
        }
    }
    #[test]
    fn older_handoff_messages_do_not_opt_in_to_name_order() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.db");
        Index::empty().save(&path).unwrap();
        let (_guard, database) = open_snapshot(&path).unwrap();
        let operation: Operation = serde_json::from_value(serde_json::json!({
            "op":"Commit", "seq":0, "database":&database,
            "ui_state":null, "full_rebuild":false, "prepared_name_bytes":0,
        }))
        .unwrap();
        assert!(matches!(
            operation,
            Operation::Commit {
                name_order_saved: false,
                ..
            }
        ));
        let receipt: SnapshotReceipt = serde_json::from_value(serde_json::json!({
            "schema":"quicksearch.preview-resume.v1", "host":{"pid":1,"created":2},
            "nonce":"test", "scope_key":"scope", "database":database, "applied_seq":0,
            "prepared_name_bytes":0, "ui_state":null, "fast_resume":true, "reason":null,
        }))
        .unwrap();
        assert!(receipt.fast_resume && !receipt.name_order_saved);
    }

    #[test]
    fn snapshot_fingerprint_detects_replacement_trailer_and_length_changes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.db");
        let mut data = vec![0u8; 72];
        data[..8].copy_from_slice(b"WWSSIDX1");
        std::fs::write(&path, &data).unwrap();
        let (guard, first) = open_snapshot(&path).unwrap();
        drop(guard);
        data[71] = 1;
        std::fs::write(&path, &data).unwrap();
        let (guard, second) = open_snapshot(&path).unwrap();
        drop(guard);
        assert_ne!(first, second);
        data.push(1);
        std::fs::write(&path, &data).unwrap();
        let (_, third) = open_snapshot(&path).unwrap();
        assert_ne!(second, third);
    }

    #[test]
    fn durable_snapshot_requires_matching_scope_and_database() {
        let temp = tempfile::tempdir().unwrap();
        let options = ScanOptions {
            roots: vec!["C:\\".into()],
            excluded: vec![temp.path().to_owned()],
            include_hidden: true,
        };
        let database = temp.path().join("index.db");
        Index::empty().save(&database).unwrap();
        assert!(
            load_startup_snapshot(temp.path(), &options)
                .unwrap()
                .is_none()
        );

        let cursors = [JournalCursor {
            drive: 'C',
            volume_serial: 1,
            journal_id: 2,
            next_usn: 4096,
        }];
        save_startup_receipt(temp.path(), &options, &cursors, None).unwrap();
        let loaded = load_startup_snapshot(temp.path(), &options)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.cursors, cursors);
        assert!(loaded.index.entries().is_empty());

        let changed = ScanOptions {
            include_hidden: false,
            ..options.clone()
        };
        assert!(load_startup_snapshot(temp.path(), &changed).is_err());
        OpenOptions::new()
            .append(true)
            .open(database)
            .unwrap()
            .write_all(b"changed")
            .unwrap();
        assert!(load_startup_snapshot(temp.path(), &options).is_err());
    }
}

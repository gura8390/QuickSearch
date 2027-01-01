//! Preview-only wake host. No Index, query pool, or elevated broker lives here.
//! The search UI is a child process whose complete heap is reclaimed on sleep.
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    hash::{Hash, Hasher},
    mem::{size_of, zeroed},
    path::{Path, PathBuf},
    process::{Child, Command},
    ptr::{null, null_mut},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use quick_search::{
    config::AppConfig,
    engine::ScanOptions,
    resume::{Endpoint, HostFeed},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{JobObjects::*, LibraryLoader::GetModuleHandleW, Threading::*},
    UI::{HiDpi::*, Shell::*, WindowsAndMessaging::*},
};

pub use quick_search::config::PRODUCT_NAME as PRODUCT;
pub const WORKER_CONTROL: u32 = WM_APP + 21;
pub const REGISTER: u32 = WM_APP + 63;
pub const WORKER_STATE: u32 = WM_APP + 64;
pub const CONFIG_CHANGED: u32 = WM_APP + 65;
pub const WORKER_ASLEEP: u32 = WM_APP + 66;
const HOST_CONTROL: u32 = WM_APP + 67;
const TRAY: u32 = WM_APP + 68;
const HOST_DESTROY: u32 = WM_APP + 69;
const WORKER_OPERATION: u32 = WM_APP + 70;
const RECOVERY_NOTICE: u32 = WM_APP + 71;
const ACTIVATION_RETRY: u32 = WM_APP + 72;
const TICK: usize = 31;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const WAKE: usize = 3002;
const SETTINGS: usize = 3003;
const EXIT: usize = 3004;
const RECOVER: usize = 3005;

#[derive(Clone, Copy)]
#[repr(isize)]
pub enum WorkerOperation {
    WindowMessages,
    ApplyResults,
    RestoreSelection,
    GridGetItem,
    GridCellRead,
    DrawResult,
}
impl WorkerOperation {
    fn description(code: isize) -> &'static str {
        match code {
            x if x == Self::ApplyResults as isize => "应用搜索结果",
            x if x == Self::RestoreSelection as isize => "恢复结果选择",
            x if x == Self::GridGetItem as isize => "无障碍表格 Grid.GetItem",
            x if x == Self::GridCellRead as isize => "无障碍单元格读取",
            x if x == Self::DrawResult as isize => "绘制搜索结果",
            _ => "窗口消息处理，未处于已标记的操作",
        }
    }
}

thread_local! {
    static OPERATION: Cell<WorkerOperation> = const { Cell::new(WorkerOperation::WindowMessages) };
    static ACTIVATION_PENDING: Cell<bool> = const { Cell::new(false) };
}

unsafe fn defer_activation(hwnd: HWND) {
    ACTIVATION_PENDING.with(|pending| {
        if !pending.replace(true) && unsafe { PostMessageW(hwnd, ACTIVATION_RETRY, 0, 0) } == 0 {
            pending.set(false);
        }
    });
}

fn activation_can_wake(phase: &str, has_worker: bool, hibernating: bool) -> bool {
    (phase == "asleep-visible" && !has_worker) || hibernating
}

pub struct OperationGuard(WorkerOperation);
pub fn track_operation(operation: WorkerOperation) -> OperationGuard {
    let previous = OPERATION.with(|current| current.replace(operation));
    notify_host(WORKER_OPERATION, operation as isize);
    OperationGuard(previous)
}
impl Drop for OperationGuard {
    fn drop(&mut self) {
        OPERATION.with(|current| current.set(self.0));
        notify_host(WORKER_OPERATION, self.0 as isize);
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
pub(crate) fn exit_trace(dir: &Path, phase: &str) {
    if !std::env::args().any(|arg| arg == "--verify-presentation") {
        return;
    }
    use std::io::Write;
    if let Ok(mut log) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("exit-trace.jsonl"))
    {
        let _ = writeln!(
            log,
            "{}",
            serde_json::json!({"schema":"quicksearch.exit-trace.v1","pid":std::process::id(),"phase":phase,"unix_ms":now_ms()})
        );
    }
}
pub fn created_filetime(handle: HANDLE) -> Result<u64> {
    unsafe {
        let (mut c, mut e, mut k, mut u) = (zeroed(), zeroed(), zeroed(), zeroed());
        if GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u) == 0 {
            return Err(std::io::Error::last_os_error()).context("无法核对进程创建时间");
        }
        Ok(((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64)
    }
}
pub fn worker_endpoint() -> Option<&'static Endpoint> {
    static ENDPOINT: OnceLock<Option<Endpoint>> = OnceLock::new();
    ENDPOINT
        .get_or_init(|| {
            let args: Vec<_> = std::env::args().collect();
            args.windows(2)
                .find(|p| p[0] == "--preview-endpoint-json")
                .and_then(|p| serde_json::from_str(&p[1]).ok())
        })
        .as_ref()
}

fn exit_event_name(endpoint: &Endpoint) -> String {
    let token: String = endpoint
        .nonce
        .chars()
        .filter(char::is_ascii_hexdigit)
        .collect();
    format!("Local\\QuickSearchPreviewExit-{}-{token}", endpoint.host_pid)
}

/// A worker can already have destroyed its GUI while draining a change batch.
/// Keep the host's Exit request reachable until that cleanup has finished.
pub struct WorkerExitSignal {
    requested: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    _event: Handle,
}
impl WorkerExitSignal {
    pub fn start(endpoint: &Endpoint) -> Result<Self> {
        let name = wide(&exit_event_name(endpoint));
        let event = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
        if event.is_null() {
            return Err(std::io::Error::last_os_error()).context("无法连接极搜退出通知");
        }
        let event = Handle(event);
        let requested = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requested = requested.clone();
        let thread_stop = stop.clone();
        let raw = event.0 as isize;
        let worker = thread::Builder::new()
            .name("退出通知".into())
            .spawn(move || {
                while !thread_stop.load(Ordering::Acquire) {
                    match unsafe { WaitForSingleObject(raw as HANDLE, 100) } {
                        WAIT_TIMEOUT => {}
                        _ => {
                            thread_requested.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
            })?;
        // The waiting thread only borrows this handle. Keep it owned by the
        // monitor until Drop has joined the thread.
        Ok(Self {
            requested,
            stop,
            worker: Some(worker),
            _event: event,
        })
    }
    pub fn flag(&self) -> Arc<AtomicBool> {
        self.requested.clone()
    }
}
impl Drop for WorkerExitSignal {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
pub fn validate_worker_owner(_dir: &Path) -> Result<()> {
    let ep = worker_endpoint().context("极搜搜索进程缺少唤醒进程身份，不能独立启动内部入口")?;
    unsafe {
        let mut pid = 0;
        if GetWindowThreadProcessId(ep.hwnd as HWND, &mut pid) == 0 || pid != ep.host_pid {
            bail!("极搜唤醒窗口身份已失效");
        }
        let h = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            ep.host_pid,
        );
        if h.is_null() {
            bail!("无法连接极搜唤醒进程");
        }
        let matches = created_filetime(h).is_ok_and(|t| t == ep.host_created)
            && WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
        CloseHandle(h);
        if !matches {
            bail!("极搜唤醒进程已退出或身份发生变化");
        }
    }
    Ok(())
}
pub fn notify_host(message: u32, value: isize) {
    if let Some(ep) = worker_endpoint() {
        unsafe {
            PostMessageW(ep.hwnd as HWND, message, std::process::id() as usize, value);
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSession {
    pub query: String,
    pub filter: usize,
    pub category: Option<crate::search_category::SearchCategory>,
    pub sort: usize,
    pub selected_path_utf16: Option<Vec<u16>>,
    pub top_row: usize,
    pub rect: [i32; 4],
    pub maximized: bool,
    pub minimized: bool,
    pub visible: bool,
}
pub fn read_session(dir: &Path) -> Option<UiSession> {
    let path = dir.join("preview-ui-session.json");
    if std::fs::metadata(&path).ok()?.len() > 128 * 1024 {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}
pub fn write_session(dir: &Path, session: &UiSession) -> Result<()> {
    atomic_json(&dir.join("preview-ui-session.json"), session)
}
fn atomic_json(path: &Path, value: &impl Serialize) -> Result<()> {
    use std::io::Write;
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut f = std::fs::File::create(&temporary)?;
    f.write_all(&serde_json::to_vec_pretty(value)?)?;
    f.sync_all()?;
    drop(f);
    unsafe {
        use windows_sys::Win32::Storage::FileSystem::*;
        let source = wide(&temporary.to_string_lossy());
        let target = wide(&path.to_string_lossy());
        for attempt in 0..8 {
            if MoveFileExW(
                source.as_ptr(),
                target.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            ) != 0
            {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if attempt == 7 || !matches!(error.raw_os_error(), Some(5 | 32)) {
                return Err(error).context("无法保存极搜运行状态");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}
fn scan_options(cfg: &AppConfig, dir: &Path) -> ScanOptions {
    let mut excluded = cfg.excluded.clone();
    excluded.push(dir.to_owned());
    ScanOptions {
        roots: quick_search::engine::present_roots(&cfg.roots),
        excluded,
        include_hidden: cfg.include_hidden,
    }
}
struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                CloseHandle(self.0);
            }
        }
    }
}
struct Worker {
    child: Child,
    created: u64,
    hwnd: HWND,
    ready: bool,
    indexing: bool,
    operation: isize,
}
struct RecoveryCheck {
    started: Instant,
    phase: String,
    pid: u32,
    hwnd: HWND,
    first_timeout: Option<Instant>,
    probe: Option<mpsc::Receiver<ProbeResult>>,
}
struct ProbeResult {
    responded: bool,
    timed_out: bool,
    error: u32,
}
fn probe_response(hwnd: usize) -> ProbeResult {
    let started = Instant::now();
    let (responded, error) = unsafe {
        SetLastError(ERROR_SUCCESS);
        let responded = SendMessageTimeoutW(
            hwnd as HWND,
            WM_NULL,
            0,
            0,
            SMTO_BLOCK | SMTO_ERRORONEXIT,
            250,
            null_mut(),
        ) != 0;
        (responded, GetLastError())
    };
    ProbeResult {
        responded,
        timed_out: !responded
            && (error == ERROR_TIMEOUT
                || (error == ERROR_SUCCESS && started.elapsed() >= Duration::from_millis(250))),
        error,
    }
}
struct Host {
    hwnd: HWND,
    tray_menu_hwnd: HWND,
    dir: PathBuf,
    config: AppConfig,
    feed: HostFeed,
    exit_event: Handle,
    worker: Option<Worker>,
    job: Handle,
    tray: NOTIFYICONDATAW,
    tray_ok: bool,
    tray_v4: bool,
    taskbar_created: u32,
    brush: HBRUSH,
    font: HFONT,
    icon: HICON,
    phase: String,
    generation: u64,
    background_since: Option<Instant>,
    hibernating: bool,
    sleep_was_hidden: bool,
    sleep_was_minimized: bool,
    exiting: bool,
    restarting: bool,
    pending_show: bool,
    pending_settings: bool,
    last_error: Option<String>,
    last_runtime: String,
    reason: String,
    suppress_activation_wake: bool,
    menu_active: bool,
    exit_requested: Option<Instant>,
    recovery_check: Option<RecoveryCheck>,
    recovery_notice: Option<String>,
}
impl Host {
    unsafe fn add_tray(&mut self) {
        unsafe {
            self.tray = zeroed();
            self.tray.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            self.tray.hWnd = self.hwnd;
            self.tray.uID = 1;
            self.tray.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
            self.tray.uCallbackMessage = TRAY;
            self.tray.hIcon = self.icon;
            for (out, c) in self.tray.szTip.iter_mut().zip(wide(PRODUCT)) {
                *out = c;
            }
            self.tray_ok = Shell_NotifyIconW(NIM_ADD, &self.tray) != 0
                || Shell_NotifyIconW(NIM_MODIFY, &self.tray) != 0;
            self.tray_v4 = false;
            if self.tray_ok {
                let mut version: NOTIFYICONDATAW = zeroed();
                version.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
                version.hWnd = self.hwnd;
                version.uID = 1;
                version.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                self.tray_v4 = Shell_NotifyIconW(NIM_SETVERSION, &version) != 0;
            }
        }
    }
    fn set_phase(&mut self, phase: &str, reason: &str) {
        self.phase = phase.to_owned();
        self.reason = reason.to_owned();
        self.write_runtime();
    }
    fn write_runtime(&mut self) {
        let ep = self.feed.endpoint(self.hwnd as isize);
        let asleep = self.worker.is_none()
            && matches!(self.phase.as_str(), "asleep-visible" | "asleep-tray");
        let value = serde_json::json!({"schema":"quicksearch.preview-runtime.v1","host":{"pid":std::process::id(),"created_filetime":ep.host_created,"hwnd":self.hwnd as usize},"worker":self.worker.as_ref().map(|w|serde_json::json!({"pid":w.child.id(),"created_filetime":w.created,"hwnd":w.hwnd as usize,"ready":w.ready,"indexing":w.indexing})),"phase":self.phase,"generation":self.generation,"nonce":ep.nonce,"background_release_seconds":self.config.background_release_seconds,"tray_release_seconds":self.config.tray_release_seconds,"sleep_ready":asleep,"last_error":self.last_error,"reason":self.reason,"feed":self.feed.status()});
        // Normal file traffic must not turn the sleeping wake process into a
        // 4-Hz synchronous disk writer. Queue counters are diagnostic samples
        // attached to lifecycle/health transitions, not a live disk dashboard.
        let mut stable = value.clone();
        let feed = &value["feed"];
        stable["feed"] = serde_json::json!({
            "enabled": feed["enabled"], "watcher_healthy": feed["watcher_healthy"],
            "fast_eligible": feed["fast_eligible"], "overflows": feed["overflows"],
            "reason": feed["reason"], "monitor_coverage": feed["monitor_coverage"]
        });
        let comparable = stable.to_string();
        if comparable == self.last_runtime {
            return;
        }
        let mut stamped = value;
        stamped["updated_unix_ms"] = now_ms().into();
        if let Err(e) = atomic_json(&self.dir.join("preview-runtime.json"), &stamped) {
            self.last_error = Some(format!("无法保存休眠状态：{e:#}"));
            return;
        }
        self.last_runtime = comparable;
        // Event-driven receipt, never a growing timer log while idle.
        if let Ok(mut log) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("preview-lifecycle.jsonl"))
        {
            use std::io::Write;
            let _ = writeln!(log, "{}", stamped);
        }
    }
    unsafe fn status(&mut self, text: &str) {
        unsafe {
            SetWindowTextW(GetDlgItem(self.hwnd, 3001), wide(text).as_ptr());
        }
    }
    unsafe fn launch(&mut self, settings: bool) -> Result<()> {
        self.pending_show = true;
        self.pending_settings |= settings;
        self.background_since = None;
        if let Some(w) = &self.worker {
            if self.hibernating {
                return Ok(());
            }
            if !w.hwnd.is_null() {
                unsafe {
                    AllowSetForegroundWindow(w.child.id());
                    ShowWindow(self.hwnd, SW_HIDE);
                    if PostMessageW(w.hwnd, WORKER_CONTROL, if settings { 2 } else { 1 }, 0) == 0 {
                        return Err(std::io::Error::last_os_error())
                            .context("无法将显示请求发送到极搜搜索窗口");
                    }
                }
                self.pending_show = false;
                self.pending_settings = false;
            }
            return Ok(());
        }
        self.generation += 1;
        self.last_error = None;
        self.hibernating = false;
        let ep = self.feed.endpoint(self.hwnd as isize);
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg("--data-dir")
            .arg(&self.dir)
            .arg("--preview-worker")
            .arg("--preview-endpoint-json")
            .arg(serde_json::to_string(&ep)?)
            .arg("--show");
        for flag in ["--directory-index-mode", "--verify-presentation"] {
            if std::env::args().any(|a| a == flag) {
                cmd.arg(flag);
            }
        }
        cmd.arg("--error-file")
            .arg(self.dir.join("preview-worker-error.txt"));
        // Retire the sleep window before the child can show its search window.
        // wake() restores this window if launching fails.
        unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        let mut child = cmd.spawn().context("无法启动极搜搜索进程")?;
        let h = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION
                    | PROCESS_SET_QUOTA
                    | PROCESS_TERMINATE
                    | PROCESS_SYNCHRONIZE,
                0,
                child.id(),
            )
        };
        if h.is_null() {
            let _ = child.kill();
            let _ = child.wait();
            bail!("无法绑定极搜搜索进程身份");
        }
        let ch = Handle(h);
        let created = match created_filetime(ch.0) {
            Ok(created) => created,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        if unsafe { AssignProcessToJobObject(self.job.0, ch.0) } == 0 {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::last_os_error()).context("无法建立极搜进程清理边界");
        }
        if let Err(e) = self.feed.register_worker(child.id()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e).context("无法登记搜索进程");
        }
        unsafe {
            AllowSetForegroundWindow(child.id());
        }
        self.worker = Some(Worker {
            child,
            created,
            hwnd: null_mut(),
            ready: false,
            indexing: true,
            operation: WorkerOperation::WindowMessages as isize,
        });
        unsafe {
            self.status("正在唤醒搜索引擎并校验文件变化…");
            ShowWindow(self.hwnd, SW_HIDE);
        }
        self.set_phase("waking", "用户请求搜索或设置");
        Ok(())
    }
    unsafe fn wake(&mut self, settings: bool) {
        if self.exiting {
            return;
        }
        if let Err(e) = unsafe { self.launch(settings) } {
            let message = format!("无法唤醒搜索引擎：{e:#}。可重试，或打开设置检查索引目录。");
            self.last_error = Some(message.clone());
            unsafe {
                self.status(&message);
                ShowWindow(self.hwnd, SW_SHOWNORMAL);
            }
            self.set_phase("error", "搜索进程启动失败");
        }
    }
    unsafe fn request_exit(&mut self) {
        exit_trace(&self.dir, "host_exit_requested");
        self.exiting = true;
        self.recovery_check = None;
        self.exit_requested.get_or_insert_with(Instant::now);
        if let Err(error) = self.feed.begin_exit() {
            self.last_error = Some(format!("无法撤销未完成的休眠恢复凭据：{error:#}"));
        }
        if unsafe { SetEvent(self.exit_event.0) } == 0 {
            self.last_error = Some(format!(
                "无法发送搜索进程退出通知：{}",
                std::io::Error::last_os_error()
            ));
        }
        self.set_phase("exiting", "用户退出应用");
        if let Some(w) = &self.worker {
            if !w.hwnd.is_null() {
                unsafe {
                    PostMessageW(w.hwnd, WORKER_CONTROL, 3, 0);
                }
            }
        } else {
            unsafe {
                PostMessageW(self.hwnd, HOST_DESTROY, 0, 0);
            }
        }
    }
    fn recovery_dialog(&mut self, message: String) {
        self.recovery_notice = Some(message);
        unsafe { PostMessageW(self.hwnd, RECOVERY_NOTICE, 0, 0) };
    }
    fn start_recovery(&mut self) {
        if self.exiting || self.recovery_check.is_some() || self.phase == "recovering" {
            return;
        }
        let Some(worker) = self.worker.as_ref().filter(|w| !w.hwnd.is_null()) else {
            self.recovery_dialog("搜索窗口当前未运行或尚未建立，无法检查窗口是否响应。".into());
            return;
        };
        self.recovery_check = Some(RecoveryCheck {
            started: Instant::now(),
            phase: self.phase.clone(),
            pid: worker.child.id(),
            hwnd: worker.hwnd,
            first_timeout: None,
            probe: None,
        });
        self.check_recovery();
    }
    fn check_recovery(&mut self) {
        let Some(mut check) = self.recovery_check.take() else {
            return;
        };
        if check
            .first_timeout
            .is_some_and(|time| time.elapsed() < Duration::from_millis(600))
        {
            self.recovery_check = Some(check);
            return;
        }
        let Some(worker) = self
            .worker
            .as_mut()
            .filter(|w| w.child.id() == check.pid && w.hwnd == check.hwnd && !w.hwnd.is_null())
        else {
            self.recovery_dialog("诊断期间搜索窗口已关闭或被替换。".into());
            return;
        };
        let worker_created = worker.created;
        let mut owner = 0;
        let gui_thread = unsafe { GetWindowThreadProcessId(check.hwnd, &mut owner) };
        if owner != check.pid || gui_thread == 0 {
            self.recovery_dialog("诊断期间搜索窗口已失效。".into());
            return;
        }
        let Some(probe) = &check.probe else {
            let (send, receive) = mpsc::channel();
            let hwnd = check.hwnd as usize;
            if let Err(error) = std::thread::Builder::new().spawn(move || {
                let _ = send.send(probe_response(hwnd));
            }) {
                self.recovery_dialog(format!("无法启动独立窗口探测：{error}"));
                return;
            }
            check.probe = Some(receive);
            self.recovery_check = Some(check);
            return;
        };
        let result = match probe.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) if check.started.elapsed() < Duration::from_secs(4) => {
                self.recovery_check = Some(check);
                return;
            }
            Err(_) => {
                self.recovery_dialog("独立窗口探测未返回，无法确认搜索窗口无响应。".into());
                return;
            }
        };
        let operation = WorkerOperation::description(worker.operation);
        let timeouts = u8::from(check.first_timeout.is_some()) + u8::from(result.timed_out);
        if timeouts == 1 && result.timed_out {
            check.first_timeout = Some(Instant::now());
            check.probe = None;
            self.recovery_check = Some(check);
            return;
        }
        let (outcome, mut message) = if result.responded {
            (
                "responsive",
                format!("搜索窗口已回应诊断。最近阶段为{operation}。搜索进程继续运行。"),
            )
        } else if timeouts == 2 && matches!(worker.child.try_wait(), Ok(None)) {
            match worker.child.kill() {
                Ok(()) => (
                    "terminated",
                    format!(
                        "搜索窗口连续两次未回应。最近阶段为{operation}。已结束本实例的搜索进程，可按“继续搜索”重新打开。"
                    ),
                ),
                Err(error) => (
                    "termination_failed",
                    format!("搜索窗口未回应，结束搜索进程失败：{error}"),
                ),
            }
        } else {
            (
                "probe_failed",
                format!(
                    "诊断未能确认搜索窗口仍在运行并且无响应。Windows 状态码 {}。",
                    result.error
                ),
            )
        };
        let path = self.dir.join("ui-recovery.json");
        let record = serde_json::json!({
            "schema": "quicksearch.ui-recovery.v1", "timestamp_unix_ms": now_ms(),
            "host_pid": std::process::id(), "worker_pid": check.pid, "worker_created_filetime": worker_created,
            "hwnd": check.hwnd as usize, "gui_thread_id": gui_thread, "phase_before": check.phase,
            "worker_operation": operation, "timeouts": timeouts, "last_win32_error": result.error,
            "elapsed_ms": check.started.elapsed().as_millis(), "outcome": outcome,
        });
        match atomic_json(&path, &record) {
            Ok(()) => message.push_str(&format!("诊断记录：{}。", path.display())),
            Err(error) => message.push_str(&format!("无法写入诊断记录：{error:#}。")),
        }
        if outcome == "terminated" {
            self.feed
                .invalidate_snapshot("搜索窗口未回应，已结束进程，重新打开时需校验索引");
            self.hibernating = false;
            self.restarting = false;
            self.pending_show = false;
            self.pending_settings = false;
            self.last_error = Some(message);
            self.set_phase("recovering", "正在回收未回应的搜索进程");
        } else {
            self.recovery_dialog(message);
        }
    }
    unsafe fn sleep_window(&mut self) {
        unsafe {
            let session = read_session(&self.dir).unwrap_or_default();
            let has_rect = session.rect[2] > 300 && session.rect[3] > 200;
            if has_rect && (self.sleep_was_hidden || self.sleep_was_minimized) {
                SetWindowPos(
                    self.hwnd,
                    null_mut(),
                    session.rect[0],
                    session.rect[1],
                    session.rect[2],
                    session.rect[3],
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            let feed_status = self.feed.status();
            let monitoring = if feed_status.enabled && feed_status.watcher_healthy {
                "文件变化仍由轻量进程记录。"
            } else {
                "变化监测未启用或已失败，唤醒时将完整校验索引。"
            };
            let message = format!(
                "搜索引擎已休眠，索引、查询缓存和搜索线程已释放。返回本窗口或按“继续搜索”即可唤醒。{monitoring}{}",
                self.last_error.as_deref().unwrap_or("")
            );
            self.status(&message);
            if self.sleep_was_hidden {
                ShowWindow(self.hwnd, SW_HIDE);
                self.set_phase("asleep-tray", "托盘中仅保留轻量唤醒进程");
            } else if self.sleep_was_minimized {
                ShowWindow(self.hwnd, SW_SHOWMINNOACTIVE);
                self.set_phase("asleep-visible", "后台窗口仅保留唤醒入口");
            } else {
                // 休眠窗口必须静默置于当前前台窗口之后，严禁弹出覆盖用户正在使用的前台窗口。
                let fg = GetForegroundWindow();
                let insert_after = if !fg.is_null() && fg != self.hwnd {
                    fg
                } else {
                    HWND_BOTTOM
                };
                if has_rect {
                    SetWindowPos(
                        self.hwnd,
                        insert_after,
                        session.rect[0],
                        session.rect[1],
                        session.rect[2],
                        session.rect[3],
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                } else {
                    SetWindowPos(
                        self.hwnd,
                        insert_after,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
                self.set_phase("asleep-visible", "后台窗口仅保留唤醒入口");
            }
        }
    }

    unsafe fn hide_to_tray(&mut self) {
        if self.exiting || self.hibernating {
            return;
        }
        if let Some(worker) = &self.worker
            && !worker.hwnd.is_null()
        {
            unsafe {
                PostMessageW(worker.hwnd, WORKER_CONTROL, 7, 0);
            }
            self.sleep_was_hidden = true;
            self.set_phase("asleep-tray", "已通过 MCP 隐藏到托盘");
        } else {
            self.sleep_was_hidden = true;
            self.set_phase("asleep-tray", "托盘中没有活动窗口");
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }
    unsafe fn tick(&mut self) {
        if self.exiting
            && self
                .exit_requested
                .is_some_and(|time| time.elapsed() >= Duration::from_secs(15))
        {
            self.exit_requested = None;
            if let Some(worker) = self.worker.as_mut()
                && worker.child.try_wait().ok().flatten().is_none()
            {
                self.last_error = Some(match worker.child.kill() {
                    Ok(()) => {
                        "退出等待超时，已结束本实例搜索子进程；未完成的快照不会用于快速恢复。"
                            .into()
                    }
                    Err(error) => format!("退出等待超时，结束本实例搜索子进程失败：{error}"),
                });
                self.write_runtime();
            }
        }
        let stopped = self
            .worker
            .as_mut()
            .and_then(|w| w.child.try_wait().ok().flatten());
        if let Some(code) = stopped {
            self.worker.take();
            self.background_since = None;
            self.recovery_check = None;
            if self.exiting {
                self.set_phase("exiting", "搜索进程已结束，正在退出唤醒进程");
                unsafe {
                    PostMessageW(self.hwnd, HOST_DESTROY, 0, 0);
                }
                return;
            }
            if self.phase == "recovering" {
                self.sleep_was_hidden = false;
                self.sleep_was_minimized = false;
                unsafe {
                    self.sleep_window();
                }
                self.set_phase("error", "已结束无响应的搜索进程，保留唤醒入口");
                unsafe {
                    ShowWindow(self.hwnd, SW_SHOWNORMAL);
                }
                return;
            }
            if self.restarting {
                self.restarting = false;
                match AppConfig::load(&self.dir).and_then(|cfg| {
                    let feed = HostFeed::start(
                        &scan_options(&cfg, &self.dir),
                        cfg.watch_changes,
                        &self.dir,
                    )?;
                    Ok((cfg, feed))
                }) {
                    Ok((cfg, feed)) => {
                        self.config = cfg;
                        self.feed = feed;
                        unsafe {
                            self.wake(false);
                        }
                    }
                    Err(e) => {
                        self.last_error = Some(format!("无法应用索引设置：{e:#}"));
                        unsafe {
                            self.sleep_window();
                        }
                    }
                }
                return;
            }
            if self.hibernating {
                self.hibernating = false;
                if !code.success() {
                    self.last_error = Some(format!(
                        "休眠保存失败（退出码 {code}）；下次唤醒将重新校验索引。"
                    ));
                }
                unsafe {
                    self.sleep_window();
                }
                if self.pending_show {
                    self.pending_show = false;
                    unsafe {
                        self.wake(self.pending_settings);
                    }
                }
            } else if !code.success() {
                self.last_error = Some(format!(
                    "搜索进程异常退出（{code}），可重新唤醒；旧快照不会用于快速恢复。"
                ));
                self.sleep_was_hidden = false;
                unsafe {
                    self.sleep_window();
                }
                self.set_phase("error", "搜索进程异常，保留可操作的唤醒入口");
            } else {
                // A real Exit button in the worker exits the whole application.
                self.exiting = true;
                self.set_phase("exiting", "搜索窗口已退出");
                unsafe {
                    PostMessageW(self.hwnd, HOST_DESTROY, 0, 0);
                }
            }
            return;
        }
        if self.recovery_check.is_some() {
            self.check_recovery();
            return;
        }
        if self.exiting
            || self.hibernating
            || self.restarting
            || self.menu_active
            || self.phase == "recovering"
        {
            self.write_runtime();
            return;
        }
        let Some(w) = &self.worker else {
            self.write_runtime();
            return;
        };
        if w.hwnd.is_null() || w.indexing {
            return;
        }
        unsafe {
            let hidden = IsWindowVisible(w.hwnd) == 0;
            let minimized = IsIconic(w.hwnd) != 0;
            // An invisible/iconic worker is never an active search window,
            // even if Windows temporarily leaves its PID as foreground.
            if !hidden && !minimized {
                if windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(w.hwnd) == 0 {
                    self.background_since = None;
                    return;
                }
                let foreground = GetForegroundWindow();
                let mut foreground_pid = 0;
                if !foreground.is_null() {
                    GetWindowThreadProcessId(foreground, &mut foreground_pid);
                }
                if foreground_pid == w.child.id()
                    || (foreground_pid == std::process::id() && IsWindowVisible(self.hwnd) != 0)
                {
                    self.background_since = None;
                    self.set_phase("foreground", "搜索窗口或本应用弹窗正在前台");
                    return;
                }
                // NULL during a short activation transition is protected by
                // the same grace period; it cannot pin the engine forever.
            }
            let grace = if hidden || minimized {
                self.config.tray_release_seconds
            } else {
                self.config.background_release_seconds
            };
            let background_phase = if hidden || minimized {
                "tray-grace"
            } else {
                "background-grace"
            };
            if self.phase != background_phase {
                self.background_since = None;
            }
            let since = *self.background_since.get_or_insert_with(Instant::now);
            if since.elapsed() < Duration::from_secs(grace) {
                self.set_phase(
                    if hidden || minimized {
                        "tray-grace"
                    } else {
                        "background-grace"
                    },
                    "短暂切换保留引擎，等待缓冲期",
                );
                return;
            }
            self.sleep_was_hidden = hidden;
            self.sleep_was_minimized = minimized;
            self.pending_show = false;
            self.pending_settings = false;
            self.hibernating = true;
            PostMessageW(w.hwnd, WORKER_CONTROL, 4, 0);
            self.set_phase("hibernating", "后台缓冲期结束，保存状态并释放搜索进程");
        }
    }
    unsafe fn reload_config(&mut self) {
        match AppConfig::load(&self.dir) {
            Ok(cfg) => {
                let changed = cfg.roots != self.config.roots
                    || cfg.excluded != self.config.excluded
                    || cfg.include_hidden != self.config.include_hidden
                    || cfg.watch_changes != self.config.watch_changes;
                let worker_present = self
                    .worker
                    .as_ref()
                    .is_some_and(|worker| !worker.hwnd.is_null());
                self.config = cfg;
                if changed && worker_present {
                    self.restarting = true;
                    self.hibernating = false;
                    if let Some(w) = &self.worker {
                        unsafe {
                            PostMessageW(w.hwnd, WORKER_CONTROL, 5, 0);
                        }
                    }
                    self.set_phase("starting", "索引范围或监测设置已更改，重新建立恢复边界");
                } else {
                    if let Some(w) = &self.worker {
                        unsafe {
                            PostMessageW(w.hwnd, WORKER_CONTROL, 6, 0);
                        }
                    }
                    self.write_runtime();
                }
            }
            Err(e) => {
                self.last_error = Some(format!("无法读取新设置：{e:#}"));
                self.write_runtime();
            }
        }
    }
    unsafe fn layout(&self) {
        unsafe {
            let mut r: RECT = zeroed();
            GetClientRect(self.hwnd, &mut r);
            let dpi = GetDpiForWindow(self.hwnd).max(96) as i32;
            let p = |v| v * dpi / 96;
            MoveWindow(
                GetDlgItem(self.hwnd, 3100),
                p(20),
                p(20),
                (r.right - p(40)).max(1),
                p(44),
                1,
            );
            MoveWindow(
                GetDlgItem(self.hwnd, 3001),
                p(20),
                p(82),
                (r.right - p(40)).max(1),
                (r.bottom - p(154)).max(p(60)),
                1,
            );
            for (i, id) in [WAKE, SETTINGS, EXIT].into_iter().enumerate() {
                MoveWindow(
                    GetDlgItem(self.hwnd, id as i32),
                    p(20 + i as i32 * 160),
                    r.bottom - p(52),
                    p(148),
                    p(32),
                    1,
                );
            }
        }
    }
}
unsafe fn show_tray_menu(hwnd: HWND, anchor: Option<POINT>) -> u32 {
    unsafe {
        let menu = CreatePopupMenu();
        AppendMenuW(menu, MF_STRING, 1, wide("打开极搜").as_ptr());
        AppendMenuW(menu, MF_STRING, SETTINGS, wide("设置").as_ptr());
        AppendMenuW(menu, MF_STRING, RECOVER, wide("诊断并恢复无响应").as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, 1010, wide("退出极搜").as_ptr());
        let point = anchor
            .filter(|p| p.x != -1 || p.y != -1)
            .unwrap_or_else(|| {
                let mut p: POINT = zeroed();
                GetCursorPos(&mut p);
                p
            });
        // Win11 托盘菜单置顶 5 步：SetWindowPos(HWND_TOPMOST) -> SetForegroundWindow -> TrackPopupMenuEx -> DestroyMenu -> PostMessageW(WM_NULL)
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        SetForegroundWindow(hwnd);
        let command = TrackPopupMenuEx(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            point.x,
            point.y,
            hwnd,
            null(),
        );
        DestroyMenu(menu);
        PostMessageW(hwnd, WM_NULL, 0, 0);
        command as u32
    }
}
fn directory_identity(dir: &Path) -> u64 {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    dir.to_string_lossy()
        .trim_start_matches("\\\\?\\")
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\")
        .to_lowercase()
        .hash(&mut hash);
    hash.finish()
}

/// Return the hidden wake-host window for exactly this data directory.
pub fn find_host_window(dir: &Path) -> Option<isize> {
    let dir = std::fs::canonicalize(dir).ok()?;
    let class: Vec<u16> = format!(
        "QuickSearch.Preview.Host.{:016x}",
        directory_identity(&dir)
    )
    .encode_utf16()
    .chain(Some(0))
    .collect();
    let hwnd = unsafe { FindWindowW(class.as_ptr(), null()) };
    (!hwnd.is_null()).then_some(hwnd as isize)
}

pub fn run(dir: PathBuf) -> Result<()> {
    let dir = dir.canonicalize().context("无法规范极搜配置目录")?;
    unsafe {
        let identity = directory_identity(&dir);
        let class = format!("QuickSearch.Preview.Host.{identity:016x}");
        let args: Vec<_> = std::env::args().collect();
        let intent = if args.iter().any(|a| a == "--quit") {
            3
        } else if args.iter().any(|a| a == "--settings") {
            2
        } else if args.iter().any(|a| a == "--hide") {
            5
        } else if args.iter().any(|a| a == "--reload") {
            4
        } else if args.iter().any(|a| a == "--tray") {
            0
        } else {
            1
        };
        let mutex_name = wide(&format!("Local\\QuickSearch.Preview.Host.{identity:016x}"));
        let mutex = CreateMutexW(null(), 0, mutex_name.as_ptr());
        let mutex_error = GetLastError();
        if mutex.is_null() {
            bail!("无法创建极搜实例锁：{mutex_error}");
        }
        let already = mutex_error == ERROR_ALREADY_EXISTS;
        let _mutex = Handle(mutex);
        if already {
            for _ in 0..100 {
                let existing = FindWindowW(wide(&class).as_ptr(), null());
                if !existing.is_null() {
                    if matches!(intent, 1 | 2) {
                        let mut host_pid = 0;
                        if GetWindowThreadProcessId(existing, &mut host_pid) != 0 {
                            AllowSetForegroundWindow(host_pid);
                        }
                    }
                    if PostMessageW(existing, HOST_CONTROL, intent, 0) == 0 {
                        return Err(std::io::Error::last_os_error())
                            .context("无法将启动请求发送到已运行的极搜");
                    }
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            bail!("极搜正在启动，请稍后重试");
        }
        if matches!(intent, 3..=5) {
            return Ok(());
        }
        // The normal edition uses this same profile lease. Explicitly sharing
        // a data directory must not allow two writers in different editions.
        let profile_mutex_name = wide(&format!("Local\\QuickSearch.{identity:016x}"));
        let profile_mutex = CreateMutexW(null(), 0, profile_mutex_name.as_ptr());
        let profile_mutex_error = GetLastError();
        if profile_mutex.is_null() {
            bail!("无法锁定极搜配置目录：{profile_mutex_error}");
        }
        let profile_in_use = profile_mutex_error == ERROR_ALREADY_EXISTS;
        let _profile_mutex = Handle(profile_mutex);
        if profile_in_use {
            bail!("此配置目录正由另一实例使用，请为极搜使用独立目录");
        }
        let config = AppConfig::load(&dir)?;
        if !(1..=3600).contains(&config.background_release_seconds)
            || !(1..=3600).contains(&config.tray_release_seconds)
        {
            bail!("后台与托盘释放等待时间必须在 1 至 3600 秒之间");
        }
        let feed = HostFeed::start(&scan_options(&config, &dir), config.watch_changes, &dir)?;
        let exit_name = wide(&exit_event_name(&feed.endpoint(0)));
        let exit_event = CreateEventW(null(), 1, 0, exit_name.as_ptr());
        let exit_event_error = GetLastError();
        if exit_event.is_null() {
            return Err(std::io::Error::from_raw_os_error(exit_event_error as i32))
                .context("无法创建极搜退出通知");
        }
        let exit_event = Handle(exit_event);
        if exit_event_error == ERROR_ALREADY_EXISTS {
            bail!("极搜退出通知标识已被占用");
        }
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            bail!("无法创建极搜进程清理边界");
        }
        let job = Handle(job);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            bail!("无法设置极搜子进程退出清理");
        }
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(null());
        let icon = LoadIconW(instance, 101usize as *const u16);
        let class_name = wide(&class);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(host_proc),
            hInstance: instance,
            hIcon: icon,
            hIconSm: icon,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class_name.as_ptr(),
            ..zeroed()
        };
        if RegisterClassExW(&wc) == 0 {
            bail!("无法注册极搜唤醒窗口");
        }
        let font_face = wide(crate::ui::preferred_font_face());
        let font = CreateFontW(
            -18,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            font_face.as_ptr(),
        );
        let host = Box::new(RefCell::new(Host {
            hwnd: null_mut(),
            tray_menu_hwnd: null_mut(),
            dir,
            config,
            feed,
            exit_event,
            worker: None,
            job,
            tray: zeroed(),
            tray_ok: false,
            tray_v4: false,
            taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            brush: CreateSolidBrush(0x00f0f5f5),
            font,
            icon,
            phase: "starting".into(),
            generation: 0,
            background_since: None,
            hibernating: false,
            sleep_was_hidden: true,
            sleep_was_minimized: false,
            exiting: false,
            restarting: false,
            pending_show: false,
            pending_settings: false,
            last_error: None,
            last_runtime: String::new(),
            reason: "初始化轻量唤醒进程".into(),
            suppress_activation_wake: false,
            menu_active: false,
            exit_requested: None,
            recovery_check: None,
            recovery_notice: None,
        }));
        let raw = Box::into_raw(host);
        let hwnd = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            wide(&class).as_ptr(),
            wide(PRODUCT).as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            900,
            560,
            null_mut(),
            null_mut(),
            instance,
            raw.cast(),
        );
        if hwnd.is_null() {
            drop(Box::from_raw(raw));
            bail!("无法创建极搜唤醒窗口");
        }
        // 专用于 Win11 托盘右键菜单置顶的 0x0 隐藏宿主窗口，与休眠展示窗口彻底解耦，
        // 避免 WS_EX_TOPMOST 导致休眠窗口在后台弹出到前台。
        let tray_menu_hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            wide("STATIC").as_ptr(),
            wide("").as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        (*raw).borrow_mut().tray_menu_hwnd = tray_menu_hwnd;
        crate::main_style::set_active_theme((*raw).borrow().config.theme_mode);
        crate::main_style::apply_window_chrome(hwnd, crate::main_style::high_contrast());
        {
            let mut host = (*raw).borrow_mut();
            host.add_tray();
            SetTimer(hwnd, TICK, 250, None);
            if intent == 0 || (host.config.start_hidden && !args.iter().any(|a| a == "--show")) {
                if host.tray_ok {
                    host.set_phase("asleep-tray", "托盘启动时不加载搜索引擎");
                } else {
                    host.status("托盘注册失败，请使用窗口继续搜索或退出。");
                    ShowWindow(hwnd, SW_SHOWNORMAL);
                    host.set_phase("error", "托盘不可用，保留可操作窗口");
                }
            } else {
                host.wake(intent == 2);
            }
        }
        let mut msg: MSG = zeroed();
        let mut failure = None;
        loop {
            let got = GetMessageW(&mut msg, null_mut(), 0, 0);
            if got == 0 {
                break;
            }
            if got < 0 {
                failure = Some(anyhow!("极搜唤醒消息读取失败"));
                break;
            }
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if IsWindow(hwnd) != 0 {
            DestroyWindow(hwnd);
        }
        let host = Box::from_raw(raw).into_inner();
        let exit_dir = host.dir.clone();
        DeleteObject(host.font);
        DeleteObject(host.brush);
        exit_trace(&exit_dir, "host_drop_begin");
        drop(host);
        exit_trace(&exit_dir, "host_drop_end");
        if let Some(e) = failure {
            return Err(e);
        }
    }
    Ok(())
}
unsafe extern "system" fn host_proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(l as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            (*(create.lpCreateParams as *mut RefCell<Host>))
                .borrow_mut()
                .hwnd = hwnd;
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RefCell<Host>;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, message, w, l);
        }
        // ShowWindow/activation can synchronously reenter while Host is
        // borrowed. Defer the intent until the sleep transition is published.
        if (message == WM_ACTIVATEAPP && w != 0) || message == WM_SETFOCUS {
            defer_activation(hwnd);
        }
        let Ok(mut host) = (*ptr).try_borrow_mut() else {
            return DefWindowProcW(hwnd, message, w, l);
        };
        if message == host.taskbar_created {
            host.add_tray();
            return 0;
        }
        match message {
            WM_CREATE => {
                for (id, class, label, style) in [
                    (3100, "STATIC", PRODUCT, 0),
                    (3001, "STATIC", "搜索引擎尚未加载，按继续搜索即可开始。", 0),
                    (
                        WAKE,
                        "BUTTON",
                        "继续搜索(&C)",
                        WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
                    ),
                    (
                        SETTINGS,
                        "BUTTON",
                        "设置(&S)",
                        WS_TABSTOP | BS_PUSHBUTTON as u32,
                    ),
                    (
                        EXIT,
                        "BUTTON",
                        "退出(&X)",
                        WS_TABSTOP | BS_PUSHBUTTON as u32,
                    ),
                ] {
                    let child = CreateWindowExW(
                        0,
                        wide(class).as_ptr(),
                        wide(label).as_ptr(),
                        WS_CHILD | WS_VISIBLE | style,
                        0,
                        0,
                        1,
                        1,
                        hwnd,
                        id as HMENU,
                        GetModuleHandleW(null()),
                        null(),
                    );
                    SendMessageW(child, WM_SETFONT, host.font as usize, 1);
                }
                host.layout();
                0
            }
            WM_SIZE => {
                host.layout();
                0
            }
            WM_GETMINMAXINFO => {
                let m = &mut *(l as *mut MINMAXINFO);
                m.ptMinTrackSize = POINT { x: 540, y: 300 };
                0
            }
            WM_DPICHANGED => {
                let r = &*(l as *const RECT);
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                host.layout();
                0
            }
            WM_COMMAND => {
                match w & 0xffff {
                    WAKE => host.wake(false),
                    SETTINGS => host.wake(true),
                    EXIT => host.request_exit(),
                    _ => {}
                }
                0
            }
            WM_MOUSEACTIVATE => {
                let hit = l as u32 & 0xffff;
                host.suppress_activation_wake = hit != HTCLIENT;
                MA_ACTIVATE as isize
            }
            ACTIVATION_RETRY => {
                ACTIVATION_PENDING.with(|pending| pending.set(false));
                if !host.suppress_activation_wake
                    && !host.menu_active
                    && IsWindowVisible(hwnd) != 0
                    && GetForegroundWindow() == hwnd
                    && !host.exiting
                    && activation_can_wake(&host.phase, host.worker.is_some(), host.hibernating)
                {
                    host.wake(false)
                }
                0
            }
            WM_ACTIVATEAPP if w != 0 => 0,
            WM_ACTIVATEAPP => {
                host.suppress_activation_wake = false;
                0
            }
            HOST_DESTROY => {
                drop(host);
                DestroyWindow(hwnd);
                0
            }
            WM_TIMER if w == TICK => {
                // A nested message loop can consume the posted activation
                // while Host is borrowed. Retry that intent on the next tick.
                if ACTIVATION_PENDING.with(|pending| pending.replace(false)) {
                    defer_activation(hwnd);
                }
                host.tick();
                0
            }
            HOST_CONTROL => {
                match w {
                    0 => {}
                    2 => host.wake(true),
                    3 => host.request_exit(),
                    4 => host.reload_config(),
                    5 => host.hide_to_tray(),
                    _ => host.wake(false),
                }
                0
            }
            REGISTER => {
                let mut pid = 0;
                GetWindowThreadProcessId(l as HWND, &mut pid);
                let pending_show = host.pending_show;
                let pending_settings = host.pending_settings;
                let exiting = host.exiting;
                if let Some(worker) = host
                    .worker
                    .as_mut()
                    .filter(|child| child.child.id() == w as u32 && pid == w as u32)
                {
                    worker.hwnd = l as HWND;
                    if exiting {
                        PostMessageW(worker.hwnd, WORKER_CONTROL, 3, 0);
                    } else if pending_show {
                        AllowSetForegroundWindow(worker.child.id());
                        if PostMessageW(
                            worker.hwnd,
                            WORKER_CONTROL,
                            if pending_settings { 2 } else { 1 },
                            0,
                        ) == 0
                        {
                            let error = std::io::Error::last_os_error();
                            let message = format!("无法显示极搜搜索窗口：{error}，请重试打开。");
                            host.last_error = Some(message.clone());
                            host.status(&message);
                            ShowWindow(hwnd, SW_SHOWNORMAL);
                            host.set_phase("error", "搜索窗口显示请求发送失败");
                            return 0;
                        }
                        host.pending_show = false;
                        host.pending_settings = false;
                    }
                    ShowWindow(hwnd, SW_HIDE);
                    host.write_runtime();
                }
                0
            }
            WORKER_STATE => {
                if let Some(worker) = host
                    .worker
                    .as_mut()
                    .filter(|child| child.child.id() == w as u32)
                {
                    worker.ready = l & 1 != 0;
                    worker.indexing = l & 2 != 0;
                    host.write_runtime();
                }
                0
            }
            WORKER_OPERATION => {
                if let Some(worker) = host
                    .worker
                    .as_mut()
                    .filter(|child| child.child.id() == w as u32)
                {
                    worker.operation = l;
                }
                0
            }
            RECOVERY_NOTICE => {
                let message = host.recovery_notice.take();
                drop(host);
                if let Some(message) = message {
                    MessageBoxW(
                        hwnd,
                        wide(&message).as_ptr(),
                        wide("极搜 · 无响应诊断").as_ptr(),
                        MB_OK | MB_ICONINFORMATION,
                    );
                }
                0
            }
            WORKER_ASLEEP => {
                if host
                    .worker
                    .as_ref()
                    .is_some_and(|child| child.child.id() == w as u32)
                    && l == 0
                {
                    host.hibernating = false;
                    host.background_since = None;
                    host.last_error = Some("搜索进程正在建立索引或显示弹窗，已延后休眠。".into());
                    host.write_runtime();
                }
                0
            }
            CONFIG_CHANGED => {
                if host
                    .worker
                    .as_ref()
                    .is_some_and(|child| child.child.id() == w as u32)
                {
                    host.reload_config()
                }
                0
            }
            quick_search::resume::RPC_MESSAGE => host.feed.on_request(),
            TRAY => {
                let event = (l as u32) & 0xFFFF;
                let v4 = host.tray_v4;
                match event {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK if !v4 => host.wake(false),
                    NIN_SELECT | NIN_KEYSELECT => host.wake(false),
                    WM_RBUTTONUP | WM_CONTEXTMENU if !v4 => {
                        let menu_owner = if !host.tray_menu_hwnd.is_null() {
                            host.tray_menu_hwnd
                        } else {
                            hwnd
                        };
                        host.menu_active = true;
                        drop(host);
                        let command = show_tray_menu(menu_owner, None);
                        if let Ok(mut host) = (*ptr).try_borrow_mut() {
                            host.menu_active = false;
                            match command as usize {
                                1 => host.wake(false),
                                SETTINGS => host.wake(true),
                                RECOVER => host.start_recovery(),
                                1010 => host.request_exit(),
                                _ => {}
                            }
                        }
                        return 0;
                    }
                    WM_CONTEXTMENU => {
                        let anchor = Some(POINT {
                            x: w as i16 as i32,
                            y: (w >> 16) as i16 as i32,
                        });
                        let menu_owner = if !host.tray_menu_hwnd.is_null() {
                            host.tray_menu_hwnd
                        } else {
                            hwnd
                        };
                        host.menu_active = true;
                        drop(host);
                        let command = show_tray_menu(menu_owner, anchor);
                        if let Ok(mut host) = (*ptr).try_borrow_mut() {
                            host.menu_active = false;
                            match command as usize {
                                1 => host.wake(false),
                                SETTINGS => host.wake(true),
                                RECOVER => host.start_recovery(),
                                1010 => host.request_exit(),
                                _ => {}
                            }
                        }
                        return 0;
                    }
                    _ => {}
                }
                0
            }
            WM_CLOSE => {
                if host.config.close_to_tray && host.tray_ok && !host.exiting {
                    ShowWindow(hwnd, SW_HIDE);
                    host.sleep_was_hidden = true;
                    host.set_phase("asleep-tray", "关闭唤醒窗口到托盘");
                    0
                } else {
                    host.request_exit();
                    0
                }
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                SetTextColor(w as HDC, 0x002e1a1a);
                SetBkColor(w as HDC, 0x00f0f5f5);
                host.brush as isize
            }
            WM_ERASEBKGND => {
                let mut r: RECT = zeroed();
                GetClientRect(hwnd, &mut r);
                FillRect(w as HDC, &r, host.brush);
                1
            }
            WM_DESTROY => {
                exit_trace(&host.dir, "host_window_destroyed");
                KillTimer(hwnd, TICK);
                if host.tray_ok {
                    Shell_NotifyIconW(NIM_DELETE, &host.tray);
                    host.tray_ok = false;
                }
                if !host.tray_menu_hwnd.is_null() {
                    DestroyWindow(host.tray_menu_hwnd);
                    host.tray_menu_hwnd = null_mut();
                }
                PostQuitMessage(0);
                0
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(host);
                DefWindowProcW(hwnd, message, w, l)
            }
            _ => {
                drop(host);
                DefWindowProcW(hwnd, message, w, l)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn isolated_exit_event() -> (Endpoint, Handle) {
        let endpoint = Endpoint {
            hwnd: 0,
            host_pid: std::process::id(),
            host_created: 0,
            nonce: format!(
                "{:x}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ),
            scope_key: String::new(),
            profile: PathBuf::new(),
            event_name: String::new(),
        };
        let name = wide(&exit_event_name(&endpoint));
        let event = unsafe { CreateEventW(null(), 1, 0, name.as_ptr()) };
        assert!(!event.is_null());
        (endpoint, Handle(event))
    }

    #[test]
    fn exit_signal_reaches_cleanup_without_a_search_window() {
        let (endpoint, event) = isolated_exit_event();
        let listener = WorkerExitSignal::start(&endpoint).unwrap();
        let requested = listener.flag();
        assert!(!requested.load(Ordering::Acquire));
        assert_ne!(unsafe { SetEvent(event.0) }, 0);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !requested.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(requested.load(Ordering::Acquire));
        drop(listener);
    }

    #[test]
    fn stopping_exit_listener_does_not_cancel_a_normal_hibernation() {
        let (endpoint, _event) = isolated_exit_event();
        let listener = WorkerExitSignal::start(&endpoint).unwrap();
        let requested = listener.flag();
        drop(listener);
        assert!(!requested.load(Ordering::Acquire));
    }

    #[test]
    fn deferred_activation_only_uses_existing_sleep_wake_states() {
        assert!(activation_can_wake("asleep-visible", false, false));
        assert!(activation_can_wake("hibernating", true, true));
        assert!(!activation_can_wake("asleep-tray", false, false));
        assert!(!activation_can_wake("waking", true, false));
        assert!(!activation_can_wake("foreground", true, false));
        assert!(!activation_can_wake("asleep-visible", true, false));
    }
}

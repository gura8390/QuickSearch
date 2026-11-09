//! Preview-only wake host. No Index, query pool, or elevated broker lives here.
//! The search UI is a child process whose complete heap is reclaimed on sleep.
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    hash::{Hash, Hasher},
    mem::{size_of, zeroed},
    path::{Path, PathBuf},
    process::{Child, Command},
    ptr::{null, null_mut},
    sync::OnceLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use wanwu_search::{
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

pub const PRODUCT: &str = "万物搜索 · 预览版";
pub const WORKER_CONTROL: u32 = WM_APP + 21;
pub const REGISTER: u32 = WM_APP + 63;
pub const WORKER_STATE: u32 = WM_APP + 64;
pub const CONFIG_CHANGED: u32 = WM_APP + 65;
pub const WORKER_ASLEEP: u32 = WM_APP + 66;
const HOST_CONTROL: u32 = WM_APP + 67;
const TRAY: u32 = WM_APP + 68;
const HOST_DESTROY: u32 = WM_APP + 69;
const TICK: usize = 31;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const WAKE: usize = 3002;
const SETTINGS: usize = 3003;
const EXIT: usize = 3004;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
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
pub fn validate_worker_owner(_dir: &Path) -> Result<()> {
    let ep = worker_endpoint().context("预览版搜索进程缺少唤醒进程身份，不能独立启动内部入口")?;
    unsafe {
        let mut pid = 0;
        if GetWindowThreadProcessId(ep.hwnd as HWND, &mut pid) == 0 || pid != ep.host_pid {
            bail!("预览版唤醒窗口身份已失效");
        }
        let h = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            ep.host_pid,
        );
        if h.is_null() {
            bail!("无法连接预览版唤醒进程");
        }
        let matches = created_filetime(h).is_ok_and(|t| t == ep.host_created)
            && WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
        CloseHandle(h);
        if !matches {
            bail!("预览版唤醒进程已退出或身份发生变化");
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
                return Err(error).context("无法保存预览版运行状态");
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
        roots: cfg.roots.clone(),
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
}
struct Host {
    hwnd: HWND,
    dir: PathBuf,
    config: AppConfig,
    feed: HostFeed,
    worker: Option<Worker>,
    job: Handle,
    tray: NOTIFYICONDATAW,
    tray_ok: bool,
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
}
impl Host {
    unsafe fn add_tray(&mut self) {
        unsafe {
            self.tray = zeroed();
            self.tray.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            self.tray.hWnd = self.hwnd;
            self.tray.uID = 1;
            self.tray.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            self.tray.uCallbackMessage = TRAY;
            self.tray.hIcon = self.icon;
            for (out, c) in self.tray.szTip.iter_mut().zip(wide(PRODUCT)) {
                *out = c;
            }
            self.tray_ok = Shell_NotifyIconW(NIM_ADD, &self.tray) != 0;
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
        let value = serde_json::json!({"schema":"wanwu.preview-runtime.v1","host":{"pid":std::process::id(),"created_filetime":ep.host_created,"hwnd":self.hwnd as usize},"worker":self.worker.as_ref().map(|w|serde_json::json!({"pid":w.child.id(),"created_filetime":w.created,"hwnd":w.hwnd as usize,"ready":w.ready,"indexing":w.indexing})),"phase":self.phase,"generation":self.generation,"nonce":ep.nonce,"background_release_seconds":self.config.background_release_seconds,"tray_release_seconds":self.config.tray_release_seconds,"sleep_ready":asleep,"last_error":self.last_error,"reason":self.reason,"feed":self.feed.status()});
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
                    PostMessageW(w.hwnd, WORKER_CONTROL, if settings { 2 } else { 1 }, 0);
                }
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
        let mut child = cmd.spawn().context("无法启动预览版搜索进程")?;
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
            bail!("无法绑定预览版搜索进程身份");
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
            return Err(std::io::Error::last_os_error()).context("无法建立预览版进程清理边界");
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
        });
        unsafe {
            self.status("正在唤醒搜索引擎并校验文件变化…");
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
        self.exiting = true;
        self.exit_requested.get_or_insert_with(Instant::now);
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
    unsafe fn sleep_window(&mut self) {
        unsafe {
            let session = read_session(&self.dir).unwrap_or_default();
            if session.rect[2] > 300 && session.rect[3] > 200 {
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
            } else {
                ShowWindow(
                    self.hwnd,
                    if self.sleep_was_minimized {
                        SW_SHOWMINNOACTIVE
                    } else {
                        SW_SHOWNOACTIVATE
                    },
                );
                self.set_phase("asleep-visible", "后台窗口仅保留唤醒入口");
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
            if self.exiting {
                self.set_phase("exiting", "搜索进程已结束，正在退出唤醒进程");
                unsafe {
                    PostMessageW(self.hwnd, HOST_DESTROY, 0, 0);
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
                        self.last_error = Some(format!("无法应用预览版索引设置：{e:#}"));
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
        if self.exiting || self.hibernating || self.restarting || self.menu_active {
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
                if changed {
                    self.restarting = true;
                    self.hibernating = false;
                    if let Some(w) = &self.worker {
                        unsafe {
                            PostMessageW(w.hwnd, WORKER_CONTROL, 5, 0);
                        }
                    }
                    self.set_phase("starting", "索引范围或监测设置已更改，重新建立恢复边界");
                } else {
                    self.config = cfg;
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
unsafe fn show_tray_menu(hwnd: HWND) -> u32 {
    unsafe {
        let menu = CreatePopupMenu();
        AppendMenuW(menu, MF_STRING, 1, wide("打开万物搜索").as_ptr());
        AppendMenuW(menu, MF_STRING, SETTINGS, wide("设置").as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, 1010, wide("退出万物搜索").as_ptr());
        let mut point: POINT = zeroed();
        GetCursorPos(&mut point);
        SetForegroundWindow(hwnd);
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            point.x,
            point.y,
            0,
            hwnd,
            null(),
        );
        DestroyMenu(menu);
        PostMessageW(hwnd, WM_NULL, 0, 0);
        command as u32
    }
}
pub fn run(dir: PathBuf) -> Result<()> {
    let dir = dir.canonicalize().context("无法规范预览版配置目录")?;
    unsafe {
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        dir.to_string_lossy()
            .trim_start_matches("\\\\?\\")
            .trim_end_matches(['\\', '/'])
            .replace('/', "\\")
            .to_lowercase()
            .hash(&mut hash);
        let identity = hash.finish();
        let class = format!("WanWuSearch.Preview.Host.{identity:016x}");
        let args: Vec<_> = std::env::args().collect();
        let intent = if args.iter().any(|a| a == "--quit") {
            3
        } else if args.iter().any(|a| a == "--settings") {
            2
        } else if args.iter().any(|a| a == "--tray") {
            0
        } else {
            1
        };
        let mutex = CreateMutexW(
            null(),
            0,
            wide(&format!("Local\\WanWuSearch.Preview.Host.{identity:016x}")).as_ptr(),
        );
        if mutex.is_null() {
            bail!("无法创建预览版实例锁");
        }
        let already = GetLastError() == ERROR_ALREADY_EXISTS;
        let _mutex = Handle(mutex);
        if already {
            for _ in 0..100 {
                let existing = FindWindowW(wide(&class).as_ptr(), null());
                if !existing.is_null() {
                    PostMessageW(existing, HOST_CONTROL, intent, 0);
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            bail!("预览版正在启动，请稍后重试");
        }
        if intent == 3 {
            return Ok(());
        }
        // The normal edition uses this same profile lease. Explicitly sharing
        // a data directory must not allow two writers in different editions.
        let profile_mutex = CreateMutexW(
            null(),
            0,
            wide(&format!("Local\\WanWuSearch.{identity:016x}")).as_ptr(),
        );
        if profile_mutex.is_null() {
            bail!("无法锁定预览版配置目录");
        }
        let profile_in_use = GetLastError() == ERROR_ALREADY_EXISTS;
        let _profile_mutex = Handle(profile_mutex);
        if profile_in_use {
            bail!("此配置目录正由普通版或另一实例使用，请为预览版使用独立目录");
        }
        let config = AppConfig::load(&dir)?;
        if !(1..=3600).contains(&config.background_release_seconds)
            || !(1..=3600).contains(&config.tray_release_seconds)
        {
            bail!("后台与托盘释放等待时间必须在 1 至 3600 秒之间");
        }
        let feed = HostFeed::start(&scan_options(&config, &dir), config.watch_changes, &dir)?;
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            bail!("无法创建预览版进程清理边界");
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
            bail!("无法设置预览版子进程退出清理");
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
            bail!("无法注册预览版唤醒窗口");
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
            dir,
            config,
            feed,
            worker: None,
            job,
            tray: zeroed(),
            tray_ok: false,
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
            bail!("无法创建预览版唤醒窗口");
        }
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
                failure = Some(anyhow!("预览版唤醒消息读取失败"));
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
        DeleteObject(host.font);
        DeleteObject(host.brush);
        drop(host);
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
            WM_ACTIVATEAPP if w != 0 => {
                if !host.suppress_activation_wake
                    && host.phase == "asleep-visible"
                    && IsWindowVisible(hwnd) != 0
                    && host.worker.is_none()
                    && !host.exiting
                {
                    host.wake(false)
                }
                0
            }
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
                host.tick();
                0
            }
            HOST_CONTROL => {
                match w {
                    0 => {}
                    2 => host.wake(true),
                    3 => host.request_exit(),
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
                        PostMessageW(
                            worker.hwnd,
                            WORKER_CONTROL,
                            if pending_settings { 2 } else { 1 },
                            0,
                        );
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
            wanwu_search::resume::RPC_MESSAGE => host.feed.on_request(),
            TRAY => {
                match l as u32 {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_SELECT | NIN_KEYSELECT => {
                        host.wake(false)
                    }
                    WM_RBUTTONUP | WM_CONTEXTMENU => {
                        host.menu_active = true;
                        drop(host);
                        let command = show_tray_menu(hwnd);
                        if let Ok(mut host) = (*ptr).try_borrow_mut() {
                            host.menu_active = false;
                            match command as usize {
                                1 => host.wake(false),
                                SETTINGS => host.wake(true),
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
                KillTimer(hwnd, TICK);
                if host.tray_ok {
                    Shell_NotifyIconW(NIM_DELETE, &host.tray);
                    host.tray_ok = false;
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

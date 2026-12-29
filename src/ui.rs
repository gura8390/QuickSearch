//! Native Win32 controls keep keyboard and Windows accessibility semantics intact.
#[path = "ui_motion.rs"]
mod ui_motion;

use crate::header_accessibility;
use crate::{
    config::{AppConfig, DefaultSort, FontChoice, ThemeMode, autostart_enabled, write_autostart},
    engine::{self, ChangeImpact, Index, ScanOptions, ScanProgress},
    main_style,
    query::{self, SearchOptions, SearchRefreshScope, SearchResult, SortOrder},
    result_icons::ResultIcons,
    search_category::SearchCategory,
};
use anyhow::{Context, Result, anyhow};
use std::{
    cell::{Cell, RefCell},
    hash::{Hash, Hasher},
    io::Write,
    mem::{size_of, zeroed},
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, TryLockError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};
use quick_search::{
    ntfs::JournalCursor,
    resume::{self, DurableSnapshot},
    watch::{Change, ChangeKind},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*},
    UI::{
        Controls::*,
        HiDpi::*,
        Input::KeyboardAndMouse::{EnableWindow, GetFocus, GetKeyState, SetFocus},
        Shell::*,
        WindowsAndMessaging::*,
    },
};

const PRODUCT: &str = crate::supervisor::PRODUCT;

static EMBEDDED_KAI_FONT: &[u8] = include_bytes!("../assets/FZGWKaiS.ttf");
static EMBEDDED_FONT_LOADED: OnceLock<()> = OnceLock::new();

// 默认内嵌方正公文楷体（FZGWKaiS.ttf），确保无外部运行期字体依赖；同时支持在设置中切换微软雅黑 UI。
pub(crate) fn preferred_font_face() -> &'static str {
    const PREFERRED: &str = "方正公文楷体";
    const FALLBACK: &str = "Microsoft YaHei UI";

    unsafe extern "system" fn found_font(
        _: *const LOGFONTW,
        _: *const TEXTMETRICW,
        _: u32,
        found: LPARAM,
    ) -> i32 {
        unsafe { *(found as *mut bool) = true };
        0
    }

    unsafe {
        EMBEDDED_FONT_LOADED.get_or_init(|| {
            let mut installed = 0u32;
            AddFontMemResourceEx(
                EMBEDDED_KAI_FONT.as_ptr().cast(),
                EMBEDDED_KAI_FONT.len() as u32,
                null(),
                &mut installed,
            );
            if let Some(path) = std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(|dir| dir.join("assets/FZGWKaiS.ttf")))
            {
                AddFontResourceExW(
                    wide(&path.to_string_lossy()).as_ptr(),
                    FR_PRIVATE,
                    null_mut(),
                );
            }
        });

        let dc = GetDC(null_mut());
        if dc.is_null() {
            return FALLBACK;
        }
        let mut font = LOGFONTW {
            lfCharSet: DEFAULT_CHARSET,
            ..zeroed()
        };
        let name = wide(PREFERRED);
        font.lfFaceName[..name.len()].copy_from_slice(&name);
        let mut found = false;
        // The enumeration is synchronous and only borrows the flag until it returns.
        EnumFontFamiliesExW(
            dc,
            &font,
            Some(found_font),
            (&mut found as *mut bool) as LPARAM,
            0,
        );
        ReleaseDC(null_mut(), dc);
        if found { PREFERRED } else { FALLBACK }
    }
}

const CLASS: &str = "QuickSearch.Native.1";
const SETTINGS_CLASS: &str = "QuickSearch.Settings.1";
const ABOUT_CLASS: &str = "QuickSearch.About.1";
const EVENT: u32 = WM_APP + 1;
const TRAY: u32 = WM_APP + 2;
const CONTROL: u32 = WM_APP + 21;
const HEADER_SORT: u32 = WM_APP + 22;
const HEADER_SORT_WAKE: u32 = WM_APP + 23;
const PRESENTATION_FENCE: u32 = WM_APP + 24;
const MOTION_FOCUS: u32 = WM_APP + 25;
const PRESENTATION_RETRY: usize = 4;
const MOTION_FRAME: usize = 5;
const EVENT_RETRY: usize = 6;
const HEADER_DIAG_LIST_SUBCLASS: usize = 0x5748_4401;
const HEADER_DIAG_INPUT_SUBCLASS: usize = 0x5748_4402;
const DEBOUNCE: usize = 2;
const CHANGE_REFRESH: usize = 3;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const WHITE: u32 = 0x00ffffff;
const QUERY: u16 = 1001;
const SEARCH: u16 = 1002;
const REBUILD: u16 = 1003;
const SETTINGS: u16 = 1004;
const RESULTS: u16 = 1005;
const STATUS: u16 = 1006;
const OPEN: u16 = 1007;
const FOLDER: u16 = 1008;
const COPY: u16 = 1009;
const EXIT: u16 = 1010;
const HIDE: u16 = 1011;
const CASE: u16 = 1012;
const MATCH_PATH: u16 = 1013;
const REGEX: u16 = 1014;
const CATEGORY_ALL: u16 = 1015;
const CATEGORY_APPLICATIONS: u16 = 1017;
const CATEGORY_EXE: u16 = 1018;
const CATEGORY_FOLDERS: u16 = 1019;
const CATEGORY_OTHER: u16 = 1020;
const SORT: u16 = 1021;
const ABOUT: u16 = 1022;
const DETAIL_PANEL: u16 = 1201;
const CATEGORY_CONTROLS: [(SearchCategory, u16, &str, i32); 5] = [
    (SearchCategory::All, CATEGORY_ALL, "全部", 58),
    (
        SearchCategory::Applications,
        CATEGORY_APPLICATIONS,
        "应用程序",
        93,
    ),
    (SearchCategory::Exe, CATEGORY_EXE, "EXE", 57),
    (SearchCategory::Folders, CATEGORY_FOLDERS, "文件夹", 76),
    (SearchCategory::Other, CATEGORY_OTHER, "其他文件", 93),
];
const CATEGORY_LEFT: i32 = 20;
const CATEGORY_GAP: i32 = 0;
const SEARCH_LABEL: u16 = 1102;
const CATEGORY_LABEL: u16 = 1103;
const RESULTS_LABEL: u16 = 1104;
const KEYBOARD_HINT: u16 = 1105;
const SC_HIDE_TO_TRAY: usize = 0x1a00;
const SC_DEFAULT_SORT: usize = 0x1a10;
const MAIN_MARGIN: i32 = 20;
const SS_RIGHT: u32 = 0x0002;
const SS_CENTERIMAGE: u32 = 0x0200;
const MIN_MAIN_WIDTH: i32 = 800;
const MIN_MAIN_HEIGHT: i32 = 550;

thread_local! {
    // One latest intent and at most one wake-up; never retain a notification
    // pointer or spin while a synchronous COM/control callback borrows App.
    static PENDING_HEADER_SORT: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}
const HELP: u16 = 1016;
const MOTION_BUTTONS: [u16; ui_motion::BUTTON_COUNT] = [
    SEARCH,
    REBUILD,
    SETTINGS,
    OPEN,
    FOLDER,
    COPY,
    ABOUT,
    HELP,
    CATEGORY_ALL,
    CATEGORY_APPLICATIONS,
    CATEGORY_EXE,
    CATEGORY_FOLDERS,
    CATEGORY_OTHER,
    SORT,
];
const ROOTS: u16 = 2001;
const EXCLUDED: u16 = 2002;
const HIDDEN: u16 = 2003;
const CLOSE_TRAY: u16 = 2004;
const START_HIDDEN: u16 = 2005;
const WATCH: u16 = 2006;
const AUTOSTART: u16 = 2007;
const SAVE: u16 = 2008;
const CANCEL: u16 = 2009;
const SETTING_STATUS: u16 = 2010;
const PHONETIC: u16 = 2011;
const BACKGROUND_SECONDS: u16 = 2012;
const TRAY_SECONDS: u16 = 2013;
const DEFAULT_SORT_PRIORITY: u16 = 2014;
const DEFAULT_SORT_NATURAL: u16 = 2015;
const UI_MOTION: u16 = 2016;
const THEME_SYSTEM: u16 = 2017;
const THEME_LIGHT: u16 = 2018;
const THEME_DARK: u16 = 2019;
const FONT_KAI: u16 = 2020;
const FONT_YAHEI: u16 = 2021;
const DEFAULT_SORT_LABEL: u16 = 2115;
const THEME_LABEL: u16 = 2116;
const FONT_LABEL: u16 = 2117;
const ABOUT_TEXT: u16 = 2201;
const ABOUT_CLOSE: u16 = 2202;
// Windows ListView allocates per-item state even in owner-data mode. Feeding
// it millions of rows makes the UI stop painting and balloon memory; keep the
// displayed prefix bounded while the engine still reports the exact total.
const LIMIT: usize = 10_000;
static TRACE_FILE: OnceLock<PathBuf> = OnceLock::new();
static TRACE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static TRACE_CLOCK: OnceLock<Instant> = OnceLock::new();
static WATCH_TRACE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn category_for_control(id: u16) -> Option<SearchCategory> {
    CATEGORY_CONTROLS
        .iter()
        .find_map(|&(category, control, _, _)| (control == id).then_some(category))
}

fn copy_label(applications: bool) -> &'static str {
    if applications {
        "复制启动入口"
    } else {
        "复制完整路径"
    }
}

fn sort_label(sort: SortOrder) -> &'static str {
    match sort {
        SortOrder::Preferred => "排序：优先级",
        SortOrder::Name => "排序：名称",
        SortOrder::Path => "排序：路径",
        SortOrder::Size => "排序：大小",
        SortOrder::Modified => "排序：修改时间",
    }
}

fn clamp_rect_to_work_area(x: i32, y: i32, width: i32, height: i32) -> (i32, i32, i32, i32) {
    unsafe {
        let probe = RECT {
            left: x,
            top: y,
            right: x + width,
            bottom: y + height,
        };
        let monitor = MonitorFromRect(&probe, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..zeroed()
        };
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return (x, y, width, height);
        }
        let work = info.rcWork;
        let max_w = (work.right - work.left).max(400);
        let max_h = (work.bottom - work.top).max(300);
        let w = width.min(max_w);
        let h = height.min(max_h);
        let cx = x.clamp(work.left, (work.right - w).max(work.left));
        let cy = y.clamp(work.top, (work.bottom - h).max(work.top));
        (cx, cy, w, h)
    }
}

fn center_rect_on_owner(owner: HWND, width: i32, height: i32) -> (i32, i32, i32, i32) {
    unsafe {
        let mut owner_rect: RECT = zeroed();
        let (x, y) = if !owner.is_null() && GetWindowRect(owner, &mut owner_rect) != 0 {
            let cx = owner_rect.left + (owner_rect.right - owner_rect.left - width) / 2;
            let cy = owner_rect.top + (owner_rect.bottom - owner_rect.top - height) / 2;
            (cx, cy)
        } else {
            let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..zeroed()
            };
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                let w = info.rcWork;
                (
                    w.left + (w.right - w.left - width) / 2,
                    w.top + (w.bottom - w.top - height) / 2,
                )
            } else {
                (100, 100)
            }
        };
        clamp_rect_to_work_area(x, y, width, height)
    }
}

fn default_main_size(dpi: u32, monitor: HMONITOR) -> (i32, i32) {
    unsafe {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..zeroed()
        };
        let (width, height) = if GetMonitorInfoW(monitor, &mut info) != 0 {
            (
                info.rcWork.right - info.rcWork.left,
                info.rcWork.bottom - info.rcWork.top,
            )
        } else {
            (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
        };
        let scale = |size: i32| size * dpi as i32 / 96;
        (
            scale(1024).min(width - scale(24)),
            scale(680).min(height - scale(24)),
        )
    }
}
unsafe fn text(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize;
    let mut buf = vec![0u16; len + 1];
    let got = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..got.max(0) as usize])
}
unsafe fn set_text(hwnd: HWND, value: &str) {
    unsafe {
        SetWindowTextW(hwnd, wide(value).as_ptr());
    }
}
unsafe fn checked(hwnd: HWND) -> bool {
    unsafe { SendMessageW(hwnd, BM_GETCHECK, 0, 0) == BST_CHECKED as isize }
}
unsafe fn check(hwnd: HWND, value: bool) {
    unsafe {
        SendMessageW(
            hwnd,
            BM_SETCHECK,
            if value { BST_CHECKED } else { BST_UNCHECKED } as usize,
            0,
        );
    }
}

type SearchOutcome = Result<
    (
        SearchResult,
        SearchRefreshScope,
        Option<Arc<crate::search_category::ApplicationIndex>>,
    ),
    String,
>;

enum UiEvent {
    Icons(u64, Option<ResultIcons>),
    Progress(ScanProgress),
    Indexed(Result<(), String>, f64),
    Changed(Result<WatchUpdate, String>),
    WatchFailed(String),
    Searched(u64, u64, SearchCategory, SearchOutcome),
}
#[derive(Clone, Copy, PartialEq, Eq)]
struct IndexCounts {
    entries: u64,
    errors: u64,
}
impl IndexCounts {
    fn read(index: &Index) -> Self {
        Self {
            entries: index.stats.files + index.stats.folders,
            errors: index.stats.errors,
        }
    }
}
struct WatchUpdate {
    batch_id: u64,
    // None means the full set of affected parents could not be established.
    parents: Option<Vec<String>>,
    snapshots: Option<Box<engine::RefreshSnapshots>>,
    counts: IndexCounts,
}
struct ResultStatus {
    prefix: String,
    suffix: String,
    counts: Option<IndexCounts>,
}
struct SearchTask {
    index: Arc<RwLock<Index>>,
    revision: Arc<AtomicU64>,
    epoch: Arc<AtomicU64>,
    text: String,
    options: SearchOptions,
    category: SearchCategory,
    generation: u64,
}
fn wait_search_index<'a>(
    index: &'a RwLock<Index>,
    epoch: &AtomicU64,
    generation: u64,
    timeout: Duration,
) -> std::result::Result<Option<RwLockReadGuard<'a, Index>>, String> {
    let started = Instant::now();
    loop {
        if epoch.load(Ordering::Acquire) != generation {
            return Ok(None);
        }
        match index.try_read() {
            Ok(index) => return Ok(Some(index)),
            Err(TryLockError::Poisoned(_)) => {
                return Err("搜索索引锁已损坏，请重建索引。".into());
            }
            Err(TryLockError::WouldBlock) if started.elapsed() >= timeout => {
                return Err(
                    "索引正在校准文件变化，暂时无法完成搜索；校准完成后会自动更新结果。".into(),
                );
            }
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(20)),
        }
    }
}
#[cfg(test)]
mod background_search_tests {
    use super::*;

    #[test]
    fn busy_index_returns_readable_error_and_next_search_recovers() {
        let index = RwLock::new(Index::empty());
        let epoch = AtomicU64::new(1);
        let writer = index.write().unwrap();
        let failure = wait_search_index(&index, &epoch, 1, Duration::ZERO);
        assert!(matches!(failure, Err(error) if error.contains("校准文件变化")));
        drop(writer);
        assert!(matches!(
            wait_search_index(&index, &epoch, 1, Duration::ZERO),
            Ok(Some(_))
        ));
    }

    #[test]
    fn newer_input_cancels_search_wait_without_blocking_the_queue() {
        let index = Arc::new(RwLock::new(Index::empty()));
        let epoch = Arc::new(AtomicU64::new(1));
        let writer = index.write().unwrap();
        let worker_index = index.clone();
        let worker_epoch = epoch.clone();
        let waiting = thread::spawn(move || {
            let started = Instant::now();
            assert!(matches!(
                wait_search_index(&worker_index, &worker_epoch, 1, Duration::from_secs(2)),
                Ok(None)
            ));
            started.elapsed()
        });
        thread::sleep(Duration::from_millis(30));
        epoch.store(2, Ordering::Release);
        assert!(waiting.join().unwrap() < Duration::from_secs(1));
        drop(writer);
        assert!(matches!(
            wait_search_index(&index, &epoch, 2, Duration::ZERO),
            Ok(Some(_))
        ));
    }
}
fn spawn_search_worker(search_rx: Receiver<SearchTask>, event_tx: Sender<UiEvent>, target: usize) {
    thread::spawn(move || unsafe {
        let mut applications: Option<(Instant, Arc<crate::search_category::ApplicationIndex>)> =
            None;
        while let Ok(mut task) = search_rx.recv() {
            let mut drained = 0usize;
            while let Ok(next) = search_rx.try_recv() {
                task = next;
                drained += 1;
            }
            if task.epoch.load(Ordering::Acquire) != task.generation {
                continue;
            }
            let tracing = TRACE_FILE.get().is_some();
            if tracing {
                trace_note(
                    target as HWND,
                    "search_worker_received",
                    serde_json::json!({"generation":task.generation,"query":task.text,"category":task.category.label(),"drained_tasks":drained}),
                );
                trace_note(
                    target as HWND,
                    "search_wait_read_lock",
                    serde_json::json!({"generation":task.generation}),
                );
            }
            let read_wait = tracing.then(Instant::now);
            let mut revision = task.revision.load(Ordering::Acquire);
            let result = if task.category.applications() {
                revision = task.generation;
                let search = || -> Result<_> {
                    let index = match &applications {
                        Some((loaded, index)) if loaded.elapsed() < Duration::from_secs(30) => {
                            Arc::clone(index)
                        }
                        _ => {
                            let index = Arc::new(
                                crate::search_category::ApplicationIndex::discover()
                                    .context("无法读取 Windows 应用入口")?,
                            );
                            applications = Some((Instant::now(), Arc::clone(&index)));
                            index
                        }
                    };
                    if tracing {
                        trace_note(
                            target as HWND,
                            "search_started",
                            serde_json::json!({"generation":task.generation,"entries":index.entries().len(),"query":task.text,"category":task.category.label(),"read_wait_ms":0.0}),
                        );
                    }
                    let (result, scope) =
                        query::search_with_parent_scope(&index, &task.text, &task.options, LIMIT)?;
                    Ok((result, scope, Some(index)))
                };
                let mut search = search;
                search().map_err(|error| format!("搜索应用程序失败：{error:#}"))
            } else {
                match wait_search_index(
                    &task.index,
                    &task.epoch,
                    task.generation,
                    Duration::from_secs(2),
                ) {
                    Ok(Some(index)) => {
                        if task.epoch.load(Ordering::Acquire) != task.generation {
                            continue;
                        }
                        revision = task.revision.load(Ordering::Acquire);
                        if TRACE_FILE.get().is_some() {
                            trace_note(
                                target as HWND,
                                "search_started",
                                serde_json::json!({"generation":task.generation,"entries":index.entries().len(),"query":task.text,"category":task.category.label(),"read_wait_ms":read_wait.map(|clock|clock.elapsed().as_secs_f64()*1000.0)}),
                            );
                        }
                        query::search_with_exe_scope(
                            &index,
                            &task.text,
                            &task.options,
                            task.category.exe_scope(),
                            LIMIT,
                        )
                        .map(|(result, scope)| (result, scope, None))
                        .map_err(|e| format!("搜索失败：{e:#}"))
                    }
                    Ok(None) => continue,
                    Err(error) => Err(error),
                }
            };
            if task.epoch.load(Ordering::Acquire) != task.generation {
                continue;
            }
            if TRACE_FILE.get().is_some() {
                trace_note(
                    target as HWND,
                    "search_completed",
                    serde_json::json!({"generation":task.generation,"succeeded":result.is_ok()}),
                );
            }
            if event_tx
                .send(UiEvent::Searched(
                    task.generation,
                    revision,
                    task.category,
                    result,
                ))
                .is_err()
            {
                break;
            }
            PostMessageW(target as HWND, EVENT, 0, 0);
        }
    });
}

struct SelectionAnchor {
    entry_id: u32,
    revision: u64,
    path: PathBuf,
    applications: bool,
}

enum DisplayIndex<'a> {
    Files(RwLockReadGuard<'a, Index>),
    Applications(&'a crate::search_category::ApplicationIndex),
}

impl std::ops::Deref for DisplayIndex<'_> {
    type Target = Index;
    fn deref(&self) -> &Index {
        match self {
            Self::Files(index) => index,
            Self::Applications(index) => index,
        }
    }
}
#[derive(Clone)]
struct PendingPresentation {
    ticket: u64,
    generation: u64,
    revision: u64,
    ids: Arc<Vec<u32>>,
    status: String,
    attempts: u32,
    trace_details: Option<serde_json::Value>,
}
struct App {
    hwnd: HWND,
    settings: HWND,
    about: HWND,
    settings_autostart_initial: bool,
    config_dir: PathBuf,
    config: AppConfig,
    index: Arc<RwLock<Index>>,
    index_revision: Arc<AtomicU64>,
    displayed_revision: u64,
    category: SearchCategory,
    displayed_category: SearchCategory,
    displayed_apps: Option<Arc<crate::search_category::ApplicationIndex>>,
    ids: Arc<Vec<u32>>,
    result_accessibility: Option<crate::result_accessibility::ResultAccessibility>,
    result_icons: Option<ResultIcons>,
    icon_generation: u64,
    generation: u64,
    presentation_ticket: u64,
    pending_presentation: Option<PendingPresentation>,
    search_epoch: Arc<AtomicU64>,
    search_dirty: bool,
    change_timer_active: bool,
    result_scope: Option<(u64, SearchRefreshScope)>,
    selection: Option<SelectionAnchor>,
    sort_override: Option<SortOrder>,
    tx: Sender<UiEvent>,
    rx: Receiver<UiEvent>,
    search_tx: Sender<SearchTask>,
    app_search_tx: Option<Sender<SearchTask>>,
    cancel: Arc<AtomicBool>,
    // Unlike the build cancellation flag, this survives start_index and the
    // destruction of the search window during hibernation cleanup.
    shutdown_cancel: Arc<AtomicBool>,
    watch_interrupted: Arc<AtomicBool>,
    indexing: bool,
    had_index: bool,
    tray_ok: bool,
    taskbar_created: u32,
    font: HFONT,
    title_font: HFONT,
    settings_font: HFONT,
    font_face: &'static str,
    edit_brush: HBRUSH,
    dpi: u32,
    high_contrast: bool,
    motion: ui_motion::Motion,
    status: String,
    result_status: Option<ResultStatus>,
    deferred_index_counts: Option<IndexCounts>,
    exiting: bool,
    watcher: Option<crate::watch::Watcher>,
    remote_watcher: Option<quick_search::resume::RemoteWatcher>,
    resume_client: quick_search::resume::ResumeClient,
    resume_top_row: Option<usize>,
    hibernating: bool,
    hibernate_empty_sort: Option<SortOrder>,
    index_ready: bool,
    resume_baseline_verified: Arc<AtomicBool>,
    startup_checkpoint: Arc<Mutex<Option<StartupCheckpoint>>>,
    selection_lost: bool,
    metadata_session: Option<quick_search::metadata_broker::Session>,
    scan_thread: Option<thread::JoinHandle<()>>,
    watch_error: Option<String>,
    startup_error: Option<String>,
    // Search results may complete after a settings write fails. Keep that
    // unresolved error readable until an actual successful settings save.
    search_settings_error: Option<String>,
    change_journal: Arc<Mutex<Option<Vec<crate::watch::Change>>>>,
}

struct StartupCheckpoint {
    scope: String,
    cursors: Vec<JournalCursor>,
}

fn save_startup_receipt(
    hwnd: HWND,
    data_dir: &std::path::Path,
    options: &ScanOptions,
    cursors: &[JournalCursor],
    prepared_name_bytes: Option<u64>,
) {
    if cursors.is_empty() {
        return;
    }
    let result = resume::save_startup_receipt(data_dir, options, cursors, prepared_name_bytes);
    if TRACE_FILE.get().is_some() {
        unsafe {
            trace_note(
                hwnd,
                "startup_snapshot_receipt_saved",
                serde_json::json!({
                    "succeeded": result.is_ok(), "volumes": cursors.len(),
                    "error": result.err().map(|error| format!("{error:#}")),
                }),
            );
        }
    }
}

fn replay_startup_snapshot(
    snapshot: DurableSnapshot,
    options: &ScanOptions,
    resume_client: &resume::ResumeClient,
    cancel: &AtomicBool,
    shutdown_cancel: &AtomicBool,
) -> Result<(Index, Vec<JournalCursor>, usize, Vec<PathBuf>)> {
    anyhow::ensure!(
        resume_client.startup_monitor_ready()?,
        "实时文件监测尚未覆盖索引范围"
    );
    let rescan_roots = quick_search::ntfs::offline_rescan_roots(options, &snapshot.cursors)?;
    let report = quick_search::metadata_broker::replay_offline(&snapshot.cursors)?;
    anyhow::ensure!(!cancel.load(Ordering::Acquire), "索引恢复已取消");
    let changes: Vec<_> = report
        .changes
        .into_iter()
        .map(|change| Change {
            path: PathBuf::from(change.path),
            kind: if change.namespace {
                ChangeKind::Namespace
            } else {
                ChangeKind::Modified
            },
        })
        .collect();
    let mut index = snapshot.index;
    if !rescan_roots.is_empty() {
        let ensure_roots_present = || {
            for root in &rescan_roots {
                anyhow::ensure!(root.is_dir(), "离线枚举卷不可用：{}", root.display());
            }
            Ok::<_, anyhow::Error>(())
        };
        ensure_roots_present()?;
        let rescans: Vec<_> = rescan_roots
            .iter()
            .cloned()
            .map(|path| Change {
                path,
                kind: ChangeKind::Rescan,
            })
            .collect();
        index.refresh_changes_cancelable(&rescans, options, shutdown_cancel)?;
        ensure_roots_present()?;
        anyhow::ensure!(!cancel.load(Ordering::Acquire), "索引恢复已取消");
        // Replacing a volume leaves tombstones. At this unpublished boundary
        // IDs are unobserved, so bound their accumulation across launches.
        let live = (index.stats.files + index.stats.folders) as usize;
        if index.entries().len().saturating_sub(live) > 4096.max(live / 16) {
            index.compact();
        }
    }
    if !changes.is_empty() {
        index.refresh_changes_cancelable(&changes, options, shutdown_cancel)?;
    }
    anyhow::ensure!(index.stats.errors == 0, "离线文件变化未能完整读取");
    anyhow::ensure!(
        resume_client.startup_monitor_ready()?,
        "回放期间实时文件监测失效"
    );
    Ok((index, report.cursors, changes.len(), rescan_roots))
}

pub fn run(config_dir: PathBuf) -> Result<()> {
    unsafe {
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        path_key(&config_dir).hash(&mut hash);
        let identity = hash.finish();
        let class = format!("{CLASS}.Preview.Worker.{identity:016x}");
        let command = if std::env::args().any(|v| v == "--quit") {
            3
        } else if std::env::args().any(|v| v == "--settings") {
            2
        } else if std::env::args().any(|v| v == "--tray") {
            0
        } else {
            1
        };
        let mutex_name = wide(&format!(
            "Local\\QuickSearch.Preview.Worker.{identity:016x}"
        ));
        let mutex =
            windows_sys::Win32::System::Threading::CreateMutexW(null(), 0, mutex_name.as_ptr());
        let mutex_error = GetLastError();
        if mutex.is_null() {
            return Err(anyhow!("无法创建极搜实例锁：{mutex_error}"));
        }
        let already = mutex_error == ERROR_ALREADY_EXISTS;
        let _instance = InstanceHandle(mutex);
        if already {
            for _ in 0..100 {
                let existing = FindWindowW(wide(&class).as_ptr(), null());
                if !existing.is_null() {
                    PostMessageW(existing, CONTROL, command, 0);
                    return Ok(());
                }
                thread::sleep(std::time::Duration::from_millis(10));
            }
            return Err(anyhow!("同一配置的极搜正在启动，请稍后重试。"));
        }
        if command == 3 {
            return Ok(());
        }
        let config = AppConfig::load(&config_dir).context("无法读取极搜设置")?;
        main_style::set_active_theme(config.theme_mode);
        let endpoint = crate::supervisor::worker_endpoint().context("缺少极搜唤醒进程")?;
        let resume_client = quick_search::resume::ResumeClient::connect(endpoint, &config_dir)?;
        let _exit_signal = crate::supervisor::WorkerExitSignal::start(endpoint)?;
        let shutdown_cancel = _exit_signal.flag();
        let _accessibility_apartment = header_accessibility::AccessibilityApartment::initialize()
            .context("无法启动列标题无障碍支持")?;
        if std::env::args().any(|arg| arg == "--verify-presentation") {
            let trace_path = config_dir.join("window-trace.jsonl");
            std::fs::write(&trace_path, []).context("无法创建界面消息采样文件")?;
            engine::enable_refresh_trace(&trace_path);
            let _ = TRACE_FILE.set(trace_path);
        }
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let controls = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&controls);
        let instance = GetModuleHandleW(null());
        let icon = LoadIconW(instance, 101usize as *const u16);
        let icon = if icon.is_null() {
            LoadIconW(null_mut(), IDI_APPLICATION)
        } else {
            icon
        };
        let font_face = preferred_font_face();
        for (name, proc) in [
            (
                class.as_str(),
                Some(
                    window_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
                ),
            ),
            (SETTINGS_CLASS, Some(settings_proc)),
            (ABOUT_CLASS, Some(about_proc)),
        ] {
            let class_name = wide(name);
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: proc,
                hInstance: instance,
                hIcon: icon,
                hIconSm: icon,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: class_name.as_ptr(),
                ..zeroed()
            };
            if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(anyhow!("无法注册极搜窗口：{}", GetLastError()));
            }
        }
        let (tx, rx) = mpsc::channel();
        let (search_tx, search_rx) = mpsc::channel::<SearchTask>();
        let state = Box::new(RefCell::new(App {
            hwnd: null_mut(),
            settings: null_mut(),
            about: null_mut(),
            settings_autostart_initial: false,
            config_dir,
            config,
            index: Arc::new(RwLock::new(Index::empty())),
            index_revision: Arc::new(AtomicU64::new(0)),
            displayed_revision: 0,
            category: SearchCategory::All,
            displayed_category: SearchCategory::All,
            displayed_apps: None,
            ids: Arc::new(Vec::new()),
            result_accessibility: None,
            result_icons: None,
            icon_generation: 0,
            generation: 0,
            presentation_ticket: 0,
            pending_presentation: None,
            search_epoch: Arc::new(AtomicU64::new(0)),
            search_dirty: true,
            change_timer_active: false,
            result_scope: None,
            selection: None,
            sort_override: None,
            tx,
            rx,
            search_tx,
            app_search_tx: None,
            cancel: Arc::new(AtomicBool::new(false)),
            shutdown_cancel,
            watch_interrupted: Arc::new(AtomicBool::new(false)),
            indexing: false,
            had_index: false,
            tray_ok: false,
            taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            font: null_mut(),
            title_font: null_mut(),
            settings_font: null_mut(),
            font_face,
            edit_brush: CreateSolidBrush(WHITE),
            dpi: 96,
            high_contrast: main_style::high_contrast(),
            motion: ui_motion::Motion::default(),
            status: "正在准备文件索引…".into(),
            result_status: None,
            deferred_index_counts: None,
            exiting: false,
            watcher: None,
            remote_watcher: None,
            resume_client,
            resume_top_row: None,
            hibernating: false,
            hibernate_empty_sort: None,
            index_ready: false,
            resume_baseline_verified: Arc::new(AtomicBool::new(false)),
            startup_checkpoint: Arc::new(Mutex::new(None)),
            selection_lost: false,
            metadata_session: None,
            scan_thread: None,
            watch_error: None,
            startup_error: None,
            search_settings_error: None,
            change_journal: Arc::new(Mutex::new(None)),
        }));
        let raw = Box::into_raw(state);
        let (width, height) = default_main_size(
            GetDpiForSystem(),
            MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY),
        );
        let hwnd = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            wide(&class).as_ptr(),
            wide(PRODUCT).as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            width,
            height,
            null_mut(),
            null_mut(),
            instance,
            raw.cast(),
        );
        if hwnd.is_null() {
            let code = GetLastError();
            let created = (*raw).borrow().hwnd;
            if !created.is_null() && IsWindow(created) != 0 {
                DestroyWindow(created);
            }
            let state = Box::from_raw(raw).into_inner();
            let message = state
                .startup_error
                .clone()
                .unwrap_or_else(|| format!("无法创建极搜窗口：{code}"));
            DeleteObject(state.font);
            DeleteObject(state.title_font);
            DeleteObject(state.settings_font);
            DeleteObject(state.edit_brush);
            drop(state);
            return Err(anyhow!(message));
        }
        spawn_search_worker(search_rx, (*raw).borrow().tx.clone(), hwnd as usize);
        (*raw).borrow_mut().restore_session();
        crate::supervisor::notify_host(crate::supervisor::REGISTER, hwnd as isize);
        SetTimer(hwnd, 32, 1000, None);
        (*raw).borrow_mut().start_index(true);
        let show = {
            let state = (*raw).borrow();
            std::env::args().any(|v| v == "--show")
                || (!state.config.start_hidden && command != 0)
                || !state.tray_ok
        };
        if show {
            let maximized = crate::supervisor::read_session(&(*raw).borrow().config_dir)
                .is_some_and(|session| session.maximized);
            ShowWindow(
                hwnd,
                if maximized {
                    SW_SHOWMAXIMIZED
                } else {
                    SW_SHOWNORMAL
                },
            );
            UpdateWindow(hwnd);
            SetFocus(GetDlgItem(hwnd, QUERY as i32));
            let mut state = (*raw).borrow_mut();
            state.reveal_motion();
            state.update_motion_focus();
            if state.category.applications() {
                state.queue_search();
            }
        }
        if command == 2 {
            (*raw).borrow_mut().show_settings();
        }
        let mut message: MSG = zeroed();
        let mut failure = None;
        loop {
            if let Some(column) = take_pending_header_sort(hwnd) {
                if let Ok(mut app) = (*raw).try_borrow_mut() {
                    app.sort_by_column(column);
                } else {
                    defer_header_sort(hwnd, column);
                }
            }
            let got = GetMessageW(&mut message, null_mut(), 0, 0);
            if got == 0 {
                break;
            }
            if got < 0 {
                failure = Some(anyhow!("窗口消息读取失败：{}", GetLastError()));
                break;
            }
            if TRACE_FILE.get().is_some()
                && matches!(
                    message.message,
                    WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
                )
            {
                trace_note(
                    message.hwnd,
                    "message_loop_keyboard",
                    serde_json::json!({"message":message.message,"virtual_key":message.wParam,"key_lparam":message.lParam,"focus_hwnd":GetFocus() as usize,"root_hwnd":GetAncestor(message.hwnd,GA_ROOT) as usize,"control_id":GetDlgCtrlID(message.hwnd),"ctrl_down":GetKeyState(0x11)<0,"shift_down":GetKeyState(0x10)<0,"alt_down":GetKeyState(0x12)<0}),
                );
            }
            let mut app = (*raw).borrow_mut();
            let root = GetAncestor(message.hwnd, GA_ROOT);
            if root == hwnd && message.message == WM_SYSKEYDOWN && GetKeyState(0x12) < 0 {
                let action = match message.wParam {
                    0x53 => Some(SEARCH),
                    0x52 => Some(REBUILD),
                    0x4f => Some(SETTINGS),
                    0x41 => Some(OPEN),
                    0x44 => Some(FOLDER),
                    0x59 => Some(COPY),
                    0x58 => Some(EXIT),
                    0x43 => Some(CASE),
                    0x50 => Some(MATCH_PATH),
                    0x45 => Some(REGEX),
                    _ => None,
                };
                if let Some(id) = action {
                    if matches!(id, CASE | MATCH_PATH | REGEX) {
                        // Deliver BN_CLICKED after dropping the window-state borrow.
                        PostMessageW(GetDlgItem(hwnd, id as i32), BM_CLICK, 0, 0);
                    } else {
                        app.act(id);
                    }
                    continue;
                }
                if message.wParam == 0x46 {
                    SetFocus(GetDlgItem(hwnd, QUERY as i32));
                    continue;
                }
            }
            if message.message == WM_KEYDOWN
                && (root == hwnd || root == app.settings || root == app.about)
            {
                if root == app.settings && message.wParam as u32 == 0x1B {
                    app.close_settings();
                    continue;
                }
                if root == app.about && message.wParam as u32 == 0x1B {
                    app.close_about();
                    continue;
                }
                if root == hwnd {
                    let ctrl = GetKeyState(0x11) < 0;
                    let key = message.wParam as u32;
                    if ctrl && key == 0x51 {
                        app.act(EXIT);
                        continue;
                    }
                    if ctrl && (0x31..=0x34).contains(&key) {
                        app.sort_by_column((key - 0x31) as usize);
                        continue;
                    }
                    if matches!(key, 0x0D | 0x20) {
                        let list = GetDlgItem(hwnd, RESULTS as i32);
                        let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
                        if !header.is_null() && GetFocus() == header {
                            let column = SendMessageW(header, HDM_GETFOCUSEDITEM, 0, 0);
                            if (0..4).contains(&column) {
                                app.sort_by_column(column as usize);
                            } else {
                                app.notice(
                                    "请先使用左右方向键选择一个列标题，再按回车或空格排序。".into(),
                                );
                            }
                            continue;
                        }
                    }
                    match message.wParam as u32 {
                        0x46 if ctrl => {
                            SetFocus(GetDlgItem(hwnd, QUERY as i32));
                            SendMessageW(GetDlgItem(hwnd, QUERY as i32), EM_SETSEL, 0, -1);
                            continue;
                        }
                        0xBC if ctrl => {
                            app.show_settings();
                            continue;
                        }
                        0x43 if ctrl && GetFocus() == GetDlgItem(hwnd, RESULTS as i32) => {
                            app.act(COPY);
                            continue;
                        }
                        0x74 => {
                            app.start_index(false);
                            continue;
                        }
                        0x70 => {
                            app.act(HELP);
                            continue;
                        }
                        0x0D if GetFocus() == GetDlgItem(hwnd, QUERY as i32) => {
                            app.queue_search();
                            continue;
                        }
                        0x0D if GetFocus() == GetDlgItem(hwnd, RESULTS as i32) => {
                            app.act(OPEN);
                            continue;
                        }
                        _ => {}
                    }
                }
            }
            let settings = app.settings;
            let about = app.about;
            drop(app);
            if !about.is_null() && IsDialogMessageW(about, &message) != 0 {
                continue;
            }
            if !settings.is_null() && IsDialogMessageW(settings, &message) != 0 {
                continue;
            }
            if IsDialogMessageW(hwnd, &message) == 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        {
            let mut state = (*raw).borrow_mut();
            state.cancel.store(true, Ordering::Release);
            let was_hibernating = state.hibernating;
            crate::supervisor::exit_trace(&state.config_dir, "worker_stop_notifications_begin");
            let applied_seq = if let Some(remote) = state.remote_watcher.take() {
                match remote.stop() {
                    Ok(seq) => Some(seq),
                    Err(_) if state.shutdown_cancel.load(Ordering::Acquire) => None,
                    Err(e) => {
                        failure = Some(e.context("无法确认文件变化处理边界"));
                        None
                    }
                }
            } else {
                None
            };
            crate::supervisor::exit_trace(&state.config_dir, "worker_stop_notifications_end");
            state.watcher.take();
            crate::supervisor::exit_trace(&state.config_dir, "worker_join_scan_begin");
            if let Some(worker) = state.scan_thread.take() {
                let _ = worker.join();
            }
            crate::supervisor::exit_trace(&state.config_dir, "worker_join_scan_end");
            if state.shutdown_cancel.load(Ordering::Acquire) {
                state.hibernating = false;
            }
            // A cancelled subtree refresh may have already invalidated its
            // old rows. Keep the previous atomic disk snapshot and its journal
            // receipt so the next startup validates/replays that complete copy.
            let save_snapshot = state.had_index
                && !state.watch_interrupted.load(Ordering::Acquire)
                && !(was_hibernating && state.shutdown_cancel.load(Ordering::Acquire));
            let options = state.scan_options();
            let scope = resume::scope_key(&options).ok();
            let startup_cursors = state
                .startup_checkpoint
                .lock()
                .ok()
                .and_then(|checkpoint| {
                    let checkpoint = checkpoint.as_ref()?;
                    // Settings can change before this worker stops. A saved
                    // index can only be rebound to its published scope.
                    (scope.as_ref() == Some(&checkpoint.scope)).then(|| checkpoint.cursors.clone())
                })
                .unwrap_or_default();
            let mut name_order_saved = false;
            let prepared_name_bytes =
                if save_snapshot && (state.hibernating || !startup_cursors.is_empty()) {
                    // A finishing query can still hold a read lock. In that case
                    // keep the normal shutdown snapshot instead of waiting for it.
                    state
                        .index
                        .try_write()
                        .ok()
                        .and_then(|mut index| index.prepare_hibernation().ok())
                } else {
                    None
                };
            if save_snapshot
                && !(was_hibernating && state.shutdown_cancel.load(Ordering::Acquire))
                && let Ok(index) = state.index.read()
            {
                crate::supervisor::exit_trace(&state.config_dir, "worker_save_snapshot_begin");
                match index.save_with_checksum(&state.config_dir.join("index.db")) {
                    Ok(checksum)
                        if state.index_ready
                            && state.watch_error.is_none()
                            && index.stats.errors == 0 =>
                    {
                        if state.hibernating && !state.shutdown_cancel.load(Ordering::Acquire) {
                            name_order_saved = applied_seq.is_some()
                                && failure.is_none()
                                && prepared_name_bytes.is_some()
                                && state.hibernate_empty_sort.is_some_and(|sort| {
                                    resume::save_wake_name_order(
                                        &state.config_dir,
                                        &index,
                                        checksum,
                                        sort,
                                    )
                                    .unwrap_or(false)
                                });
                            if !name_order_saved {
                                resume::discard_wake_name_order(&state.config_dir);
                            }
                        }
                        // If Exit arrived during an already-started atomic
                        // save, the completed database still needs its matching
                        // durable receipt. Only the live-host wake commit stops.
                        save_startup_receipt(
                            hwnd,
                            &state.config_dir,
                            &options,
                            &startup_cursors,
                            prepared_name_bytes,
                        );
                    }
                    Ok(_) => {}
                    Err(e) => failure = Some(e.context("退出时无法保存索引")),
                }
                crate::supervisor::exit_trace(&state.config_dir, "worker_save_snapshot_end");
                if let Err(e) = crate::index_diagnostics::save_snapshot(
                    &state.config_dir,
                    &index,
                    "gui-exit",
                    &[],
                    None,
                ) && failure.is_none()
                {
                    failure = Some(e.context("退出时无法保存索引诊断"));
                }
            }
            if state.hibernating
                && !state.shutdown_cancel.load(Ordering::Acquire)
                && failure.is_none()
                && state.index_ready
                && state.watch_error.is_none()
                && let Some(seq) = applied_seq
                && let Err(e) = state.resume_client.commit_snapshot(
                    seq,
                    serde_json::to_value(
                        crate::supervisor::read_session(&state.config_dir).unwrap_or_default(),
                    )
                    .unwrap_or_default(),
                    state.resume_baseline_verified.load(Ordering::Acquire),
                    prepared_name_bytes,
                    name_order_saved,
                )
            {
                failure = Some(e.context("无法确认可安全恢复的休眠快照"));
            }
            state.exiting = true;
        }
        if IsWindow(hwnd) != 0 {
            DestroyWindow(hwnd);
        }
        let state = Box::from_raw(raw).into_inner();
        let exit_dir = state.config_dir.clone();
        DeleteObject(state.font);
        DeleteObject(state.title_font);
        DeleteObject(state.settings_font);
        DeleteObject(state.edit_brush);
        crate::supervisor::exit_trace(&exit_dir, "worker_drop_begin");
        drop(state);
        crate::supervisor::exit_trace(&exit_dir, "worker_drop_end");
        if let Some(e) = failure {
            return Err(e);
        }
    }
    Ok(())
}

impl App {
    unsafe fn child(&self, parent: HWND, class: &str, label: &str, style: u32, id: u16) -> HWND {
        unsafe {
            let hwnd = CreateWindowExW(
                if class == "EDIT" && id != QUERY {
                    WS_EX_CLIENTEDGE
                } else {
                    0
                },
                wide(class).as_ptr(),
                wide(label).as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                0,
                0,
                10,
                10,
                parent,
                id as usize as HMENU,
                GetModuleHandleW(null()),
                null(),
            );
            let font = if parent == self.settings || parent == self.about {
                self.settings_font
            } else {
                self.font
            };
            SendMessageW(hwnd, WM_SETFONT, font as usize, 1);
            hwnd
        }
    }
    fn active_font_face(&self) -> &'static str {
        match self.config.font_choice {
            FontChoice::FzGwKai => self.font_face,
            FontChoice::MicrosoftYaHei => "Microsoft YaHei UI",
        }
    }
    unsafe fn fonts(&mut self) {
        unsafe {
            let face = self.active_font_face();
            let kai_bump = if face == "方正公文楷体" { 1 } else { 0 };
            let make = |face: &str, height: i32, weight: i32| {
                CreateFontW(
                    -self.scale(height),
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET as u32,
                    OUT_DEFAULT_PRECIS as u32,
                    CLIP_DEFAULT_PRECIS as u32,
                    CLEARTYPE_QUALITY as u32,
                    DEFAULT_PITCH as u32,
                    wide(face).as_ptr(),
                )
            };
            let font = make(face, 16 + kai_bump, 400);
            let title = make(face, 19 + kai_bump, 600);
            let settings = make(face, 17 + kai_bump, 400);
            EnumChildWindows(self.hwnd, Some(font_child), font as isize);
            SendMessageW(
                GetDlgItem(self.hwnd, RESULTS_LABEL as i32),
                WM_SETFONT,
                title as usize,
                1,
            );
            if !self.settings.is_null() {
                EnumChildWindows(self.settings, Some(font_child), settings as isize);
            }
            if !self.about.is_null() {
                EnumChildWindows(self.about, Some(font_child), settings as isize);
            }
            DeleteObject(std::mem::replace(&mut self.font, font));
            DeleteObject(std::mem::replace(&mut self.title_font, title));
            DeleteObject(std::mem::replace(&mut self.settings_font, settings));
        }
    }

    fn scale(&self, value: i32) -> i32 {
        value * self.dpi as i32 / 96
    }

    fn load_result_icons(&mut self) {
        self.icon_generation = self.icon_generation.wrapping_add(1);
        let generation = self.icon_generation;
        let dpi = self.dpi;
        let hwnd = self.hwnd as usize;
        let tx = self.tx.clone();
        let _ = thread::Builder::new()
            .name("result-icons".into())
            .spawn(move || {
                let icons = ResultIcons::new(dpi);
                if tx.send(UiEvent::Icons(generation, icons)).is_ok() {
                    unsafe { PostMessageW(hwnd as HWND, EVENT, 0, 0) };
                }
            });
    }

    unsafe fn create_controls(&mut self) -> Result<()> {
        unsafe {
            self.dpi = GetDpiForWindow(self.hwnd).max(96);
            self.refresh_motion_preference();
            self.fonts();
            main_style::apply_window_chrome(self.hwnd, self.high_contrast);
            self.child(self.hwnd, "STATIC", "搜索文件或目录", 0, SEARCH_LABEL);
            self.child(
                self.hwnd,
                "EDIT",
                "",
                WS_TABSTOP | ES_AUTOHSCROLL as u32,
                QUERY,
            );
            SendMessageW(
                GetDlgItem(self.hwnd, QUERY as i32),
                EM_SETCUEBANNER,
                0,
                wide("输入文件名、小鹤双拼、首字母或搜索表达式").as_ptr() as isize,
            );
            self.child(self.hwnd, "STATIC", "搜索分类", 0, CATEGORY_LABEL);
            for (_, id, label, _) in CATEGORY_CONTROLS {
                let group = if id == CATEGORY_ALL {
                    WS_GROUP | WS_TABSTOP
                } else {
                    0
                };
                let button = self.child(
                    self.hwnd,
                    "BUTTON",
                    label,
                    group | BS_AUTORADIOBUTTON as u32 | BS_PUSHLIKE as u32,
                    id,
                );
                if button.is_null() {
                    return Err(anyhow!("无法创建“{label}”分类控件"));
                }
            }
            self.select_category(self.category, false);
            self.child(
                self.hwnd,
                "BUTTON",
                "搜索",
                WS_GROUP | WS_TABSTOP | BS_PUSHBUTTON as u32,
                SEARCH,
            );
            self.child(
                self.hwnd,
                "BUTTON",
                "重建索引",
                WS_TABSTOP | BS_PUSHBUTTON as u32,
                REBUILD,
            );
            self.child(
                self.hwnd,
                "BUTTON",
                "设置",
                WS_TABSTOP | BS_PUSHBUTTON as u32,
                SETTINGS,
            );
            self.child(
                self.hwnd,
                "BUTTON",
                sort_label(self.default_sort()),
                WS_TABSTOP | BS_PUSHBUTTON as u32,
                SORT,
            );
            for (id, label, value) in [
                (CASE, "区分大小写", self.config.case_sensitive),
                (MATCH_PATH, "匹配完整路径", self.config.match_path),
                (REGEX, "正则表达式", self.config.regex),
            ] {
                check(
                    self.child(
                        self.hwnd,
                        "BUTTON",
                        label,
                        WS_TABSTOP | BS_AUTOCHECKBOX as u32,
                        id,
                    ),
                    value,
                );
            }
            self.child(
                self.hwnd,
                "BUTTON",
                "快捷键",
                WS_TABSTOP | BS_PUSHBUTTON as u32,
                HELP,
            );
            let heading = self.child(self.hwnd, "STATIC", "搜索结果", 0, RESULTS_LABEL);
            SendMessageW(heading, WM_SETFONT, self.title_font as usize, 1);
            let list = self.child(
                self.hwnd,
                "SysListView32",
                "搜索结果",
                WS_TABSTOP
                    | WS_BORDER
                    | LVS_REPORT
                    | LVS_OWNERDATA
                    | LVS_SINGLESEL
                    | LVS_SHOWSELALWAYS
                    | LVS_SHAREIMAGELISTS,
                RESULTS,
            );
            SendMessageW(
                list,
                LVM_SETEXTENDEDLISTVIEWSTYLE,
                0,
                (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_GRIDLINES) as isize,
            );
            self.result_colors(list);
            let [location, details] =
                header_accessibility::column_labels(self.category.applications());
            for (i, label) in ["名称", location, details, "修改时间（UTC）"]
                .into_iter()
                .enumerate()
            {
                let mut label = wide(label);
                let column = LVCOLUMNW {
                    mask: LVCF_TEXT | LVCF_WIDTH | LVCF_SUBITEM,
                    cx: 180,
                    pszText: label.as_mut_ptr(),
                    iSubItem: i as i32,
                    ..zeroed()
                };
                SendMessageW(
                    list,
                    LVM_INSERTCOLUMNW,
                    i,
                    (&column as *const LVCOLUMNW) as isize,
                );
            }
            let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
            header_accessibility::install(header, self.hwnd, HEADER_SORT)
                .context("无法建立列标题的可操作无障碍入口")?;
            self.result_accessibility = Some(crate::result_accessibility::install(
                list,
                self.index.clone(),
                self.index_revision.clone(),
            )?);
            self.update_sort_presentation(self.effective_sort())
                .context("无法初始化列标题的排序状态")?;
            if TRACE_FILE.get().is_some() {
                let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
                let list_installed = SetWindowSubclass(
                    list,
                    Some(header_diag_list_subclass),
                    HEADER_DIAG_LIST_SUBCLASS,
                    self.hwnd as usize,
                ) != 0;
                let header_installed = !header.is_null()
                    && SetWindowSubclass(
                        header,
                        Some(header_diag_input_subclass),
                        HEADER_DIAG_INPUT_SUBCLASS,
                        self.hwnd as usize,
                    ) != 0;
                trace_note(
                    self.hwnd,
                    "header_diagnostic_subclasses",
                    serde_json::json!({"list_hwnd":list as usize,"header_hwnd":header as usize,"header_parent_hwnd":GetParent(header) as usize,"header_control_id":GetDlgCtrlID(header),"list_installed":list_installed,"header_installed":header_installed}),
                );
            }
            // 详情面板是自绘 STATIC，会覆盖其矩形并在选中项变化时重绘。
            // 它必须位于操作按钮之下，并参与兄弟窗口裁剪，否则重绘会盖住
            // “打开 / 打开所在目录 / 复制完整路径”，直到鼠标悬停按钮才恢复。
            self.child(
                self.hwnd,
                "STATIC",
                "",
                0x000D | WS_CLIPSIBLINGS,
                DETAIL_PANEL,
            );
            for (id, label) in [
                (OPEN, "打开"),
                (FOLDER, "打开所在目录"),
                (COPY, copy_label(self.category.applications())),
                (ABOUT, "关于"),
            ] {
                self.child(
                    self.hwnd,
                    "BUTTON",
                    label,
                    WS_TABSTOP | WS_CLIPSIBLINGS | BS_PUSHBUTTON as u32,
                    id,
                );
            }
            self.child(self.hwnd, "STATIC", &self.status, SS_CENTERIMAGE, STATUS);
            self.child(self.hwnd, "STATIC", "Ctrl+F 搜索", SS_RIGHT, KEYBOARD_HINT);
            let system_menu = GetSystemMenu(self.hwnd, 0);
            AppendMenuW(system_menu, MF_SEPARATOR, 0, null());
            AppendMenuW(
                system_menu,
                MF_STRING,
                SC_DEFAULT_SORT,
                wide("恢复默认排序(&R)").as_ptr(),
            );
            AppendMenuW(
                system_menu,
                MF_STRING,
                SC_HIDE_TO_TRAY,
                wide("隐藏到托盘(&H)").as_ptr(),
            );
            self.load_result_icons();
            self.add_tray();
            self.layout();
            if std::env::args().any(|arg| arg == "--verify-presentation")
                && let Err(error) = self.verify_presentation()
            {
                self.notice(format!("界面采样失败：{error:#}"));
            }
        }
        Ok(())
    }

    unsafe fn update_sort_presentation(&self, sort: SortOrder) -> Result<()> {
        unsafe {
            let column = (sort != SortOrder::Preferred).then(|| Self::sort_column(sort));
            let list = GetDlgItem(self.hwnd, RESULTS as i32);
            let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
            if header.is_null() {
                return Err(anyhow!("搜索结果的列标题不可用"));
            }
            for item in 0..4 {
                let mut value = HDITEMW {
                    mask: HDI_FORMAT,
                    ..zeroed()
                };
                if SendMessageW(
                    header,
                    HDM_GETITEMW,
                    item,
                    (&mut value as *mut HDITEMW) as isize,
                ) == 0
                {
                    return Err(anyhow!("无法读取列标题{item}的排序状态"));
                }
                value.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
                if Some(item) == column {
                    value.fmt |= HDF_SORTUP;
                }
                if SendMessageW(
                    header,
                    HDM_SETITEMW,
                    item,
                    (&value as *const HDITEMW) as isize,
                ) == 0
                {
                    return Err(anyhow!("无法更新列标题{item}的排序状态"));
                }
            }
            header_accessibility::set_sort_column(header, column)
        }
    }

    unsafe fn update_category_labels(&self, applications: bool) -> Result<()> {
        unsafe {
            let list = GetDlgItem(self.hwnd, RESULTS as i32);
            for (offset, label) in header_accessibility::column_labels(applications)
                .into_iter()
                .enumerate()
            {
                let mut text = wide(label);
                let column = LVCOLUMNW {
                    mask: LVCF_TEXT,
                    pszText: text.as_mut_ptr(),
                    ..zeroed()
                };
                if SendMessageW(
                    list,
                    LVM_SETCOLUMNW,
                    offset + 1,
                    (&column as *const LVCOLUMNW) as isize,
                ) == 0
                {
                    return Err(anyhow!("无法更新“{label}”列标题"));
                }
            }
            set_text(GetDlgItem(self.hwnd, COPY as i32), copy_label(applications));
            let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
            header_accessibility::notify_column_labels_changed(header);
        }
        Ok(())
    }

    fn default_sort(&self) -> SortOrder {
        match self.config.default_sort {
            DefaultSort::Priority => SortOrder::Preferred,
            DefaultSort::Natural => SortOrder::Name,
        }
    }

    fn effective_sort(&self) -> SortOrder {
        self.sort_override.unwrap_or_else(|| self.default_sort())
    }

    fn sort_column(sort: SortOrder) -> usize {
        match sort {
            SortOrder::Name | SortOrder::Preferred => 0,
            SortOrder::Path => 1,
            SortOrder::Size => 2,
            SortOrder::Modified => 3,
        }
    }

    unsafe fn sort_by_column(&mut self, column: usize) {
        let sort = match column {
            0 => SortOrder::Name,
            1 => SortOrder::Path,
            2 => SortOrder::Size,
            3 => SortOrder::Modified,
            _ => return,
        };
        unsafe { self.apply_sort(Some(sort)) };
    }

    unsafe fn apply_sort(&mut self, sort_override: Option<SortOrder>) {
        unsafe {
            if self.exiting || IsWindow(self.hwnd) == 0 {
                return;
            }
            if windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(self.hwnd) == 0 {
                self.notice("请先关闭当前弹窗，再更改结果排序。".into());
                return;
            }
            let sort = sort_override.unwrap_or_else(|| self.default_sort());
            let column = Self::sort_column(sort);
            if let Err(error) = self.update_sort_presentation(sort) {
                let previous = self.effective_sort();
                let restoration = self.update_sort_presentation(previous);
                let detail = restoration
                    .err()
                    .map(|restore| format!("；原排序状态也无法恢复，请重新启动：{restore:#}"))
                    .unwrap_or_default();
                self.notice(format!("无法更改列排序：{error:#}{detail}"));
                return;
            }
            self.sort_override = sort_override;
            set_text(GetDlgItem(self.hwnd, SORT as i32), sort_label(sort));
            trace_note(
                self.hwnd,
                "sort_intent_applied",
                serde_json::json!({"column":column,"order":sort,"follow_default":sort_override.is_none()}),
            );
            self.queue_search();
        }
    }
    unsafe fn verify_presentation(&self) -> Result<()> {
        unsafe {
            let mut samples = Vec::new();
            for id in [QUERY, RESULTS, STATUS, RESULTS_LABEL] {
                let control = GetDlgItem(self.hwnd, id as i32);
                let font = SendMessageW(control, WM_GETFONT, 0, 0) as HFONT;
                if font.is_null() {
                    return Err(anyhow!("控件{id}没有返回实际字体句柄"));
                }
                let mut logical: LOGFONTW = zeroed();
                if GetObjectW(
                    font,
                    size_of::<LOGFONTW>() as i32,
                    (&mut logical as *mut LOGFONTW).cast(),
                ) == 0
                {
                    return Err(anyhow!("无法读取控件{id}的逻辑字体"));
                }
                let dc = GetDC(control);
                if dc.is_null() {
                    return Err(anyhow!("无法取得控件{id}的绘图上下文"));
                }
                let previous = SelectObject(dc, font);
                let mut face = [0u16; 128];
                let length = if previous.is_null() || previous as isize == -1 {
                    0
                } else {
                    GetTextFaceW(dc, face.len() as i32, face.as_mut_ptr())
                };
                if !previous.is_null() && previous as isize != -1 {
                    SelectObject(dc, previous);
                }
                ReleaseDC(control, dc);
                if length <= 0 {
                    return Err(anyhow!("无法采样控件{id}实际选入的字体"));
                }
                let actual = String::from_utf16_lossy(
                    &face[..face.iter().position(|&v| v == 0).unwrap_or(face.len())],
                );
                let requested = String::from_utf16_lossy(
                    &logical.lfFaceName[..logical
                        .lfFaceName
                        .iter()
                        .position(|&v| v == 0)
                        .unwrap_or(logical.lfFaceName.len())],
                );
                samples.push(serde_json::json!({"control_id":id,"actual_font":actual,"requested_font":requested,"logical_height":logical.lfHeight,"weight":logical.lfWeight,"charset":logical.lfCharSet,"font_handle":font as usize}));
            }
            let report = serde_json::json!({"method":"Same-process WM_GETFONT, GetObjectW(LOGFONTW), SelectObject and GetTextFaceW","process_id":std::process::id(),"actual_font":samples[0]["actual_font"],"dpi":GetDpiForWindow(self.hwnd),"samples":samples});
            std::fs::write(
                self.config_dir.join("presentation.json"),
                serde_json::to_vec_pretty(&report)?,
            )
            .context("无法保存界面字体采样")?;
            Ok(())
        }
    }
    unsafe fn layout(&self) {
        unsafe {
            let mut client: RECT = zeroed();
            GetClientRect(self.hwnd, &mut client);
            if client.right <= self.scale(500) || client.bottom <= self.scale(300) {
                return;
            }
            let p = |value| self.scale(value);
            let width = client.right;
            let height = client.bottom;
            let margin = p(MAIN_MARGIN);
            let move_to = |id: u16, x, y, w: i32, h: i32| {
                MoveWindow(GetDlgItem(self.hwnd, id as i32), x, y, w, h, 0);
            };

            // 澄明预览版布局：顶部搜索行、分类/选项行、摘要/工具行，
            // 下方左侧结果列表、右侧选中项详情与操作。
            for id in [SEARCH_LABEL, CATEGORY_LABEL, RESULTS_LABEL, KEYBOARD_HINT] {
                ShowWindow(GetDlgItem(self.hwnd, id as i32), SW_HIDE);
            }
            let search_width = p(88);
            let query_width = width - 2 * margin - p(8) - search_width;
            move_to(
                QUERY,
                margin + p(4),
                p(26),
                query_width - p(8),
                p(28),
            );
            move_to(SEARCH, width - margin - search_width, p(16), search_width, p(42));

            let mut category_left = margin;
            for (_, id, _, category_width) in CATEGORY_CONTROLS {
                let category_width = p(category_width);
                move_to(id, category_left, p(70), category_width, p(32));
                category_left += category_width + p(CATEGORY_GAP);
            }
            let checks = [(CASE, 110), (MATCH_PATH, 124), (REGEX, 112)];
            let checks_width = checks.iter().map(|(_, w)| p(*w)).sum::<i32>() + p(12);
            let mut check_left = (width - margin - checks_width).max(category_left + p(8));
            for (id, check_width) in checks {
                move_to(id, check_left, p(72), p(check_width), p(28));
                check_left += p(check_width) + p(6);
            }

            let tools = [(SORT, 128), (REBUILD, 80), (HELP, 70), (SETTINGS, 56), (ABOUT, 56)];
            let tools_width = tools.iter().map(|(_, w)| p(*w)).sum::<i32>() + p(6) * 4;
            let mut tool_left = width - margin - tools_width;
            let status_width = (tool_left - margin - p(12)).max(p(120));
            move_to(STATUS, margin, p(111), status_width, p(32));
            for (id, tool_width) in tools {
                move_to(id, tool_left, p(111), p(tool_width), p(32));
                tool_left += p(tool_width) + p(6);
            }

            let split_top = p(158);
            let split_bottom = (height - p(16)).max(split_top + p(120));
            let split_height = split_bottom - split_top;
            let gap = p(10);
            let detail_width = p(290).min(((width - 2 * margin - gap) * 36 / 100).max(p(210)));
            let list_width = (width - 2 * margin - gap - detail_width).max(p(200));
            let detail_left = width - margin - detail_width;
            move_to(RESULTS, margin, split_top, list_width, split_height);
            move_to(DETAIL_PANEL, detail_left, split_top, detail_width, split_height);
            move_to(
                OPEN,
                detail_left + p(14),
                split_bottom - p(14) - p(34) * 3 - p(8) * 2,
                detail_width - p(28),
                p(34),
            );
            move_to(
                FOLDER,
                detail_left + p(14),
                split_bottom - p(14) - p(34) * 2 - p(8),
                detail_width - p(28),
                p(34),
            );
            move_to(
                COPY,
                detail_left + p(14),
                split_bottom - p(14) - p(34),
                detail_width - p(28),
                p(34),
            );
            for id in [OPEN, FOLDER, COPY] {
                SetWindowPos(
                    GetDlgItem(self.hwnd, id as i32),
                    HWND_TOP,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            let list = GetDlgItem(self.hwnd, RESULTS as i32);
            let available = list_width - p(20);
            let name = available * 29 / 100;
            let size = p(96).max(available * 14 / 100);
            let modified = p(181).max(available * 24 / 100);
            for (column, column_width) in [name, available - name - size - modified, size, modified]
                .into_iter()
                .enumerate()
            {
                SendMessageW(list, LVM_SETCOLUMNWIDTH, column, column_width as isize);
            }
            // Painting the owner-data list inline can reenter WM_NOTIFY while
            // this layout holds App. Invalidate all children for the next turn.
            RedrawWindow(
                self.hwnd,
                null(),
                null_mut(),
                RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN,
            );
        }
    }

    unsafe fn result_colors(&self, list: HWND) {
        unsafe {
            let (background, foreground) = if self.high_contrast {
                SetWindowTheme(list, null(), null());
                (GetSysColor(COLOR_WINDOW), GetSysColor(COLOR_WINDOWTEXT))
            } else {
                let p = main_style::palette();
                let theme = if p.dark { "DarkMode_Explorer" } else { "Explorer" };
                SetWindowTheme(list, wide(theme).as_ptr(), null());
                (p.bg_surface, p.text_primary)
            };
            SendMessageW(list, LVM_SETBKCOLOR, 0, background as isize);
            SendMessageW(list, LVM_SETTEXTBKCOLOR, 0, background as isize);
            SendMessageW(list, LVM_SETTEXTCOLOR, 0, foreground as isize);
        }
    }

    fn query_frame(&self, width: i32) -> RECT {
        RECT {
            left: self.scale(MAIN_MARGIN),
            top: self.scale(16),
            right: width - self.scale(MAIN_MARGIN + 8 + 88),
            bottom: self.scale(58),
        }
    }

    fn motion_enabled(&self) -> bool {
        self.config.ui_motion && self.motion.system_enabled && !self.high_contrast
    }

    fn motion_can_run(&self) -> bool {
        self.motion_enabled()
            && !self.exiting
            && self.settings.is_null()
            && self.about.is_null()
            && unsafe { self.can_search() && GetForegroundWindow() == self.hwnd }
    }

    fn refresh_motion_preference(&mut self) {
        self.motion.system_enabled = main_style::system_motion_enabled();
        let enabled = self.motion_enabled();
        if !enabled {
            self.cancel_motion("policy");
        }
        if TRACE_FILE.get().is_some() {
            unsafe {
                trace_note(
                    self.hwnd,
                    "motion_policy",
                    serde_json::json!({
                        "enabled":enabled,
                        "app_enabled":self.config.ui_motion,
                        "system_enabled":self.motion.system_enabled,
                        "high_contrast":self.high_contrast,
                    }),
                );
            }
        }
    }

    fn begin_motion(
        &mut self,
        track: &str,
        duration_ms: u32,
        metadata: impl FnOnce() -> serde_json::Value,
    ) -> bool {
        if !self.motion.timer_running {
            if unsafe { SetTimer(self.hwnd, MOTION_FRAME, ui_motion::FRAME_MS, None) } == 0 {
                self.motion.clear();
                return false;
            }
            self.motion.timer_running = true;
            self.motion.frames = 0;
            self.motion.invalidations = 0;
            self.motion.paints = 0;
        }
        if TRACE_FILE.get().is_some() {
            let mut details = metadata();
            details["track"] = track.into();
            details["duration_ms"] = duration_ms.into();
            unsafe { trace_note(self.hwnd, "motion_started", details) };
        }
        true
    }

    fn stop_motion_timer(&mut self, reason: Option<&str>) {
        if !self.motion.timer_running {
            return;
        }
        unsafe { KillTimer(self.hwnd, MOTION_FRAME) };
        self.motion.timer_running = false;
        if TRACE_FILE.get().is_some() {
            unsafe {
                trace_note(
                    self.hwnd,
                    if reason.is_some() {
                        "motion_cancelled"
                    } else {
                        "motion_idle"
                    },
                    serde_json::json!({
                        "reason":reason,
                        "frames":self.motion.frames,
                        "invalidations":self.motion.invalidations,
                        "paints":self.motion.paints,
                        "timer_stopped":true,
                    }),
                );
            }
        }
    }

    fn cancel_motion(&mut self, reason: &str) {
        let dirty = self.motion.clear();
        if dirty.any() && unsafe { self.can_search() } {
            self.invalidate_motion(dirty);
        }
        self.stop_motion_timer(Some(reason));
    }

    fn conceal_motion(&mut self, reason: &str) {
        self.motion.revealed = false;
        self.motion.query_focused = false;
        self.motion.last_result = None;
        self.cancel_motion(reason);
    }

    fn motion_tick(&mut self) {
        if !self.motion.timer_running {
            return;
        }
        if !self.motion_can_run() {
            if unsafe { self.can_search() } {
                self.cancel_motion("inactive");
            } else {
                self.conceal_motion("hide");
            }
            return;
        }
        self.motion.frames = self.motion.frames.saturating_add(1);
        let dirty = self.motion.advance(Instant::now());
        self.invalidate_motion(dirty);
        if !self.motion.dirty().any() {
            self.stop_motion_timer(None);
        }
    }

    fn reveal_motion(&mut self) {
        if self.motion.revealed || !unsafe { self.can_search() } {
            return;
        }
        if !self.motion_enabled() {
            self.motion.revealed = true;
            return;
        }
        if self.motion_can_run() {
            self.motion.revealed = true;
            self.motion.show = Some(ui_motion::Timeline::new(Instant::now(), ui_motion::SHOW_MS));
            self.begin_motion("show", ui_motion::SHOW_MS, || serde_json::json!({}));
        }
    }

    fn update_motion_focus(&mut self) {
        let focused = unsafe { GetFocus() == GetDlgItem(self.hwnd, QUERY as i32) };
        let previous = std::mem::replace(&mut self.motion.query_focused, focused);
        if focused == previous {
            return;
        }
        if self.motion_can_run() {
            let now = Instant::now();
            let from = self
                .motion
                .focus
                .map_or(f32::from(u8::from(previous)), |track| track.value(now));
            self.motion.focus = Some(ui_motion::Tween::new(
                ui_motion::Timeline::new(now, ui_motion::FOCUS_MS),
                from,
                f32::from(u8::from(focused)),
            ));
            self.begin_motion(
                "focus",
                ui_motion::FOCUS_MS,
                || serde_json::json!({"focused":focused}),
            );
        }
        self.invalidate_motion(ui_motion::Dirty {
            focus: true,
            ..Default::default()
        });
    }

    fn category_span(category: SearchCategory) -> [i32; 2] {
        let mut left = CATEGORY_LEFT;
        for (value, _, _, width) in CATEGORY_CONTROLS {
            if value == category {
                return [left + 7, left + width - 7];
            }
            left += width + CATEGORY_GAP;
        }
        [left, left]
    }

    fn animate_category(&mut self, previous: SearchCategory, category: SearchCategory) {
        if self.motion_can_run() {
            let now = Instant::now();
            let from = self
                .motion
                .category
                .map_or(Self::category_span(previous), |track| track.value(now));
            self.motion.category = Some(ui_motion::Slide::new(
                ui_motion::Timeline::new(now, ui_motion::CATEGORY_MS),
                from,
                Self::category_span(category),
            ));
            self.begin_motion(
                "category",
                ui_motion::CATEGORY_MS,
                || serde_json::json!({"from":previous.label(),"to":category.label()}),
            );
        }
        self.invalidate_motion(ui_motion::Dirty {
            category: true,
            ..Default::default()
        });
    }

    fn animate_result(&mut self, generation: u64) {
        if !self.motion_can_run() {
            return;
        }
        let query = unsafe { text(GetDlgItem(self.hwnd, QUERY as i32)) };
        let mut key = std::collections::hash_map::DefaultHasher::new();
        (
            query,
            self.category.label(),
            self.effective_sort() as u8,
            self.config.case_sensitive,
            self.config.match_path,
            self.config.regex,
            self.config.chinese_phonetic,
        )
            .hash(&mut key);
        let key = key.finish();
        if self.motion.last_result.replace(key) == Some(key) || self.motion.result.is_some() {
            return;
        }
        self.motion.result = Some(ui_motion::Timeline::new(
            Instant::now(),
            ui_motion::RESULT_MS,
        ));
        self.begin_motion(
            "result",
            ui_motion::RESULT_MS,
            || serde_json::json!({"generation":generation}),
        );
    }

    fn animated_button_level(&mut self, control: u16, draw: &NMCUSTOMDRAW) -> f32 {
        let native = main_style::button_level(draw);
        if !self.motion_can_run() {
            return f32::from(native);
        }
        let Some(slot) = MOTION_BUTTONS.iter().position(|&id| id == control) else {
            return f32::from(native);
        };
        let (value, started) = self.motion.button_level(slot, native, Instant::now());
        if started
            && !self.begin_motion(
                "button",
                ui_motion::BUTTON_MS,
                || serde_json::json!({"control_id":control,"native_level":native}),
            )
        {
            return f32::from(native);
        }
        if self.motion.timer_running && self.motion.dirty().buttons & (1 << slot) != 0 {
            self.motion.paints = self.motion.paints.saturating_add(1);
        }
        value
    }

    fn motion_chrome(&self, client: RECT) -> [RECT; 4] {
        let p = |value| self.scale(value);
        let strip = |top, bottom| RECT {
            left: p(MAIN_MARGIN),
            top: p(top),
            right: client.right - p(MAIN_MARGIN),
            bottom: p(bottom),
        };
        let mut focus = self.query_frame(client.right);
        focus.bottom += p(4);
        [strip(16, 58), focus, strip(102, 105), strip(158, 162)]
    }

    fn invalidate_motion(&mut self, dirty: ui_motion::Dirty) {
        let chromes = [dirty.show, dirty.focus, dirty.category, dirty.result];
        unsafe {
            let mut invalidations = 0;
            if chromes.into_iter().any(|active| active) {
                let mut client = zeroed();
                GetClientRect(self.hwnd, &mut client);
                for (rect, active) in self.motion_chrome(client).into_iter().zip(chromes) {
                    if active
                        && RedrawWindow(
                            self.hwnd,
                            &rect,
                            null_mut(),
                            RDW_INVALIDATE | RDW_ERASE | RDW_NOCHILDREN,
                        ) != 0
                    {
                        invalidations += 1;
                    }
                }
            }
            for (slot, id) in MOTION_BUTTONS.into_iter().enumerate() {
                if dirty.buttons & (1 << slot) != 0
                    && RedrawWindow(
                        GetDlgItem(self.hwnd, id as i32),
                        null(),
                        null_mut(),
                        RDW_INVALIDATE | RDW_NOCHILDREN,
                    ) != 0
                {
                    invalidations += 1;
                }
            }
            self.motion.invalidations = self.motion.invalidations.saturating_add(invalidations);
        }
    }

    unsafe fn paint_main_background(&self, dc: HDC) {
        unsafe {
            let mut client: RECT = zeroed();
            GetClientRect(self.hwnd, &mut client);
            let p = main_style::palette();
            if self.high_contrast {
                FillRect(dc, &client, GetSysColorBrush(COLOR_WINDOW));
            } else {
                main_style::fill(dc, client, p.bg_canvas);
            }
            let frame = self.query_frame(client.right);
            let focused = GetFocus() == GetDlgItem(self.hwnd, QUERY as i32);
            let (border, inner) = if self.high_contrast {
                (
                    GetSysColor(if focused {
                        COLOR_HIGHLIGHT
                    } else {
                        COLOR_WINDOWTEXT
                    }),
                    GetSysColor(COLOR_WINDOW),
                )
            } else {
                (
                    if focused {
                        p.focus_ring
                    } else {
                        p.border_control
                    },
                    p.bg_control,
                )
            };
            main_style::fill(dc, frame, border);
            let stroke = if focused { self.scale(2).max(1) } else { 1 };
            let mut inner_rect = frame;
            InflateRect(&mut inner_rect, -stroke, -stroke);
            main_style::fill(dc, inner_rect, inner);
            if !self.high_contrast {
                let now = Instant::now();
                let [show, mut focus, mut category, result] = self.motion_chrome(client);
                if let Some(track) = self.motion.show {
                    main_style::draw_show_sweep(dc, show, track.fraction(now));
                }
                focus.top = frame.bottom;
                let strength = self
                    .motion
                    .focus
                    .map_or(f32::from(u8::from(focused)), |track| track.value(now));
                main_style::draw_focus_accent(dc, focus, strength);
                let [left, right] = self
                    .motion
                    .category
                    .map_or(Self::category_span(self.category), |track| track.value(now));
                category.left = self.scale(left);
                category.right = self.scale(right);
                category.top = self.scale(102);
                category.bottom = self.scale(105);
                main_style::fill(dc, category, p.accent_primary);
                if let Some(track) = self.motion.result {
                    main_style::draw_result_accent(dc, result, track.fraction(now));
                }
            }
        }
    }

    unsafe fn invalidate_detail(&self) {
        let detail = unsafe { GetDlgItem(self.hwnd, DETAIL_PANEL as i32) };
        if !detail.is_null() {
            unsafe {
                InvalidateRect(detail, null(), 1);
            }
        }
    }

    unsafe fn paint_detail(&self, dc: HDC, rect: RECT) {
        unsafe {
            let p = |value| self.scale(value);
            let (surface, text, secondary, muted, line, accent, subtle, info_bg, info_border, info_text) =
                if self.high_contrast {
                    (
                        GetSysColor(COLOR_WINDOW),
                        GetSysColor(COLOR_WINDOWTEXT),
                        GetSysColor(COLOR_WINDOWTEXT),
                        GetSysColor(COLOR_WINDOWTEXT),
                        GetSysColor(COLOR_WINDOWFRAME),
                        GetSysColor(COLOR_HIGHLIGHT),
                        GetSysColor(COLOR_WINDOW),
                        GetSysColor(COLOR_WINDOW),
                        GetSysColor(COLOR_WINDOWFRAME),
                        GetSysColor(COLOR_WINDOWTEXT),
                    )
                } else {
                    let pal = main_style::palette();
                    (
                        pal.bg_surface,
                        pal.text_primary,
                        pal.text_secondary,
                        pal.text_muted,
                        pal.border_control,
                        pal.accent_primary,
                        pal.accent_subtle,
                        pal.info_bg,
                        pal.info_border,
                        pal.info_text,
                    )
                };
            main_style::fill(dc, rect, surface);
            FrameRect(dc, &rect, main_style::brush(dc, line));
            let left = rect.left + p(14);
            let right = rect.right - p(14);
            let header_h = p(38);
            let draw = |value: &str,
                        font: HFONT,
                        color: COLORREF,
                        mut bounds: RECT,
                        flags: u32| {
                SelectObject(dc, font);
                SetBkMode(dc, TRANSPARENT as i32);
                SetTextColor(dc, color);
                let mut wide = wide(value);
                DrawTextW(dc, wide.as_mut_ptr(), -1, &mut bounds, flags);
            };
            draw(
                "选中项",
                self.font,
                muted,
                RECT {
                    left,
                    top: rect.top + p(10),
                    right,
                    bottom: rect.top + header_h,
                },
                DT_LEFT | DT_TOP | DT_SINGLELINE | DT_NOPREFIX,
            );
            main_style::fill(
                dc,
                RECT {
                    left: rect.left,
                    top: rect.top + header_h,
                    right: rect.right,
                    bottom: rect.top + header_h + 1,
                },
                line,
            );

            let action_height = p(142);
            let body_bottom = rect.bottom - action_height;
            let Some(id) = self.selected() else {
                draw(
                    "未选中任何项目",
                    self.title_font,
                    text,
                    RECT {
                        left,
                        top: rect.top + (rect.bottom - rect.top) / 2 - p(36),
                        right,
                        bottom: rect.top + (rect.bottom - rect.top) / 2 - p(8),
                    },
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
                draw(
                    "从左侧列表中选择一项以查看详情与可用操作。",
                    self.font,
                    muted,
                    RECT {
                        left,
                        top: rect.top + (rect.bottom - rect.top) / 2,
                        right,
                        bottom: body_bottom,
                    },
                    DT_LEFT | DT_TOP | DT_WORDBREAK | DT_NOPREFIX,
                );
                return;
            };
            let Some(index) = self.displayed_index() else {
                return;
            };
            let Some(entry) = index.entries().get(id) else {
                return;
            };
            let name = index.name(id).to_owned();
            let applications = self.displayed_category.applications();
            let full_path = if applications {
                index.parent_path(id).to_owned()
            } else {
                index.full_path(id).to_string_lossy().into_owned()
            };
            let is_dir = entry.attributes & 0x10 != 0;
            let extension = std::path::Path::new(&name)
                .extension()
                .map(|value| value.to_string_lossy().to_ascii_uppercase())
                .unwrap_or_default();
            let (badge, kind) = if is_dir {
                ("DIR".to_owned(), "文件夹".to_owned())
            } else if applications {
                ("APP".to_owned(), "应用程序（启动入口）".to_owned())
            } else if extension == "LNK" {
                ("APP".to_owned(), "快捷方式".to_owned())
            } else if extension == "EXE" {
                ("EXE".to_owned(), "应用程序（EXE）".to_owned())
            } else {
                let kind = match extension.as_str() {
                    "TXT" => "文本文档",
                    "MD" => "Markdown 文档",
                    "ZIP" => "压缩归档",
                    "JSON" => "JSON 文件",
                    "LOG" => "日志文件",
                    _ => "文件",
                };
                (
                    if extension.is_empty() {
                        "FILE".to_owned()
                    } else {
                        extension.chars().take(4).collect()
                    },
                    kind.to_owned(),
                )
            };

            let top = rect.top + header_h + p(10);
            let badge_rect = RECT {
                left,
                top,
                right: left + p(38),
                bottom: top + p(38),
            };
            main_style::fill(dc, badge_rect, subtle);
            FrameRect(dc, &badge_rect, main_style::brush(dc, subtle));
            draw(
                &badge,
                self.settings_font,
                accent,
                badge_rect,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            let title_left = badge_rect.right + p(10);
            draw(
                &name,
                self.title_font,
                text,
                RECT {
                    left: title_left,
                    top,
                    right,
                    bottom: top + p(24),
                },
                DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            draw(
                &kind,
                self.font,
                muted,
                RECT {
                    left: title_left,
                    top: top + p(24),
                    right,
                    bottom: top + p(42),
                },
                DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );

            let mut y = top + p(50);
            draw(
                "完整路径",
                self.font,
                muted,
                RECT {
                    left,
                    top: y,
                    right,
                    bottom: y + p(18),
                },
                DT_LEFT | DT_TOP | DT_SINGLELINE | DT_NOPREFIX,
            );
            y += p(18);
            let path_height = p(52).min((body_bottom - y - p(102)).max(p(26)));
            let mut wrapped_path = String::new();
            let mut path_line = String::new();
            SelectObject(dc, self.font);
            for ch in full_path.chars() {
                let mut candidate = path_line.clone();
                candidate.push(ch);
                let candidate_wide = wide(&candidate);
                let mut extent = zeroed();
                GetTextExtentPoint32W(
                    dc,
                    candidate_wide.as_ptr(),
                    candidate_wide.len().saturating_sub(1) as i32,
                    &mut extent,
                );
                if extent.cx > right - left && !path_line.is_empty() {
                    wrapped_path.push_str(&path_line);
                    wrapped_path.push('\n');
                    path_line.clear();
                }
                path_line.push(ch);
            }
            wrapped_path.push_str(&path_line);
            draw(
                &wrapped_path,
                self.font,
                secondary,
                RECT {
                    left,
                    top: y,
                    right,
                    bottom: y + path_height,
                },
                DT_LEFT | DT_TOP | DT_WORDBREAK | DT_NOPREFIX,
            );
            y += path_height + p(4);
            let size_text = if is_dir {
                "—".to_owned()
            } else {
                format_size(index.entry_size(id))
            };
            for (label, value) in [
                ("大小", size_text),
                ("修改时间（UTC）", format_utc(u64::from(entry.modified))),
            ] {
                draw(
                    label,
                    self.font,
                    muted,
                    RECT {
                        left,
                        top: y,
                        right,
                        bottom: y + p(18),
                    },
                    DT_LEFT | DT_TOP | DT_SINGLELINE | DT_NOPREFIX,
                );
                draw(
                    &value,
                    self.font,
                    text,
                    RECT {
                        left,
                        top: y + p(20),
                        right,
                        bottom: y + p(38),
                    },
                    DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
                y += p(40);
            }

            let query = crate::ui::text(GetDlgItem(self.hwnd, QUERY as i32));
            let note = if query.trim().is_empty() {
                "当前分类下的搜索结果".to_owned()
            } else {
                format!("名称或路径包含「{}」", query.trim())
            };
            let note_top = (body_bottom - p(44)).max(y + p(4));
            let note_rect = RECT {
                left,
                top: note_top,
                right,
                bottom: (note_top + p(34)).min(body_bottom - p(4)),
            };
            main_style::fill(dc, note_rect, info_bg);
            FrameRect(dc, &note_rect, main_style::brush(dc, info_border));
            let mut note_inner = note_rect;
            InflateRect(&mut note_inner, -p(8), -p(7));
            draw(
                &note,
                self.font,
                info_text,
                note_inner,
                DT_LEFT | DT_TOP | DT_WORDBREAK | DT_NOPREFIX,
            );
            main_style::fill(
                dc,
                RECT {
                    left: rect.left,
                    top: body_bottom,
                    right: rect.right,
                    bottom: body_bottom + 1,
                },
                line,
            );
        }
    }

    unsafe fn notice(&mut self, mut value: String) {
        self.result_status = None;
        self.deferred_index_counts = None;
        let is_result_summary = value.starts_with("找到 ");
        let has_prefix = value.starts_with("[信息]")
            || value.starts_with("[成功]")
            || value.starts_with("[警告]")
            || value.starts_with("[错误]");
        if !is_result_summary && !has_prefix && !value.trim().is_empty() {
            let prefix = if value.contains("失败")
                || value.contains("无法")
                || value.contains("错误")
                || value.contains("损坏")
            {
                "[错误] "
            } else if value.contains("警告")
                || value.contains("已变更")
                || value.contains("已变化")
                || value.contains("请先")
                || value.contains("尚不可用")
            {
                "[警告] "
            } else if value.contains("已复制")
                || value.contains("已保存")
                || value.contains("已完成")
            {
                "[成功] "
            } else {
                "[信息] "
            };
            value.insert_str(0, prefix);
        }
        if let Some(error) = &self.search_settings_error
            && !value.contains(error)
        {
            value.push('\n');
            value.push_str(error);
        }
        self.status = value;
        unsafe {
            set_text(GetDlgItem(self.hwnd, STATUS as i32), &self.status);
        }
    }
    unsafe fn show_result_status(&mut self, status: ResultStatus) {
        unsafe {
            self.notice(format!("{}{}", status.prefix, status.suffix));
        }
        self.result_status = Some(status);
    }
    unsafe fn update_index_counts(&mut self, counts: IndexCounts) {
        let Some(status) = &self.result_status else {
            return;
        };
        if self.pending_presentation.is_some() {
            // Keep the active result/status paint ticket coherent. The newest
            // count is published once that ticket has been drawn.
            self.deferred_index_counts = Some(counts);
        } else if status.counts != Some(counts) {
            let mut status = self.result_status.take().expect("搜索状态已核验");
            status.counts = Some(counts);
            unsafe {
                self.show_result_status(status);
            }
        }
    }
    unsafe fn capture_session(&self) -> crate::supervisor::UiSession {
        use std::os::windows::ffi::OsStrExt;
        unsafe {
            let mut placement: WINDOWPLACEMENT = zeroed();
            placement.length = size_of::<WINDOWPLACEMENT>() as u32;
            GetWindowPlacement(self.hwnd, &mut placement);
            let r = placement.rcNormalPosition;
            crate::supervisor::UiSession {
                query: text(GetDlgItem(self.hwnd, QUERY as i32)),
                filter: if self.category == SearchCategory::Folders {
                    2
                } else {
                    0
                },
                category: Some(self.category),
                sort: match self.sort_override {
                    None | Some(SortOrder::Preferred) => 0,
                    Some(SortOrder::Name) => 4,
                    Some(SortOrder::Path) => 1,
                    Some(SortOrder::Size) => 2,
                    Some(SortOrder::Modified) => 3,
                },
                selected_path_utf16: self
                    .selection
                    .as_ref()
                    .map(|s| s.path.as_os_str().encode_wide().collect()),
                top_row: SendMessageW(GetDlgItem(self.hwnd, RESULTS as i32), LVM_GETTOPINDEX, 0, 0)
                    .max(0) as usize,
                rect: [r.left, r.top, r.right - r.left, r.bottom - r.top],
                maximized: IsZoomed(self.hwnd) != 0,
                minimized: IsIconic(self.hwnd) != 0,
                visible: IsWindowVisible(self.hwnd) != 0,
            }
        }
    }
    unsafe fn restore_session(&mut self) {
        use std::os::windows::ffi::OsStringExt;
        if let Some(session) = crate::supervisor::read_session(&self.config_dir) {
            unsafe {
                set_text(GetDlgItem(self.hwnd, QUERY as i32), &session.query);
                let category = session.category.unwrap_or(if session.filter == 2 {
                    SearchCategory::Folders
                } else {
                    SearchCategory::All
                });
                self.select_category(category, false);
                self.displayed_category = category;
                self.sort_override = match session.sort {
                    1 => Some(SortOrder::Path),
                    2 => Some(SortOrder::Size),
                    3 => Some(SortOrder::Modified),
                    4 => Some(SortOrder::Name),
                    _ => None,
                };
                let _ = self.update_sort_presentation(self.effective_sort());
                set_text(GetDlgItem(self.hwnd, SORT as i32), sort_label(self.effective_sort()));
                self.resume_top_row = Some(session.top_row);
                self.selection = session.selected_path_utf16.map(|p| SelectionAnchor {
                    entry_id: u32::MAX,
                    revision: u64::MAX,
                    path: PathBuf::from(std::ffi::OsString::from_wide(&p)),
                    applications: category.applications(),
                });
                if session.rect[2] > 300 && session.rect[3] > 200 {
                    let [x, y, width, height] = session.rect;
                    let (width, height) = if width < self.scale(MIN_MAIN_WIDTH)
                        || height < self.scale(MIN_MAIN_HEIGHT)
                    {
                        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
                        default_main_size(self.dpi, monitor)
                    } else {
                        (width, height)
                    };
                    let (x, y, width, height) = clamp_rect_to_work_area(x, y, width, height);
                    SetWindowPos(
                        self.hwnd,
                        null_mut(),
                        x,
                        y,
                        width,
                        height,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                if session.maximized {
                    ShowWindow(self.hwnd, SW_SHOWMAXIMIZED);
                }
                // Native resize messages can reenter while this App borrow is
                // held. Lay out explicitly against the actual restored client
                // rectangle, including a restored maximized window.
                self.layout();
            }
        }
    }
    fn scan_options(&self) -> ScanOptions {
        let mut excluded = self.config.excluded.clone();
        excluded.push(self.config_dir.clone());
        ScanOptions {
            roots: engine::present_roots(&self.config.roots),
            excluded,
            include_hidden: self.config.include_hidden,
        }
    }
    fn empty_name_sort(&self, query: &str) -> Option<SortOrder> {
        let sort = self.effective_sort();
        (self.category == SearchCategory::All
            && matches!(sort, SortOrder::Name | SortOrder::Preferred)
            && query.trim().is_empty())
        .then_some(sort)
    }

    unsafe fn start_index(&mut self, load: bool) {
        if self.indexing {
            unsafe {
                self.notice("正在建立索引，请稍候。搜索仍使用已完成的索引。".into());
            }
            return;
        }
        if let Some(remote) = self.remote_watcher.take() {
            let _ = remote.stop();
        }
        self.watcher.take();
        if let Some(worker) = self.scan_thread.take() {
            let _ = worker.join();
        }
        self.metadata_session.take();
        self.indexing = true;
        self.index_ready = false;
        self.resume_baseline_verified
            .store(false, Ordering::Release);
        crate::supervisor::notify_host(crate::supervisor::WORKER_STATE, 2);
        self.cancel = Arc::new(AtomicBool::new(false));
        let directory_index_mode = std::env::args().any(|arg| arg == "--directory-index-mode");
        unsafe {
            self.notice(
                if directory_index_mode {
                    "正在扫描目录测试索引；无法完成的读取会记录失败次数…"
                } else {
                    "正在准备文件索引，初建或重建将请求管理员辅助进程读取 NTFS…"
                }
                .into(),
            );
            EnableWindow(GetDlgItem(self.hwnd, REBUILD as i32), 0);
        }
        if let Ok(mut journal) = self.change_journal.lock() {
            *journal = Some(Vec::new());
        }
        let (watch_ready, watch_started) = mpsc::channel();
        let options = self.scan_options();
        let data_dir = self.config_dir.clone();
        let path = self.config_dir.join("index.db");
        let metadata = self.config_dir.join("index-roots.json");
        let key=serde_json::json!({"roots":self.config.roots,"excluded":self.config.excluded,"include_hidden":self.config.include_hidden}).to_string();
        let tx = self.tx.clone();
        let target = self.hwnd as usize;
        let cancel = self.cancel.clone();
        let shutdown_cancel = self.shutdown_cancel.clone();
        let shared = self.index.clone();
        let revision = self.index_revision.clone();
        let journal = self.change_journal.clone();
        let resume_client = self.resume_client.clone();
        let resume_baseline_verified = self.resume_baseline_verified.clone();
        let startup_checkpoint = self.startup_checkpoint.clone();
        let watch_changes = self.config.watch_changes;
        let restore_name_order = if load {
            self.empty_name_sort(&unsafe { text(GetDlgItem(self.hwnd, QUERY as i32)) })
        } else {
            None
        };
        self.scan_thread = Some(thread::spawn(move || {
            let post = |event| {
                if tx.send(event).is_ok() {
                    unsafe {
                        PostMessageW(target as HWND, EVENT, 0, 0);
                    }
                }
            };
            let started = Instant::now();
            let progress = |progress| post(UiEvent::Progress(progress));
            let tracing = TRACE_FILE.get().is_some();
            let handoff_clock = (tracing && load).then(Instant::now);
            let snapshot = if load {
                quick_search::resume::load_handoff_snapshot(
                    &resume_client,
                    &options,
                    restore_name_order,
                )
            } else {
                Ok(None)
            };
            let handoff_ms = handoff_clock.map(|clock| clock.elapsed().as_secs_f64() * 1000.0);
            let can_load_durable = load && watch_changes && !directory_index_mode;
            let load_durable = || {
                let clock = tracing.then(Instant::now);
                let result = resume::load_startup_snapshot(&data_dir, &options);
                if let Some(clock) = clock {
                    unsafe {
                        trace_note(
                            target as HWND,
                            "initial_index_durable_load",
                            serde_json::json!({
                                "elapsed_ms": clock.elapsed().as_secs_f64() * 1000.0,
                                "outcome": match &result { Ok(Some(_)) => "validated", Ok(None) => "unavailable", Err(_) => "rejected" },
                                "error": result.as_ref().err().map(|error| format!("{error:#}")),
                            }),
                        );
                    }
                }
                result.ok().flatten()
            };
            let handoff_loaded = matches!(&snapshot, Ok(Some(_)));
            let durable = if can_load_durable && !handoff_loaded {
                load_durable()
            } else {
                None
            };
            let watch_clock = tracing.then(Instant::now);
            // Disk parsing can run while the watcher and protected metadata
            // helper start. Replay and fallback still need both set up first.
            let Ok(watch_available) = watch_started.recv() else {
                return;
            };
            if let Some(clock) = watch_clock {
                unsafe {
                    trace_note(
                        target as HWND,
                        "initial_watch_setup_wait",
                        serde_json::json!({"elapsed_ms":clock.elapsed().as_secs_f64()*1000.0}),
                    );
                }
            }
            let mut resumed = if load {
                let handoff = snapshot.and_then(|snapshot| match snapshot {
                    Some(snapshot) => {
                        let cursors = snapshot.startup_cursors.clone();
                        resume_client
                            .confirm_loaded_snapshot(snapshot)
                            .map(|index| index.map(|index| (index, cursors)))
                    }
                    None => Ok(None),
                });
                if let Some(elapsed_ms) = handoff_ms {
                    let outcome = match &handoff {
                        Ok(Some(_)) => "validated",
                        Ok(None) => "unavailable",
                        Err(_) => "rejected",
                    };
                    unsafe {
                        trace_note(
                            target as HWND,
                            "initial_index_handoff_load",
                            serde_json::json!({"elapsed_ms":elapsed_ms,"outcome":outcome}),
                        );
                    }
                }
                match handoff {
                    Ok(index) => index,
                    Err(error) => {
                        let next = if can_load_durable {
                            "正在核对持久索引"
                        } else {
                            "正在重新建立索引"
                        };
                        progress(ScanProgress {
                            files: 0,
                            folders: 0,
                            errors: 0,
                            current: format!("休眠快照未通过校验，{next}：{error:#}"),
                        });
                        None
                    }
                }
            } else {
                None
            };
            let durable = if can_load_durable && handoff_loaded && resumed.is_none() {
                // Host eligibility can change while attaching the watcher. A
                // rejected handoff does not invalidate the separate USN proof.
                load_durable()
            } else {
                durable
            };
            let mut durable_recovered = false;
            if let Some(durable) = durable {
                let clock = tracing.then(Instant::now);
                let recovery = if watch_available {
                    // The durable cursor predates these already-collected
                    // notifications. USN replay (and scanning volumes without
                    // cursors) covers them, including a sleeping-host overflow.
                    // Start a fresh journal BEFORE taking the replay endpoint;
                    // notifications arriving during/after replay still have to
                    // be applied before publication. If proof fails, the full
                    // build below starts after this drain and covers its past.
                    match journal.lock() {
                        Ok(mut changes) => {
                            if let Some(paths) = changes.as_mut() {
                                paths.clear();
                            }
                            drop(changes);
                            replay_startup_snapshot(
                                durable,
                                &options,
                                &resume_client,
                                &cancel,
                                &shutdown_cancel,
                            )
                        }
                        Err(_) => Err(anyhow!("索引变化队列不可用")),
                    }
                } else {
                    Err(anyhow!("实时文件监测或元数据辅助进程不可用"))
                };
                if let Some(clock) = clock {
                    unsafe {
                        trace_note(
                            target as HWND,
                            "initial_index_durable_replay",
                            serde_json::json!({
                                "elapsed_ms": clock.elapsed().as_secs_f64() * 1000.0,
                                "outcome": if recovery.is_ok() { "validated" } else { "rejected" },
                                "count": recovery.as_ref().ok().map(|value| value.2),
                                "enumerated_roots": recovery.as_ref().ok().map(|value| &value.3),
                                "error": recovery.as_ref().err().map(|error| format!("{error:#}")),
                            }),
                        );
                    }
                }
                if let Ok((index, cursors, _, _)) = recovery {
                    resumed = Some((index, cursors));
                    durable_recovered = true;
                }
            }
            let mut from_full_build = resumed.is_none();
            let result = if let Some(index) = resumed {
                Ok(index)
            } else if directory_index_mode {
                engine::build(&options, &cancel, &progress).map(|index| (index, Vec::new()))
            } else {
                quick_search::elevation::build_for_gui(&options, &data_dir, &cancel, &progress)
            };
            let publish = |(mut index, cursors): (Index, Vec<JournalCursor>),
                           from_full_build: bool,
                           durable_recovered: bool| {
                let checkpoint = if cursors.is_empty() {
                    None
                } else {
                    Some(resume::scope_key(&options)?)
                };
                let (initial_phase, tail_phase) = if from_full_build {
                    ("before_save", "after_save")
                } else {
                    ("before_publish", "publish_tail")
                };
                let replay = |index: &mut Index,
                              paths: &[crate::watch::Change],
                              phase: &str|
                 -> anyhow::Result<()> {
                    anyhow::ensure!(
                        !durable_recovered
                            || paths.iter().all(|change| change.kind != ChangeKind::Rescan),
                        "启动回放遇到实时监测重扫请求"
                    );
                    if tracing {
                        unsafe {
                            trace_note(
                                target as HWND,
                                "initial_journal_replay_begin",
                                serde_json::json!({"phase":phase,"count":paths.len()}),
                            );
                        }
                    }
                    let replay_clock = tracing.then(Instant::now);
                    let refreshed =
                        index.refresh_changes_cancelable(paths, &options, &shutdown_cancel);
                    if tracing {
                        unsafe {
                            trace_note(
                                target as HWND,
                                "initial_journal_replay_end",
                                serde_json::json!({"phase":phase,"count":paths.len(),"elapsed_ms":replay_clock.map(|clock|clock.elapsed().as_secs_f64()*1000.0),"succeeded":refreshed.is_ok()}),
                            );
                        }
                    }
                    let error = refreshed.as_ref().err().map(|e| format!("{e:#}"));
                    crate::index_diagnostics::save_snapshot(
                        &data_dir,
                        index,
                        "gui-initial-replay",
                        paths,
                        error.as_deref(),
                    )?;
                    refreshed?;
                    anyhow::ensure!(
                        !durable_recovered || index.stats.errors == 0,
                        "启动回放期间的实时变动未能完整读取"
                    );
                    Ok(())
                };
                let journal_wait = tracing.then(Instant::now);
                let mut changes = journal.lock().map_err(|_| anyhow!("索引变化队列不可用"))?;
                let journal_wait_ms =
                    journal_wait.map(|clock| clock.elapsed().as_secs_f64() * 1000.0);
                let held_clock = tracing.then(Instant::now);
                // Keep Some(empty) so the collector can keep handing off
                // notifications while replay and disk I/O run below.
                let paths = changes.as_mut().map(std::mem::take);
                let collecting = changes.is_some();
                drop(changes);
                if tracing {
                    unsafe {
                        trace_note(
                            target as HWND,
                            "initial_journal_drained",
                            serde_json::json!({"phase":initial_phase,"count":paths.as_ref().map_or(0,Vec::len),"collecting":collecting,"wait_ms":journal_wait_ms,"held_ms":held_clock.map(|clock|clock.elapsed().as_secs_f64()*1000.0)}),
                        );
                    }
                }
                if let Some(paths) = paths {
                    replay(&mut index, &paths, initial_phase)?;
                }
                if cancel.load(Ordering::Acquire) {
                    return Err(anyhow!("索引建立已取消"));
                }
                if from_full_build {
                    anyhow::ensure!(
                        !shutdown_cancel.load(Ordering::Acquire),
                        "应用正在退出，索引不再保存"
                    );
                    if tracing {
                        unsafe {
                            trace_note(
                                target as HWND,
                                "initial_index_save_begin",
                                serde_json::json!({"entries":index.entries().len(),"files":index.stats.files,"folders":index.stats.folders,"errors":index.stats.errors}),
                            );
                        }
                    }
                    let save_clock = tracing.then(Instant::now);
                    let saved = (|| -> anyhow::Result<()> {
                        let _ = std::fs::remove_file(&metadata);
                        index.save(&path)?;
                        std::fs::write(&metadata, &key)?;
                        if index.stats.errors == 0 {
                            save_startup_receipt(
                                target as HWND,
                                &data_dir,
                                &options,
                                &cursors,
                                None,
                            );
                        }
                        Ok(())
                    })();
                    if tracing {
                        unsafe {
                            trace_note(
                                target as HWND,
                                "initial_index_save_end",
                                serde_json::json!({"elapsed_ms":save_clock.map(|clock|clock.elapsed().as_secs_f64()*1000.0),"succeeded":saved.is_ok()}),
                            );
                        }
                    }
                    saved?;
                } else if tracing {
                    unsafe {
                        trace_note(
                            target as HWND,
                            "initial_index_save_deferred",
                            serde_json::json!({"reason":"validated_handoff","entries":index.entries().len()}),
                        );
                    }
                }
                // Drain notifications that arrived during restore/build.
                // The current snapshot is published only after replay.
                let mut replay_round = 0u64;
                loop {
                    if cancel.load(Ordering::Acquire) {
                        return Err(anyhow!("索引建立已取消"));
                    }
                    // Do not hold journal while waiting for readers of an
                    // older cached index. The callback releases journal
                    // before acquiring shared.write, so this is not an
                    // inversion of a simultaneously-held lock pair.
                    let publish_wait = tracing.then(Instant::now);
                    let mut current = shared.write().map_err(|_| anyhow!("索引发布锁不可用"))?;
                    let publish_wait_ms =
                        publish_wait.map(|clock| clock.elapsed().as_secs_f64() * 1000.0);
                    let journal_wait = tracing.then(Instant::now);
                    let mut changes = journal.lock().map_err(|_| anyhow!("索引变化队列不可用"))?;
                    let journal_wait_ms =
                        journal_wait.map(|clock| clock.elapsed().as_secs_f64() * 1000.0);
                    let held_clock = tracing.then(Instant::now);
                    let paths = changes.as_mut().map(std::mem::take);
                    if let Some(paths) = paths.filter(|paths| !paths.is_empty()) {
                        drop(changes);
                        drop(current);
                        if tracing {
                            unsafe {
                                trace_note(
                                    target as HWND,
                                    "initial_journal_drained",
                                    serde_json::json!({"phase":tail_phase,"round":replay_round,"count":paths.len(),"wait_ms":journal_wait_ms,"held_ms":held_clock.map(|clock|clock.elapsed().as_secs_f64()*1000.0),"shared_wait_ms":publish_wait_ms}),
                                );
                            }
                        }
                        replay(&mut index, &paths, tail_phase)?;
                        replay_round = replay_round.wrapping_add(1);
                        continue;
                    }
                    if cancel.load(Ordering::Acquire) {
                        return Err(anyhow!("索引建立已取消"));
                    }
                    let published_revision =
                        revision.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
                    let previous = std::mem::replace(&mut *current, index);
                    *startup_checkpoint.lock().unwrap_or_else(|e| e.into_inner()) =
                        checkpoint.map(|scope| StartupCheckpoint { scope, cursors });
                    *changes = None;
                    drop(changes);
                    drop(current);
                    if tracing {
                        unsafe {
                            trace_note(
                                target as HWND,
                                "initial_index_published",
                                serde_json::json!({"revision":published_revision,"replay_rounds":replay_round,"journal_wait_ms":journal_wait_ms,"journal_held_ms":held_clock.map(|clock|clock.elapsed().as_secs_f64()*1000.0),"shared_wait_ms":publish_wait_ms}),
                            );
                        }
                    }
                    // Freeing a large old Index is also outside both
                    // locks, so the collector can resume immediately.
                    drop(previous);
                    break;
                }
                Ok(())
            };
            let mut result =
                result.and_then(|index| publish(index, from_full_build, durable_recovered));
            if durable_recovered
                && !cancel.load(Ordering::Acquire)
                && let Err(error) = &result
            {
                if tracing {
                    unsafe {
                        trace_note(
                            target as HWND,
                            "initial_index_durable_publish",
                            serde_json::json!({
                                "outcome": "rejected", "error": format!("{error:#}"),
                            }),
                        );
                    }
                }
                from_full_build = true;
                durable_recovered = false;
                result =
                    quick_search::elevation::build_for_gui(&options, &data_dir, &cancel, &progress)
                        .and_then(|index| publish(index, true, false));
            }
            let result = result.map_err(|e| format!("建立索引失败：{e:#}"));
            if result.is_err()
                && let Ok(mut changes) = journal.lock()
            {
                *changes = None;
            }
            if result.is_ok() {
                resume_baseline_verified
                    .store(from_full_build || durable_recovered, Ordering::Release);
            }
            post(UiEvent::Indexed(result, started.elapsed().as_secs_f64()));
        }));
        let watch_clock = TRACE_FILE.get().is_some().then(Instant::now);
        unsafe {
            self.start_watch();
            if let Some(clock) = watch_clock {
                trace_note(
                    self.hwnd,
                    "initial_watch_setup",
                    serde_json::json!({"elapsed_ms":clock.elapsed().as_secs_f64()*1000.0}),
                );
            }
        }
        let _ = watch_ready.send(self.remote_watcher.is_some() && self.watch_error.is_none());
    }
    unsafe fn queue_search(&mut self) {
        self.pending_presentation = None;
        unsafe {
            KillTimer(self.hwnd, PRESENTATION_RETRY);
        }
        let queue_clock = TRACE_FILE.get().is_some().then(Instant::now);
        if queue_clock.is_some() {
            unsafe {
                trace_note(
                    self.hwnd,
                    "search_queue_enter",
                    serde_json::json!({"next_generation":self.generation.wrapping_add(1),"had_index":self.had_index,"visible":self.can_search()}),
                );
            }
        }
        unsafe {
            KillTimer(self.hwnd, DEBOUNCE);
            KillTimer(self.hwnd, CHANGE_REFRESH);
        }
        self.change_timer_active = false;
        self.generation = self.generation.wrapping_add(1);
        self.search_epoch.store(self.generation, Ordering::Release);
        self.search_dirty = true;
        let category_changed = self.displayed_category != self.category;
        if category_changed {
            if self.displayed_category.applications() != self.category.applications() {
                self.selection = None;
            } else if !self.ids.is_empty() {
                unsafe { self.capture_selection() };
            }
            self.displayed_category = self.category;
            self.displayed_apps = None;
            self.result_status = None;
            self.deferred_index_counts = None;
            self.ids = Arc::new(Vec::new());
            unsafe { self.invalidate_detail(); }
            if let Some(accessibility) = &self.result_accessibility {
                accessibility.publish(self.ids.clone(), self.displayed_revision, None);
            }
            unsafe {
                SendMessageW(
                    GetDlgItem(self.hwnd, RESULTS as i32),
                    LVM_SETITEMCOUNT,
                    0,
                    0,
                );
                self.notice(format!("正在搜索{}…", self.category.label()));
            }
        }
        if (!self.had_index && !self.category.applications()) || !unsafe { self.can_search() } {
            return;
        }
        if !self.category.applications() && !self.index_ready && !self.indexing {
            unsafe {
                self.notice(
                    self.watch_error
                        .clone()
                        .unwrap_or_else(|| "文件索引当前不可用，请重新建立索引后再搜索。".into()),
                );
            }
            return;
        }
        if !category_changed && !self.ids.is_empty() {
            unsafe {
                self.capture_selection();
            }
        }
        self.search_dirty = false;
        let options = SearchOptions {
            case_sensitive: self.config.case_sensitive,
            match_path: self.config.match_path,
            regex: self.config.regex,
            phonetic: self.config.chinese_phonetic,
            files_only: false,
            folders_only: self.category == SearchCategory::Folders,
            sort: self.effective_sort(),
        };
        let task = SearchTask {
            index: self.index.clone(),
            revision: self.index_revision.clone(),
            epoch: self.search_epoch.clone(),
            text: unsafe { text(GetDlgItem(self.hwnd, QUERY as i32)) },
            options,
            category: self.category,
            generation: self.generation,
        };
        if let Some(clock) = queue_clock {
            unsafe {
                trace_note(
                    self.hwnd,
                    "search_queued",
                    serde_json::json!({"generation":task.generation,"query":task.text,"category":task.category.label(),"sort":task.options.sort,"queue_work_ms":clock.elapsed().as_secs_f64()*1000.0}),
                );
            }
        }
        let sender = if self.category.applications() {
            self.app_search_tx.get_or_insert_with(|| {
                let (sender, receiver) = mpsc::channel();
                spawn_search_worker(receiver, self.tx.clone(), self.hwnd as usize);
                sender
            })
        } else {
            &self.search_tx
        };
        if sender.send(task).is_err() {
            unsafe {
                self.notice("搜索线程已停止，请退出后重新启动。".into());
            }
        }
    }
    unsafe fn can_search(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd) != 0 && IsIconic(self.hwnd) == 0 }
    }
    unsafe fn defer_search(&mut self) {
        self.pending_presentation = None;
        unsafe {
            KillTimer(self.hwnd, PRESENTATION_RETRY);
        }
        self.search_dirty = true;
        self.generation = self.generation.wrapping_add(1);
        self.search_epoch.store(self.generation, Ordering::Release);
        self.change_timer_active = false;
        unsafe {
            KillTimer(self.hwnd, DEBOUNCE);
            KillTimer(self.hwnd, CHANGE_REFRESH);
        }
    }
    unsafe fn schedule_refresh(&mut self) {
        if self.category.applications() {
            return;
        }
        self.search_dirty = true;
        if !unsafe { self.can_search() } {
            return;
        }
        if !self.change_timer_active {
            self.change_timer_active = true;
            unsafe {
                SetTimer(self.hwnd, CHANGE_REFRESH, 750, None);
            }
        }
    }
    fn displayed_index(&self) -> Option<DisplayIndex<'_>> {
        if let Some(index) = &self.displayed_apps {
            return Some(DisplayIndex::Applications(index));
        }
        let index = self.index.try_read().ok()?;
        (self.displayed_revision == self.index_revision.load(Ordering::Acquire))
            .then_some(DisplayIndex::Files(index))
    }

    unsafe fn capture_selection(&mut self) {
        if self.displayed_apps.is_none()
            && self.displayed_revision != self.index_revision.load(Ordering::Acquire)
        {
            return;
        }
        let Some(entry_id) = (unsafe { self.selected_displayed() }) else {
            self.selection = None;
            return;
        };
        let Some(index) = self.displayed_index() else {
            return;
        };
        if index
            .entries()
            .get(entry_id)
            .is_none_or(|entry| entry.attributes & 0x8000 != 0)
        {
            drop(index);
            self.selection = None;
            return;
        }
        let applications = self.displayed_category.applications();
        let anchor = SelectionAnchor {
            entry_id: entry_id as u32,
            revision: self.displayed_revision,
            path: crate::search_category::target(&index, entry_id, applications),
            applications,
        };
        drop(index);
        self.selection = Some(anchor);
    }
    unsafe fn restore_selection(&mut self) {
        let Some(anchor) = self.selection.as_ref() else {
            return;
        };
        let _operation = crate::supervisor::track_operation(
            crate::supervisor::WorkerOperation::RestoreSelection,
        );
        let applications = self.displayed_category.applications();
        let position = if anchor.applications != applications {
            None
        } else if anchor.revision == self.displayed_revision {
            self.ids.iter().position(|id| *id == anchor.entry_id)
        } else {
            let Some(index) = self.displayed_index() else {
                return;
            };
            let anchor_id = anchor.entry_id as usize;
            if index
                .entries()
                .get(anchor_id)
                .is_some_and(|entry| entry.attributes & 0x8000 == 0)
                && crate::search_category::target(&index, anchor_id, applications) == anchor.path
            {
                self.ids.iter().position(|id| *id == anchor.entry_id)
            } else {
                let name = anchor.path.file_name();
                self.ids.iter().position(|&id| {
                    let id = id as usize;
                    let entry_name = std::ffi::OsStr::new(index.name(id));
                    (applications || name.is_none_or(|name| name == entry_name))
                        && crate::search_category::target(&index, id, applications) == anchor.path
                })
            }
        };
        unsafe {
            let list = GetDlgItem(self.hwnd, RESULTS as i32);
            let mut state: LVITEMW = zeroed();
            state.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
            SendMessageW(
                list,
                LVM_SETITEMSTATE,
                usize::MAX,
                (&state as *const LVITEMW) as isize,
            );
            if let Some(row) = position {
                state.state = LVIS_SELECTED | LVIS_FOCUSED;
                SendMessageW(
                    list,
                    LVM_SETITEMSTATE,
                    row,
                    (&state as *const LVITEMW) as isize,
                );
                SendMessageW(list, LVM_SETSELECTIONMARK, 0, row as isize);
                SendMessageW(list, LVM_ENSUREVISIBLE, row, 0);
                let entry_id = self.ids[row];
                let restored = self.displayed_index().and_then(|index| {
                    index
                        .entries()
                        .get(entry_id as usize)
                        .filter(|entry| entry.attributes & 0x8000 == 0)
                        .map(|_| SelectionAnchor {
                            entry_id,
                            revision: self.displayed_revision,
                            path: crate::search_category::target(
                                &index,
                                entry_id as usize,
                                applications,
                            ),
                            applications,
                        })
                });
                if restored.is_some() {
                    self.selection = restored;
                }
            } else {
                self.selection = None;
                self.selection_lost = true;
            }
        }
    }
    unsafe fn start_watch(&mut self) {
        if let Some(remote) = self.remote_watcher.take() {
            let _ = remote.stop();
        }
        self.watcher.take();
        self.watch_error = None;
        if !self.config.watch_changes {
            if !self.indexing {
                self.metadata_session.take();
            }
            return;
        }
        if self.metadata_session.is_none()
            && !std::env::args().any(|arg| arg == "--directory-index-mode")
        {
            match quick_search::metadata_broker::Session::start(
                &self.scan_options(),
                &self.config_dir,
            ) {
                Ok(session) => self.metadata_session = Some(session),
                Err(error) => {
                    self.watch_error =
                        Some(format!("无法启动受保护项目的元数据辅助进程：{error:#}"));
                    unsafe {
                        self.notice(self.watch_error.clone().unwrap_or_default());
                    }
                }
            }
        }
        let index = self.index.clone();
        let tx = self.tx.clone();
        let target = self.hwnd as usize;
        let options = self.scan_options();
        let own_dir = path_key(&self.config_dir);
        let own_prefix = own_dir.clone() + "\\";
        let diagnostic_dir = self.config_dir.clone();
        let journal = self.change_journal.clone();
        let shutdown_cancel = self.shutdown_cancel.clone();
        let watch_interrupted = self.watch_interrupted.clone();
        let failure_tx = self.tx.clone();
        match quick_search::resume::RemoteWatcher::start(
            self.resume_client.clone(),
            move |batch| {
                if shutdown_cancel.load(Ordering::Acquire) {
                    watch_interrupted.store(true, Ordering::Release);
                    return Err(anyhow!("应用正在退出，文件变化尚未确认"));
                }
                if !batch.errors.is_empty() {
                    let details = batch
                        .errors
                        .iter()
                        .map(|error| {
                            format!(
                                "{}（Windows 错误 {}，该根目录的监测已停止）",
                                error.root.display(),
                                error.os_error
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("；");
                    if tx
                        .send(UiEvent::WatchFailed(format!("无法监测文件变化：{details}")))
                        .is_ok()
                    {
                        unsafe {
                            PostMessageW(target as HWND, EVENT, 0, 0);
                        }
                    }
                    return Err(anyhow!("无法监测文件变化：{details}"));
                }
                let paths = batch
                    .changes
                    .into_iter()
                    .filter(|change| {
                        let key = lexical_key(&change.path);
                        key != own_dir && !key.starts_with(&own_prefix)
                    })
                    .collect::<Vec<_>>();
                if paths.is_empty() {
                    return Ok(());
                }
                {
                    let mut changes = journal.lock().map_err(|_| anyhow!("索引变化队列不可用"))?;
                    if let Some(pending) = changes.as_mut() {
                        if pending.len() == options.roots.len()
                            && pending.iter().zip(&options.roots).all(|(change, root)| {
                                change.kind == crate::watch::ChangeKind::Rescan
                                    && change.path == *root
                            })
                        {
                            return Ok(());
                        }
                        pending.extend(paths);
                        if pending.len() > 4096 {
                            *pending = crate::watch::coalesce_changes(std::mem::take(pending));
                        }
                        if pending.len() > 65536 {
                            *pending = options
                                .roots
                                .iter()
                                .cloned()
                                .map(|path| crate::watch::Change {
                                    path,
                                    kind: crate::watch::ChangeKind::Rescan,
                                })
                                .collect();
                        }
                        return Ok(());
                    }
                }
                let tracing = TRACE_FILE.get().is_some();
                let batch_id = if tracing {
                    WATCH_TRACE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
                } else {
                    0
                };
                if tracing {
                    unsafe {
                        trace_note(
                            target as HWND,
                            "watch_wait_write_lock",
                            serde_json::json!({"batch_id":batch_id,"count":paths.len(),"sampled_changes":paths.iter().take(8).map(|change|serde_json::json!({"kind":format!("{:?}",change.kind),"path":change.path.to_string_lossy(),"path_was_lossy":change.path.to_str().is_none()})).collect::<Vec<_>>()}),
                        );
                    }
                }
                let write_wait = tracing.then(Instant::now);
                let result = (|| {
                loop {
                    if shutdown_cancel.load(Ordering::Acquire) {
                        watch_interrupted.store(true, Ordering::Release);
                        return Err("应用正在退出，文件变化尚未确认".to_owned());
                    }
                    match index.try_write() {
                        Ok(index) => return Ok(index),
                        Err(TryLockError::Poisoned(_)) => {
                            return Err("文件变化监测无法取得索引锁。".to_owned());
                        }
                        Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(20)),
                    }
                }
            })()
                .and_then(|mut index| {
                    if tracing {
                        unsafe { trace_note(target as HWND, "watch_acquired_write_lock", serde_json::json!({"batch_id":batch_id,"wait_ms":write_wait.map(|clock|clock.elapsed().as_secs_f64()*1000.0)})); }
                    }
                    let refresh_clock = tracing.then(Instant::now);
                    let before = index.stats.errors;
                    let updated = index
                        .refresh_changes_with_snapshots_cancelable(&paths, &options, &shutdown_cancel)
                        .map_err(|e| format!("更新文件变化失败：{e:#}"));
                    if shutdown_cancel.load(Ordering::Acquire) {
                        watch_interrupted.store(true, Ordering::Release);
                        return Err("应用正在退出，文件变化尚未确认".into());
                    }
                    if tracing {
                        unsafe { trace_note(target as HWND, "watch_refresh_finished", serde_json::json!({"batch_id":batch_id,"refresh_ms":refresh_clock.map(|clock|clock.elapsed().as_secs_f64()*1000.0),"succeeded":updated.is_ok(),"errors_before":before,"errors_after":index.stats.errors})); }
                    }
                    if index.stats.errors != before || updated.is_err() {
                        crate::index_diagnostics::save_snapshot(
                            &diagnostic_dir,
                            &index,
                            "watch-live",
                            &paths,
                            updated.as_ref().err().map(String::as_str),
                        )
                        .map_err(|e| format!("保存索引诊断失败：{e:#}"))?;
                    }
                    let updated = updated.and_then(|value| {
                        if index.stats.errors > before {
                            Err("文件变化未能完整读取，请重新建立索引。".into())
                        } else {
                            Ok(value)
                        }
                    });
                    updated.map(|(impact, snapshots)| WatchUpdate {
                        batch_id,
                        parents: match impact {
                            ChangeImpact::Parents(parents) | ChangeImpact::Direct(parents) => parents
                                .into_iter()
                                .map(|parent| index.directory_path(parent).map(str::to_owned))
                                .collect(),
                            ChangeImpact::Unknown => None,
                        },
                        snapshots: snapshots.map(Box::new),
                        counts: IndexCounts::read(&index),
                    })
                });
                if tracing {
                    unsafe {
                        trace_note(
                            target as HWND,
                            "watch_released_write_lock",
                            serde_json::json!({"batch_id":batch_id,"succeeded":result.is_ok()}),
                        );
                    }
                }
                let failure = result.as_ref().err().cloned();
                if tx.send(UiEvent::Changed(result)).is_ok() {
                    unsafe {
                        PostMessageW(target as HWND, EVENT, 0, 0);
                    }
                }
                match failure {
                    Some(error) => Err(anyhow!(error)),
                    None => Ok(()),
                }
            },
            move |error| {
                if failure_tx.send(UiEvent::WatchFailed(error)).is_ok() {
                    unsafe {
                        PostMessageW(target as HWND, EVENT, 0, 0);
                    }
                }
            },
        ) {
            Ok(watcher) => self.remote_watcher = Some(watcher),
            Err(e) => {
                self.watch_error = Some(format!("无法监测文件变化：{e:#}"));
                unsafe {
                    self.notice(self.watch_error.clone().unwrap_or_default());
                }
            }
        }
    }
    unsafe fn events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                UiEvent::Icons(generation, Some(icons)) if generation == self.icon_generation => unsafe {
                    let list = GetDlgItem(self.hwnd, RESULTS as i32);
                    SendMessageW(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, icons.handle());
                    self.result_icons = Some(icons);
                },
                UiEvent::Icons(_, _) => {}
                UiEvent::Progress(p) if !self.category.applications() => unsafe {
                    self.notice(format!(
                        "正在扫描：文件 {} · 目录 {} · 读取失败 {} 次\n{}",
                        p.files, p.folders, p.errors, p.current
                    ));
                },
                UiEvent::Progress(_) => {}
                UiEvent::Indexed(result, seconds) => {
                    self.indexing = false;
                    self.index_ready = result.is_ok();
                    crate::supervisor::notify_host(
                        crate::supervisor::WORKER_STATE,
                        if self.index_ready { 1 } else { 0 },
                    );
                    if !self.config.watch_changes {
                        self.metadata_session.take();
                    }
                    unsafe {
                        EnableWindow(GetDlgItem(self.hwnd, REBUILD as i32), 1);
                    }
                    match result {
                        Ok(()) => {
                            self.had_index = true;
                            if self.category.applications() {
                                continue;
                            }
                            self.pending_presentation = None;
                            unsafe {
                                KillTimer(self.hwnd, PRESENTATION_RETRY);
                            }
                            self.ids = Arc::new(Vec::new());
                            if let Some(accessibility) = &self.result_accessibility {
                                accessibility.publish(
                                    self.ids.clone(),
                                    self.displayed_revision,
                                    None,
                                );
                            }
                            unsafe {
                                SendMessageW(
                                    GetDlgItem(self.hwnd, RESULTS as i32),
                                    LVM_SETITEMCOUNT,
                                    0,
                                    0,
                                );
                                self.queue_search();
                                self.notice(format!("索引完成 · 用时 {:.2} 秒", seconds));
                            }
                        }
                        Err(e) if !self.category.applications() => unsafe {
                            self.notice(e);
                        },
                        Err(_) => {}
                    }
                }
                UiEvent::Changed(result) => match result {
                    Ok(_) if self.category.applications() => {}
                    Ok(update) => {
                        let query_unchanged = self.index_ready
                            && self
                                .result_scope
                                .as_ref()
                                .is_some_and(|(generation, scope)| {
                                    *generation == self.generation
                                        && !matches!(scope, SearchRefreshScope::Dynamic)
                                });
                        let candidate_relevant = if query_unchanged {
                            update.snapshots.as_ref().and_then(|snapshots| {
                                let options = SearchOptions {
                                    case_sensitive: self.config.case_sensitive,
                                    match_path: self.config.match_path,
                                    regex: self.config.regex,
                                    phonetic: self.config.chinese_phonetic,
                                    files_only: false,
                                    folders_only: self.category == SearchCategory::Folders,
                                    sort: self.effective_sort(),
                                };
                                query::refresh_changes_affect_query(
                                    snapshots,
                                    &unsafe { text(GetDlgItem(self.hwnd, QUERY as i32)) },
                                    &options,
                                    self.category.exe_scope(),
                                )
                                .ok()
                            })
                        } else {
                            None
                        };
                        let skip = query_unchanged
                            && (candidate_relevant == Some(false)
                                || update.parents.as_ref().is_some_and(|parents| {
                                    self.result_scope
                                        .as_ref()
                                        .is_some_and(|(_, scope)| match scope {
                                            SearchRefreshScope::Dynamic => false,
                                            SearchRefreshScope::AnyParent => parents.is_empty(),
                                            SearchRefreshScope::ExactParent(scope) => {
                                                parents.iter().all(|parent| !scope.matches(parent))
                                            }
                                        })
                                }));
                        unsafe {
                            if TRACE_FILE.get().is_some() {
                                trace_note(
                                    self.hwnd,
                                    "watch_search_refresh",
                                    serde_json::json!({"batch_id":update.batch_id,"scheduled":!skip,"affected_parents":update.parents.as_ref().map(Vec::len),"candidate_relevant":candidate_relevant,"candidate_rows":update.snapshots.as_ref().map(|snapshots|[snapshots.before.entries().len(),snapshots.after.entries().len()])}),
                                );
                            }
                            if skip {
                                self.update_index_counts(update.counts);
                            } else {
                                self.schedule_refresh();
                            }
                        }
                    }
                    Err(e) => unsafe {
                        self.index_ready = false;
                        self.watch_error = Some(e.clone());
                        self.notice(e);
                    },
                },
                UiEvent::WatchFailed(error) => {
                    self.index_ready = false;
                    self.watch_error = Some(error.clone());
                    if !self.category.applications() {
                        unsafe { self.notice(error) };
                    }
                }
                UiEvent::Searched(generation, revision, category, result)
                    if generation == self.generation
                        && category == self.category
                        && (category.applications()
                            || revision == self.index_revision.load(Ordering::Acquire)) =>
                {
                    if TRACE_FILE.get().is_some() {
                        unsafe {
                            trace_note(
                                self.hwnd,
                                "search_ui_received",
                                serde_json::json!({"generation":generation,"revision":revision,"succeeded":result.is_ok()}),
                            );
                        }
                    }
                    if !unsafe { self.can_search() } {
                        self.search_dirty = true;
                        continue;
                    }
                    match result {
                        Ok((result, scope, applications)) => {
                            let _operation = crate::supervisor::track_operation(
                                crate::supervisor::WorkerOperation::ApplyResults,
                            );
                            self.displayed_revision = revision;
                            self.displayed_category = category;
                            self.displayed_apps = applications;
                            self.result_scope = Some((generation, scope));
                            self.ids = result.ids;
                            if let Some(accessibility) = &self.result_accessibility {
                                accessibility.publish(
                                    self.ids.clone(),
                                    revision,
                                    self.displayed_apps.clone(),
                                );
                            }
                            unsafe {
                                SendMessageW(
                                    GetDlgItem(self.hwnd, RESULTS as i32),
                                    LVM_SETITEMCOUNT,
                                    self.ids.len(),
                                    0,
                                );
                                InvalidateRect(GetDlgItem(self.hwnd, RESULTS as i32), null(), 1);
                                self.restore_selection();
                                self.invalidate_detail();
                            }
                            if let Some(top) = self.resume_top_row.take() {
                                unsafe {
                                    let list = GetDlgItem(self.hwnd, RESULTS as i32);
                                    let top = top.min(self.ids.len().saturating_sub(1));
                                    let mut item_rect: RECT = zeroed();
                                    if !self.ids.is_empty()
                                        && SendMessageW(
                                            list,
                                            LVM_GETITEMRECT,
                                            0,
                                            (&mut item_rect as *mut RECT) as isize,
                                        ) != 0
                                    {
                                        let old = SendMessageW(list, LVM_GETTOPINDEX, 0, 0).max(0)
                                            as usize;
                                        SendMessageW(
                                            list,
                                            LVM_SCROLL,
                                            0,
                                            (top as isize - old as isize)
                                                * (item_rect.bottom - item_rect.top) as isize,
                                        );
                                    }
                                }
                            }
                            let scanning = if self.indexing && !category.applications() {
                                " · 后台正在更新索引"
                            } else {
                                ""
                            };
                            let index_counts = self
                                .displayed_index()
                                .map(|index| IndexCounts::read(&index));
                            let warning = if category.applications() {
                                String::new()
                            } else {
                                self.watch_error
                                    .as_ref()
                                    .map(|e| format!(" · {e}"))
                                    .unwrap_or_default()
                            };
                            let selection_warning = if self.selection_lost {
                                self.selection_lost = false;
                                " · 上次选择的项目已删除、改名或不在当前结果中，已清除选择"
                            } else {
                                ""
                            };
                            unsafe {
                                let truncated = if result.total > self.ids.len() {
                                    format!(" · 显示 {} 项", self.ids.len())
                                } else {
                                    String::new()
                                };
                                self.show_result_status(ResultStatus {
                                    prefix: format!("找到 {} 项", result.total),
                                    suffix: format!(
                                        "{scanning}{warning}{selection_warning}{truncated}"
                                    ),
                                    counts: index_counts,
                                });
                            }
                            self.presentation_ticket = self.presentation_ticket.wrapping_add(1);
                            let trace_details = if TRACE_FILE.get().is_some() {
                                let cache_stats =
                                    self.displayed_index().map(|index| index.name_order_stats());
                                let details = serde_json::json!({"generation":generation,"revision":revision,"total":result.total,"query":unsafe{text(GetDlgItem(self.hwnd, QUERY as i32))},"category":category.label(),"phonetic":self.config.chinese_phonetic,"cache_stats":cache_stats,"presentation_ticket":self.presentation_ticket,"ids_ptr":Arc::as_ptr(&self.ids) as usize,"ids_len":self.ids.len()});
                                unsafe {
                                    trace_note(
                                        self.hwnd,
                                        "search_results_applied",
                                        details.clone(),
                                    );
                                }
                                Some(details)
                            } else {
                                None
                            };
                            self.pending_presentation = Some(PendingPresentation {
                                ticket: self.presentation_ticket,
                                generation,
                                revision,
                                ids: Arc::clone(&self.ids),
                                status: self.status.clone(),
                                attempts: 0,
                                trace_details,
                            });
                            // The private wake carries no pointer or ticket
                            // supplied by a sender; only App-owned state is used.
                            unsafe {
                                if PostMessageW(self.hwnd, PRESENTATION_FENCE, 0, 0) == 0 {
                                    SetTimer(self.hwnd, PRESENTATION_RETRY, 16, None);
                                }
                            }
                        }
                        Err(error) => unsafe {
                            self.notice(error);
                        },
                    }
                }
                UiEvent::Searched(_, _, _, _) => {}
            }
        }
    }
    unsafe fn selected(&self) -> Option<usize> {
        if self.displayed_category != self.category {
            return None;
        }
        unsafe { self.selected_displayed() }
    }

    unsafe fn selected_displayed(&self) -> Option<usize> {
        if self.displayed_apps.is_none()
            && self.displayed_revision != self.index_revision.load(Ordering::Acquire)
        {
            return None;
        }
        let row = unsafe {
            SendMessageW(
                GetDlgItem(self.hwnd, RESULTS as i32),
                LVM_GETNEXTITEM,
                usize::MAX,
                LVNI_SELECTED as isize,
            )
        };
        if row < 0 {
            None
        } else {
            self.ids.get(row as usize).map(|id| *id as usize)
        }
    }
    unsafe fn select_category(&mut self, category: SearchCategory, request: bool) {
        let previous = self.category;
        let changed = previous != category;
        let labels_changed = previous.applications() != category.applications();
        self.category = category;
        unsafe {
            for (value, id, _, _) in CATEGORY_CONTROLS {
                let button = GetDlgItem(self.hwnd, id as i32);
                let selected = value == category;
                if checked(button) != selected {
                    check(button, selected);
                }
                if changed {
                    InvalidateRect(button, null(), 0);
                }
            }
            if labels_changed
                && let Err(error) = self.update_category_labels(category.applications())
            {
                self.notice(error.to_string());
            }
            if changed && request {
                self.animate_category(previous, category);
                self.queue_search();
            }
        }
    }

    unsafe fn act(&mut self, id: u16) {
        unsafe {
            if let Some(category) = category_for_control(id) {
                self.select_category(category, true);
                return;
            }
            match id {
                SEARCH => self.queue_search(),
                SORT => {
                    let next = match self.effective_sort() {
                        SortOrder::Preferred => SortOrder::Name,
                        SortOrder::Name => SortOrder::Size,
                        SortOrder::Size => SortOrder::Modified,
                        SortOrder::Modified | SortOrder::Path => SortOrder::Preferred,
                    };
                    self.apply_sort(Some(next));
                }
                REBUILD => self.start_index(false),
                SETTINGS => self.show_settings(),
                ABOUT => self.show_about(),
                EXIT => {
                    self.exiting = true;
                    PostMessageW(self.hwnd, WM_CLOSE, 0, 0);
                }
                HIDE => {
                    if self.tray_ok {
                        self.conceal_motion("hide");
                        self.defer_search();
                        trace_note(
                            self.hwnd,
                            "app_hide_intent",
                            serde_json::json!({"reason":"act(HIDE)","action_id":id}),
                        );
                        ShowWindow(self.hwnd, SW_HIDE);
                    } else {
                        self.notice("托盘尚不可用，窗口保持显示；可使用退出按钮关闭应用。".into());
                    }
                }
                CASE | MATCH_PATH | REGEX => {
                    self.config.case_sensitive = checked(GetDlgItem(self.hwnd, CASE as i32));
                    self.config.match_path = checked(GetDlgItem(self.hwnd, MATCH_PATH as i32));
                    self.config.regex = checked(GetDlgItem(self.hwnd, REGEX as i32));
                    match self.config.save(&self.config_dir) {
                        Ok(()) => self.search_settings_error = None,
                        Err(e) => {
                            let message = format!("无法保存搜索设置：{e:#}");
                            self.search_settings_error = Some(message.clone());
                            self.notice(message);
                        }
                    }
                    self.queue_search();
                }
                OPEN | FOLDER | COPY => {
                    let Some(index) = self.selected() else {
                        self.notice("请先在搜索结果中选择一个文件或目录。".into());
                        return;
                    };
                    let applications = self.displayed_category.applications();
                    let (path, location) = {
                        let Some(data) = self.displayed_index() else {
                            self.notice("索引正在更新，请稍后重试。".into());
                            return;
                        };
                        if index >= data.entries().len() {
                            drop(data);
                            self.notice("索引已变化，请重新选择搜索结果。".into());
                            self.queue_search();
                            return;
                        }
                        if data.entries()[index].attributes & 0x8000 != 0 {
                            drop(data);
                            self.notice("项目已变更，请重新选择。".into());
                            self.queue_search();
                            return;
                        }
                        let target = crate::search_category::target(&data, index, applications);
                        let location = match &data {
                            DisplayIndex::Applications(catalog) => {
                                catalog.location(index).map(std::path::Path::to_owned)
                            }
                            DisplayIndex::Files(_) => None,
                        };
                        (target, location)
                    };
                    if id == COPY {
                        match clipboard(self.hwnd, &path.to_string_lossy()) {
                            Ok(()) if applications => {
                                self.notice("应用启动入口已复制到剪贴板。".into())
                            }
                            Ok(()) => self.notice("完整路径已复制到剪贴板。".into()),
                            Err(e) => self.notice(format!("复制路径失败：{e:#}")),
                        }
                    } else {
                        let target = if id == FOLDER && applications {
                            let Some(directory) =
                                location.as_deref().and_then(std::path::Path::parent)
                            else {
                                self.notice(
                                    "此应用使用 Windows 注册的启动入口，可直接打开或复制入口。"
                                        .into(),
                                );
                                return;
                            };
                            directory
                        } else if id == FOLDER {
                            path.parent().unwrap_or(&path)
                        } else {
                            &path
                        };
                        let result = ShellExecuteW(
                            self.hwnd,
                            wide("open").as_ptr(),
                            wide(&target.to_string_lossy()).as_ptr(),
                            null(),
                            null(),
                            SW_SHOWNORMAL,
                        );
                        if result as isize <= 32 {
                            self.notice(format!(
                                "无法打开该项目（系统错误 {}）：{}",
                                result as isize,
                                target.display()
                            ));
                        }
                    }
                }
                HELP => {
                    let help = "Ctrl+F　定位并全选搜索框\n\
                        Enter　执行搜索（搜索框中）\n\
                        Enter　打开选中项（结果列表中）\n\
                        Ctrl+C　复制完整路径（结果列表中）\n\
                        F5　重建索引\n\
                        Ctrl+,　打开设置\n\
                        Ctrl+Q　彻底退出极搜\n\
                        Ctrl+1　按自然名称排序\n\
                        Ctrl+2　按所在目录排序\n\
                        Ctrl+3　按大小排序\n\
                        Ctrl+4　按修改时间排序\n\
                        ← / →　选择排序列（列标题聚焦时）\n\
                        Enter / Space　按所选列排序（列标题聚焦时）\n\
                        F1　查看快捷键";
                    MessageBoxW(
                        self.hwnd,
                        wide(help).as_ptr(),
                        wide("极搜 · 快捷键").as_ptr(),
                        MB_OK | MB_ICONINFORMATION,
                    );
                }
                _ => {}
            }
        }
    }
    unsafe fn add_tray(&mut self) {
        unsafe {
            let mut id: NOTIFYICONIDENTIFIER = zeroed();
            id.cbSize = size_of::<NOTIFYICONIDENTIFIER>() as u32;
            id.hWnd = crate::supervisor::worker_endpoint().map_or(null_mut(), |ep| ep.hwnd as HWND);
            id.uID = 1;
            let mut rect: RECT = zeroed();
            self.tray_ok = Shell_NotifyIconGetRect(&id, &mut rect) == 0;
        }
    }
    unsafe fn show(&mut self) {
        unsafe {
            let clock = TRACE_FILE.get().is_some().then(Instant::now);
            if clock.is_some() {
                trace_note(
                    self.hwnd,
                    "show_enter",
                    serde_json::json!({"search_dirty":self.search_dirty,"had_index":self.had_index}),
                );
            }
            ShowWindow(
                self.hwnd,
                if IsIconic(self.hwnd) != 0 {
                    SW_RESTORE
                } else {
                    SW_SHOW
                },
            );
            if IsWindowVisible(self.hwnd) == 0 {
                ShowWindow(self.hwnd, SW_RESTORE);
            }
            self.layout();
            if let Some(clock) = clock {
                trace_note(
                    self.hwnd,
                    "show_after_restore",
                    serde_json::json!({"elapsed_ms":clock.elapsed().as_secs_f64()*1000.0}),
                );
            }
            SetForegroundWindow(self.hwnd);
            if let Some(clock) = clock {
                trace_note(
                    self.hwnd,
                    "show_after_foreground",
                    serde_json::json!({"elapsed_ms":clock.elapsed().as_secs_f64()*1000.0}),
                );
            }
            SetFocus(GetDlgItem(self.hwnd, QUERY as i32));
            self.reveal_motion();
            self.update_motion_focus();
            if let Some(clock) = clock {
                trace_note(
                    self.hwnd,
                    "show_after_focus",
                    serde_json::json!({"elapsed_ms":clock.elapsed().as_secs_f64()*1000.0}),
                );
            }
            if self.search_dirty {
                self.queue_search();
            }
            if let Some(clock) = clock {
                trace_note(
                    self.hwnd,
                    "show_return",
                    serde_json::json!({"elapsed_ms":clock.elapsed().as_secs_f64()*1000.0}),
                );
            }
        }
    }
    unsafe fn tray_menu(&mut self) {
        unsafe {
            let menu = CreatePopupMenu();
            AppendMenuW(menu, MF_STRING, 1, wide("打开极搜").as_ptr());
            AppendMenuW(menu, MF_STRING, SETTINGS as usize, wide("设置").as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, EXIT as usize, wide("退出极搜").as_ptr());
            let mut point: POINT = zeroed();
            GetCursorPos(&mut point);
            SetForegroundWindow(self.hwnd);
            let command = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                0,
                self.hwnd,
                null(),
            );
            DestroyMenu(menu);
            PostMessageW(self.hwnd, WM_NULL, 0, 0);
            if command == 1 {
                self.show();
            } else if command != 0 {
                self.act(command as u16);
            }
        }
    }
    unsafe fn show_about(&mut self) {
        unsafe {
            self.show();
            if !self.about.is_null() {
                SetForegroundWindow(self.about);
                return;
            }
            if !self.settings.is_null() {
                SetForegroundWindow(self.settings);
                return;
            }
            let s = self.dpi as i32;
            let width = 520 * s / 96;
            let height = 340 * s / 96;
            let (x, y, width, height) = center_rect_on_owner(self.hwnd, width, height);
            let state = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA);
            self.about = CreateWindowExW(
                WS_EX_CONTROLPARENT | WS_EX_DLGMODALFRAME,
                wide(ABOUT_CLASS).as_ptr(),
                wide("极搜 · 关于").as_ptr(),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
                x,
                y,
                width,
                height,
                self.hwnd,
                null_mut(),
                GetModuleHandleW(null()),
                state as *const _,
            );
            if self.about.is_null() {
                self.notice("[错误] 无法打开关于窗口。".into());
                return;
            }
            main_style::apply_window_chrome(self.about, self.high_contrast);
            let dpi_pct = (self.dpi * 100 + 48) / 96;
            let theme_name = match self.config.theme_mode {
                ThemeMode::System => {
                    if main_style::palette().dark {
                        "跟随系统（当前深色）"
                    } else {
                        "跟随系统（当前浅色）"
                    }
                }
                ThemeMode::Light => "浅色",
                ThemeMode::Dark => "深色",
            };
            let font_name = self.active_font_face();
            let info = format!(
                "极搜（QuickSearch）版本：{ver}\r\n\
                 遵循设计规范：澄明原生工具风 0.0.4-p1\r\n\
                 界面与渲染架构：纯原生 Win32 + GDI + SysListView32 虚拟列表 + 双进程休眠\r\n\
                 当前 DPI 读数：{dpi} DPI（{dpi_pct}%，PerMonitorV2）\r\n\
                 当前主题与字体：{theme_name} / {font_name}\r\n\
                 数据目录：{dir}\r\n\
                 本地 MCP 服务：Streamable HTTP（127.0.0.1，--mcp）",
                ver = env!("CARGO_PKG_VERSION"),
                dpi = self.dpi,
                dir = self.config_dir.display(),
            );
            self.child(self.about, "STATIC", &info, 0, ABOUT_TEXT);
            self.child(
                self.about,
                "BUTTON",
                "关闭(&C)",
                WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
                ABOUT_CLOSE,
            );
            self.about_layout(self.about);
            EnableWindow(self.hwnd, 0);
            ShowWindow(self.about, SW_SHOWNORMAL);
            SetFocus(GetDlgItem(self.about, ABOUT_CLOSE as i32));
        }
    }
    unsafe fn about_layout(&self, hwnd: HWND) {
        unsafe {
            let p = |v: i32| v * self.dpi as i32 / 96;
            let mut rect: RECT = zeroed();
            GetClientRect(hwnd, &mut rect);
            MoveWindow(
                GetDlgItem(hwnd, ABOUT_TEXT as i32),
                p(24),
                p(20),
                rect.right - p(48),
                rect.bottom - p(80),
                0,
            );
            MoveWindow(
                GetDlgItem(hwnd, ABOUT_CLOSE as i32),
                rect.right - p(112),
                rect.bottom - p(48),
                p(88),
                p(32),
                0,
            );
            RedrawWindow(
                hwnd,
                null(),
                null_mut(),
                RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN,
            );
        }
    }
    unsafe fn close_about(&mut self) {
        unsafe {
            let hwnd = self.about;
            self.about = null_mut();
            if !hwnd.is_null() {
                DestroyWindow(hwnd);
            }
            EnableWindow(self.hwnd, 1);
            if !self.exiting {
                SetForegroundWindow(self.hwnd);
                SetFocus(GetDlgItem(self.hwnd, ABOUT as i32));
            }
        }
    }
    unsafe fn show_settings(&mut self) {
        unsafe {
            self.show();
            if !self.settings.is_null() {
                SetForegroundWindow(self.settings);
                return;
            }
            if !self.about.is_null() {
                self.close_about();
            }
            let s = self.dpi as i32;
            let width = 700 * s / 96;
            let height = 656 * s / 96;
            let (x, y, width, height) = center_rect_on_owner(self.hwnd, width, height);
            let state = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA);
            self.settings = CreateWindowExW(
                WS_EX_CONTROLPARENT | WS_EX_DLGMODALFRAME,
                wide(SETTINGS_CLASS).as_ptr(),
                wide("极搜 · 设置").as_ptr(),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
                x,
                y,
                width,
                height,
                self.hwnd,
                null_mut(),
                GetModuleHandleW(null()),
                state as *const _,
            );
            if self.settings.is_null() {
                self.notice("[错误] 无法打开设置窗口。".into());
                return;
            }
            main_style::apply_window_chrome(self.settings, self.high_contrast);
            self.create_settings(self.settings);
            EnableWindow(self.hwnd, 0);
            ShowWindow(self.settings, SW_SHOWNORMAL);
            SetFocus(GetDlgItem(self.settings, ROOTS as i32));
        }
    }
    unsafe fn close_settings(&mut self) {
        unsafe {
            let hwnd = self.settings;
            self.settings = null_mut();
            if !hwnd.is_null() {
                DestroyWindow(hwnd);
            }
            EnableWindow(self.hwnd, 1);
            if !self.exiting {
                SetForegroundWindow(self.hwnd);
                SetFocus(GetDlgItem(self.hwnd, SETTINGS as i32));
            }
        }
    }
    unsafe fn create_settings(&mut self, hwnd: HWND) {
        unsafe {
            self.settings_autostart_initial = autostart_enabled();
            self.child(hwnd, "STATIC", "索引目录（用 | 分隔）(&R)", 0, 2101);
            let roots = self
                .config
                .roots
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" | ");
            self.child(
                hwnd,
                "EDIT",
                &roots,
                WS_TABSTOP | ES_AUTOHSCROLL as u32,
                ROOTS,
            );
            self.child(hwnd, "STATIC", "排除目录（用 | 分隔）(&E)", 0, 2102);
            let excluded = self
                .config
                .excluded
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" | ");
            self.child(
                hwnd,
                "EDIT",
                &excluded,
                WS_TABSTOP | ES_AUTOHSCROLL as u32,
                EXCLUDED,
            );
            for (id, label, value) in [
                (HIDDEN, "包含隐藏文件和目录(&I)", self.config.include_hidden),
                (
                    CLOSE_TRAY,
                    "关闭主窗时隐藏到托盘(&T)",
                    self.config.close_to_tray,
                ),
                (START_HIDDEN, "启动时隐藏主窗(&H)", self.config.start_hidden),
                (
                    WATCH,
                    "监测文件变化并更新索引(&W)",
                    self.config.watch_changes,
                ),
                (
                    AUTOSTART,
                    "登录时启动极搜(&A)",
                    self.settings_autostart_initial,
                ),
                (
                    PHONETIC,
                    "启用小鹤双拼和首字母检索(&P)",
                    self.config.chinese_phonetic,
                ),
                (UI_MOTION, "启用界面动效(&M)", self.config.ui_motion),
            ] {
                check(
                    self.child(
                        hwnd,
                        "BUTTON",
                        label,
                        WS_TABSTOP | BS_AUTOCHECKBOX as u32,
                        id,
                    ),
                    value,
                );
            }
            self.child(hwnd, "STATIC", "默认结果排序", 0, DEFAULT_SORT_LABEL);
            for (id, label, sort, group) in [
                (
                    DEFAULT_SORT_PRIORITY,
                    "优先级排序",
                    DefaultSort::Priority,
                    WS_GROUP | WS_TABSTOP,
                ),
                (
                    DEFAULT_SORT_NATURAL,
                    "自然语言排序",
                    DefaultSort::Natural,
                    0,
                ),
            ] {
                check(
                    self.child(hwnd, "BUTTON", label, group | BS_AUTORADIOBUTTON as u32, id),
                    self.config.default_sort == sort,
                );
            }
            self.child(hwnd, "STATIC", "主题模式", WS_GROUP, THEME_LABEL);
            for (id, label, mode, group) in [
                (THEME_SYSTEM, "跟随系统", ThemeMode::System, WS_GROUP | WS_TABSTOP),
                (THEME_LIGHT, "浅色", ThemeMode::Light, 0),
                (THEME_DARK, "深色", ThemeMode::Dark, 0),
            ] {
                check(
                    self.child(hwnd, "BUTTON", label, group | BS_AUTORADIOBUTTON as u32, id),
                    self.config.theme_mode == mode,
                );
            }
            self.child(hwnd, "STATIC", "界面字体", WS_GROUP, FONT_LABEL);
            for (id, label, choice, group) in [
                (FONT_KAI, "方正公文楷体", FontChoice::FzGwKai, WS_GROUP | WS_TABSTOP),
                (FONT_YAHEI, "微软雅黑 UI", FontChoice::MicrosoftYaHei, 0),
            ] {
                check(
                    self.child(hwnd, "BUTTON", label, group | BS_AUTORADIOBUTTON as u32, id),
                    self.config.font_choice == choice,
                );
            }
            self.child(hwnd, "STATIC", "后台休眠等待（秒）(&B)", WS_GROUP, 2112);
            self.child(
                hwnd,
                "EDIT",
                &self.config.background_release_seconds.to_string(),
                WS_TABSTOP | ES_NUMBER as u32,
                BACKGROUND_SECONDS,
            );
            self.child(hwnd, "STATIC", "最小化或托盘休眠等待（秒）(&N)", 0, 2113);
            self.child(
                hwnd,
                "EDIT",
                &self.config.tray_release_seconds.to_string(),
                WS_TABSTOP | ES_NUMBER as u32,
                TRAY_SECONDS,
            );
            self.child(hwnd, "STATIC", "", 0, SETTING_STATUS);
            self.child(
                hwnd,
                "BUTTON",
                "保存并应用(&S)",
                WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
                SAVE,
            );
            self.child(
                hwnd,
                "BUTTON",
                "取消(&C)",
                WS_TABSTOP | BS_PUSHBUTTON as u32,
                CANCEL,
            );
            self.settings_layout(hwnd);
        }
    }
    unsafe fn settings_layout(&self, hwnd: HWND) {
        unsafe {
            let p = |v: i32| v * self.dpi as i32 / 96;
            let mut rect: RECT = zeroed();
            GetClientRect(hwnd, &mut rect);
            let width = rect.right;
            let place = |id: u16, x: i32, y: i32, w: i32, h: i32| {
                MoveWindow(GetDlgItem(hwnd, id as i32), p(x), p(y), w, h, 0);
            };
            place(2101, 20, 16, width - p(40), p(24));
            place(ROOTS, 20, 42, width - p(40), p(30));
            place(2102, 20, 80, width - p(40), p(24));
            place(EXCLUDED, 20, 106, width - p(40), p(30));
            for (i, id) in [HIDDEN, CLOSE_TRAY, START_HIDDEN, WATCH, AUTOSTART]
                .into_iter()
                .enumerate()
            {
                place(id, 20, 146 + i as i32 * 28, width - p(40), p(26));
            }
            place(PHONETIC, 20, 286, p(330), p(26));
            place(UI_MOTION, 372, 286, width - p(392), p(26));
            place(DEFAULT_SORT_LABEL, 20, 328, p(134), p(30));
            place(DEFAULT_SORT_PRIORITY, 163, 326, p(156), p(30));
            place(DEFAULT_SORT_NATURAL, 327, 326, p(180), p(30));
            place(THEME_LABEL, 20, 364, p(134), p(30));
            place(THEME_SYSTEM, 163, 362, p(120), p(30));
            place(THEME_LIGHT, 291, 362, p(92), p(30));
            place(THEME_DARK, 391, 362, p(92), p(30));
            place(FONT_LABEL, 20, 400, p(134), p(30));
            place(FONT_KAI, 163, 398, p(164), p(30));
            place(FONT_YAHEI, 335, 398, p(156), p(30));
            place(2112, 20, 438, p(400), p(30));
            place(BACKGROUND_SECONDS, 450, 438, p(100), p(30));
            place(2113, 20, 476, p(410), p(30));
            place(TRAY_SECONDS, 450, 476, p(100), p(30));
            place(SETTING_STATUS, 20, 514, width - p(40), p(44));
            let y = rect.bottom - p(48);
            MoveWindow(
                GetDlgItem(hwnd, SAVE as i32),
                width - p(272),
                y,
                p(152),
                p(32),
                0,
            );
            MoveWindow(
                GetDlgItem(hwnd, CANCEL as i32),
                width - p(108),
                y,
                p(88),
                p(32),
                0,
            );
            RedrawWindow(
                hwnd,
                null(),
                null_mut(),
                RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN,
            );
        }
    }
    unsafe fn save_settings(&mut self, hwnd: HWND) {
        unsafe {
            let paths = |id: u16| {
                text(GetDlgItem(hwnd, id as i32))
                    .split(['|', '\r', '\n'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .collect::<Vec<_>>()
            };
            let roots = paths(ROOTS);
            let excluded = paths(EXCLUDED);
            let reject = |message: &str| {
                set_text(GetDlgItem(hwnd, SETTING_STATUS as i32), message);
                SetFocus(GetDlgItem(hwnd, ROOTS as i32));
            };
            if roots.is_empty() {
                reject("请至少填写一个有效的索引根目录。");
                return;
            }
            for root in &roots {
                if !root.is_absolute() || !root.is_dir() {
                    reject(&format!(
                        "索引根目录不存在、不是完整路径或无法访问：{}",
                        root.display()
                    ));
                    return;
                }
            }
            if excluded.iter().any(|p| !p.is_absolute()) {
                set_text(
                    GetDlgItem(hwnd, SETTING_STATUS as i32),
                    "排除目录必须使用完整路径。",
                );
                SetFocus(GetDlgItem(hwnd, EXCLUDED as i32));
                return;
            }
            let mut next = self.config.clone();
            next.roots = roots;
            next.excluded = excluded;
            next.include_hidden = checked(GetDlgItem(hwnd, HIDDEN as i32));
            next.close_to_tray = checked(GetDlgItem(hwnd, CLOSE_TRAY as i32));
            next.start_hidden = checked(GetDlgItem(hwnd, START_HIDDEN as i32));
            next.watch_changes = checked(GetDlgItem(hwnd, WATCH as i32));
            next.chinese_phonetic = checked(GetDlgItem(hwnd, PHONETIC as i32));
            next.ui_motion = checked(GetDlgItem(hwnd, UI_MOTION as i32));
            next.default_sort = match (
                checked(GetDlgItem(hwnd, DEFAULT_SORT_PRIORITY as i32)),
                checked(GetDlgItem(hwnd, DEFAULT_SORT_NATURAL as i32)),
            ) {
                (true, false) => DefaultSort::Priority,
                (false, true) => DefaultSort::Natural,
                _ => {
                    set_text(
                        GetDlgItem(hwnd, SETTING_STATUS as i32),
                        "请选择一种默认结果排序。",
                    );
                    SetFocus(GetDlgItem(hwnd, DEFAULT_SORT_PRIORITY as i32));
                    return;
                }
            };
            next.theme_mode = if checked(GetDlgItem(hwnd, THEME_LIGHT as i32)) {
                ThemeMode::Light
            } else if checked(GetDlgItem(hwnd, THEME_DARK as i32)) {
                ThemeMode::Dark
            } else {
                ThemeMode::System
            };
            next.font_choice = if checked(GetDlgItem(hwnd, FONT_YAHEI as i32)) {
                FontChoice::MicrosoftYaHei
            } else {
                FontChoice::FzGwKai
            };
            let indexing_changed = next.roots != self.config.roots
                || next.excluded != self.config.excluded
                || next.include_hidden != self.config.include_hidden;
            if indexing_changed && self.indexing {
                set_text(
                    GetDlgItem(hwnd, SETTING_STATUS as i32),
                    "当前索引仍在建立，请完成后再修改索引范围。",
                );
                return;
            }
            let seconds = |id: u16| {
                text(GetDlgItem(hwnd, id as i32))
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|v| (1..=3600).contains(v))
            };
            let (Some(background), Some(tray)) =
                (seconds(BACKGROUND_SECONDS), seconds(TRAY_SECONDS))
            else {
                set_text(
                    GetDlgItem(hwnd, SETTING_STATUS as i32),
                    "后台与托盘释放等待时间必须是 1 至 3600 秒的整数。",
                );
                SetFocus(GetDlgItem(hwnd, BACKGROUND_SECONDS as i32));
                return;
            };
            next.background_release_seconds = background;
            next.tray_release_seconds = tray;
            let wanted = checked(GetDlgItem(hwnd, AUTOSTART as i32));
            let previous_autostart = (wanted != self.settings_autostart_initial)
                .then(autostart_enabled)
                .filter(|current| *current != wanted);
            if previous_autostart.is_some()
                && let Err(e) = write_autostart(wanted)
            {
                set_text(
                    GetDlgItem(hwnd, SETTING_STATUS as i32),
                    &format!("无法修改登录启动：{e:#}"),
                );
                return;
            }
            if let Err(e) = next.save(&self.config_dir) {
                if let Some(previous) = previous_autostart {
                    let _ = write_autostart(previous);
                }
                set_text(
                    GetDlgItem(hwnd, SETTING_STATUS as i32),
                    &format!("无法保存设置：{e:#}"),
                );
                return;
            }
            let watch_changed = next.watch_changes != self.config.watch_changes;
            let phonetic_changed = next.chinese_phonetic != self.config.chinese_phonetic;
            let sort_changed = next.default_sort != self.config.default_sort;
            let motion_changed = next.ui_motion != self.config.ui_motion;
            let theme_changed = next.theme_mode != self.config.theme_mode;
            let font_changed = next.font_choice != self.config.font_choice;
            self.config = next;
            if motion_changed {
                self.refresh_motion_preference();
            }
            if theme_changed {
                main_style::set_active_theme(self.config.theme_mode);
                main_style::apply_window_chrome(self.hwnd, self.high_contrast);
                self.result_colors(GetDlgItem(self.hwnd, RESULTS as i32));
                RedrawWindow(
                    self.hwnd,
                    null(),
                    null_mut(),
                    RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
                );
            }
            if font_changed {
                self.fonts();
                self.layout();
            }
            self.search_settings_error = None;
            self.close_settings();
            self.notice("[成功] 设置已保存并生效。".into());
            if sort_changed {
                self.sort_override = None;
                set_text(GetDlgItem(self.hwnd, SORT as i32), sort_label(self.effective_sort()));
                if let Err(error) = self.update_sort_presentation(self.effective_sort()) {
                    self.notice(format!("排序设置已保存，但无法刷新列标题：{error:#}"));
                }
            }
            crate::supervisor::notify_host(crate::supervisor::CONFIG_CHANGED, 0);
            // A scope/monitor change must create a new host feed and nonce.
            if indexing_changed || watch_changed {
                return;
            }
            if phonetic_changed || sort_changed {
                self.queue_search();
            }
        }
    }
}

struct InstanceHandle(HANDLE);
impl Drop for InstanceHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn take_pending_header_sort(hwnd: HWND) -> Option<usize> {
    PENDING_HEADER_SORT.with(|pending| {
        let (owner, column) = pending.get()?;
        if owner != hwnd as usize {
            return None;
        }
        pending.set(None);
        (column < 4).then_some(column)
    })
}

unsafe fn defer_header_sort(hwnd: HWND, column: usize) {
    if column >= 4 {
        return;
    }
    let wake = PENDING_HEADER_SORT.with(|pending| {
        let wake = pending
            .get()
            .is_none_or(|(owner, _)| owner != hwnd as usize);
        pending.set(Some((hwnd as usize, column)));
        wake
    });
    unsafe {
        trace_note(
            hwnd,
            "sort_intent_deferred",
            serde_json::json!({"column":column}),
        );
        if wake {
            // Even if a modal message pump consumes this wake while App is
            // still borrowed, the outer pump drains the retained single slot
            // before its next blocking GetMessage. Never repost in a loop.
            PostMessageW(hwnd, HEADER_SORT_WAKE, 0, 0);
        }
    }
}
fn path_key(path: &std::path::Path) -> String {
    lexical_key(&path.canonicalize().unwrap_or_else(|_| path.to_owned()))
}
fn lexical_key(path: &std::path::Path) -> String {
    path.to_string_lossy()
        .trim_start_matches("\\\\?\\")
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\")
        .to_lowercase()
}
unsafe extern "system" fn font_child(hwnd: HWND, param: LPARAM) -> i32 {
    unsafe {
        SendMessageW(hwnd, WM_SETFONT, param as usize, 1);
    }
    1
}
/// DefWindowProc can synchronously send WM_CLOSE/WM_DESTROY and other messages.
/// Release the UI state before delegating so those messages retain our behavior.
unsafe fn default_window_proc(
    app: std::cell::RefMut<'_, App>,
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    drop(app);
    unsafe { DefWindowProcW(hwnd, message, w, l) }
}
unsafe fn trace_note(hwnd: HWND, kind: &str, details: serde_json::Value) {
    let Some(path) = TRACE_FILE.get() else {
        return;
    };
    unsafe {
        let row = serde_json::json!({"sequence":TRACE_SEQUENCE.fetch_add(1,Ordering::Relaxed),"time_unix_ms":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis(),"monotonic_ns":TRACE_CLOCK.get_or_init(Instant::now).elapsed().as_nanos(),"process_id":std::process::id(),"thread_id":windows_sys::Win32::System::Threading::GetCurrentThreadId(),"hwnd":hwnd as usize,"kind":kind,"visible_on_receipt":IsWindowVisible(hwnd)!=0,"details":details});
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            && let Ok(mut bytes) = serde_json::to_vec(&row)
        {
            bytes.push(b'\n');
            let _ = file.write_all(&bytes);
        }
    }
}

/// Opt-in only: copy notification scalars during their synchronous lifetime.
/// No App access, pitem dereference, display callbacks, or pointer reposting.
unsafe fn trace_header_notification(
    surface: &str,
    receiver: HWND,
    owner: HWND,
    message: u32,
    l: LPARAM,
    borrow_rejected: bool,
) {
    if TRACE_FILE.get().is_none() || message != WM_NOTIFY || l == 0 {
        return;
    }
    unsafe {
        let header = &*(l as *const NMHDR);
        let (name, item, subitem, button) = match header.code {
            LVN_COLUMNCLICK => {
                let info = &*(l as *const NMLISTVIEW);
                (
                    "LVN_COLUMNCLICK",
                    Some(info.iItem),
                    Some(info.iSubItem),
                    None,
                )
            }
            HDN_ITEMCLICKA => {
                let info = &*(l as *const NMHEADERA);
                ("HDN_ITEMCLICKA", Some(info.iItem), None, Some(info.iButton))
            }
            HDN_ITEMCLICKW | HDN_ITEMKEYDOWN => {
                let info = &*(l as *const NMHEADERW);
                let name = if header.code == HDN_ITEMCLICKW {
                    "HDN_ITEMCLICKW"
                } else {
                    "HDN_ITEMKEYDOWN"
                };
                (name, Some(info.iItem), None, Some(info.iButton))
            }
            _ => return,
        };
        trace_note(
            receiver,
            "header_notify",
            serde_json::json!({"surface":surface,"message":"WM_NOTIFY","owner_main_hwnd":owner as usize,"receiver_hwnd":receiver as usize,"hwnd_from":header.hwndFrom as usize,"source_parent_hwnd":GetParent(header.hwndFrom) as usize,"id_from":header.idFrom,"code":header.code,"code_signed":header.code as i32,"notification":name,"i_item":item,"i_subitem":subitem,"button_raw":button,"focus_hwnd":GetFocus() as usize,"borrow_rejected":borrow_rejected}),
        );
    }
}

unsafe extern "system" fn header_diag_list_subclass(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    subclass: usize,
    owner: usize,
) -> LRESULT {
    unsafe {
        trace_header_notification("listview", hwnd, owner as HWND, message, l, false);
        if message == WM_NCDESTROY {
            RemoveWindowSubclass(hwnd, Some(header_diag_list_subclass), subclass);
        }
        DefSubclassProc(hwnd, message, w, l)
    }
}

unsafe extern "system" fn header_diag_input_subclass(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    subclass: usize,
    owner: usize,
) -> LRESULT {
    unsafe {
        let name = match message {
            WM_LBUTTONDOWN => Some("WM_LBUTTONDOWN"),
            WM_LBUTTONUP => Some("WM_LBUTTONUP"),
            WM_KEYDOWN => Some("WM_KEYDOWN"),
            WM_CHAR => Some("WM_CHAR"),
            _ => None,
        };
        if let Some(name) = name {
            trace_note(
                hwnd,
                "header_input",
                serde_json::json!({"message":name,"message_number":message,"owner_main_hwnd":owner,"parent_hwnd":GetParent(hwnd) as usize,"control_id":GetDlgCtrlID(hwnd),"wparam":w,"lparam":l,"focus_hwnd":GetFocus() as usize}),
            );
        }
        if message == WM_NCDESTROY {
            RemoveWindowSubclass(hwnd, Some(header_diag_input_subclass), subclass);
        }
        DefSubclassProc(hwnd, message, w, l)
    }
}
/// Opt-in diagnostics only. The payload records incoming native values before
/// borrowing App, so nested window messages never contend with the state guard.
unsafe fn trace_window_message(surface: &str, hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) {
    let Some(path) = TRACE_FILE.get() else {
        return;
    };
    let message_name = match message {
        WM_SYSCOMMAND => "WM_SYSCOMMAND",
        WM_COMMAND => "WM_COMMAND",
        WM_CLOSE => "WM_CLOSE",
        WM_SHOWWINDOW => "WM_SHOWWINDOW",
        WM_STYLECHANGING => "WM_STYLECHANGING",
        WM_STYLECHANGED => "WM_STYLECHANGED",
        WM_WINDOWPOSCHANGING => "WM_WINDOWPOSCHANGING",
        WM_WINDOWPOSCHANGED => "WM_WINDOWPOSCHANGED",
        WM_SIZE => "WM_SIZE",
        _ => return,
    };
    unsafe {
        let mut row = serde_json::json!({"sequence":TRACE_SEQUENCE.fetch_add(1,Ordering::Relaxed),"time_unix_ms":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis(),"surface":surface,"process_id":std::process::id(),"thread_id":windows_sys::Win32::System::Threading::GetCurrentThreadId(),"hwnd":hwnd as usize,"message":message_name,"message_number":message,"wparam":w,"wparam_signed":w as isize,"lparam":l,"visible_on_receipt":IsWindowVisible(hwnd)!=0});
        if message == WM_SYSCOMMAND {
            let command = (w as u32) & 0xfff0;
            let name = match command {
                SC_SIZE => "SC_SIZE",
                SC_MOVE => "SC_MOVE",
                SC_MINIMIZE => "SC_MINIMIZE",
                SC_MAXIMIZE => "SC_MAXIMIZE",
                SC_RESTORE => "SC_RESTORE",
                SC_CLOSE => "SC_CLOSE",
                _ => "other",
            };
            row["system_command"] = serde_json::json!({"value":command,"name":name});
        }
        if message == WM_COMMAND {
            row["command"] = serde_json::json!({"id":w&0xffff,"notification":(w>>16)&0xffff,"sender_hwnd":l as usize});
        }
        if (message == WM_WINDOWPOSCHANGING || message == WM_WINDOWPOSCHANGED) && l != 0 {
            let position = &*(l as *const WINDOWPOS);
            row["window_position"] = serde_json::json!({"flags":position.flags,"x":position.x,"y":position.y,"cx":position.cx,"cy":position.cy,"insert_after":position.hwndInsertAfter as usize});
        }
        if (message == WM_STYLECHANGING || message == WM_STYLECHANGED) && l != 0 {
            let style = &*(l as *const STYLESTRUCT);
            row["style"] =
                serde_json::json!({"old":style.styleOld,"new":style.styleNew,"index":w as isize});
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            && let Ok(mut bytes) = serde_json::to_vec(&row)
        {
            bytes.push(b'\n');
            let _ = file.write_all(&bytes);
        }
    }
}
unsafe fn complete_presentation(hwnd: HWND, ptr: *mut RefCell<App>) -> LRESULT {
    unsafe {
        KillTimer(hwnd, PRESENTATION_RETRY);
        if crate::presentation::active(hwnd) {
            SetTimer(hwnd, PRESENTATION_RETRY, 16, None);
            return 0;
        }
        let ticket = {
            let Ok(mut app) = (*ptr).try_borrow_mut() else {
                SetTimer(hwnd, PRESENTATION_RETRY, 16, None);
                return 0;
            };
            let Some(ticket) = app.pending_presentation.clone() else {
                return 0;
            };
            if app.exiting
                || !app.can_search()
                || ticket.generation != app.generation
                || ticket.revision != app.displayed_revision
                || (!app.displayed_category.applications()
                    && ticket.revision != app.index_revision.load(Ordering::Acquire))
                || !Arc::ptr_eq(&ticket.ids, &app.ids)
                || ticket.status != app.status
            {
                app.pending_presentation = None;
                return 0;
            }
            ticket
        };
        // This scope holds neither App nor Index. Native owner-data paints
        // can reenter window_proc and obtain real cell values normally.
        let list = GetDlgItem(hwnd, RESULTS as i32);
        let status = GetDlgItem(hwnd, STATUS as i32);
        let _operation =
            crate::supervisor::track_operation(crate::supervisor::WorkerOperation::DrawResult);
        let completion = crate::presentation::redraw(
            hwnd,
            list,
            status,
            ticket.ids.len(),
            TRACE_FILE.get().is_some(),
        );
        if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != ptr as isize {
            return 0;
        }
        let mut app = match (*ptr).try_borrow_mut() {
            Ok(app) => app,
            Err(_) => {
                SetTimer(hwnd, PRESENTATION_RETRY, 16, None);
                return 0;
            }
        };
        if app
            .pending_presentation
            .as_ref()
            .is_none_or(|pending| pending.ticket != ticket.ticket)
        {
            return 0;
        }
        if app.exiting
            || !app.can_search()
            || ticket.generation != app.generation
            || ticket.revision != app.displayed_revision
            || (!app.displayed_category.applications()
                && ticket.revision != app.index_revision.load(Ordering::Acquire))
            || !Arc::ptr_eq(&ticket.ids, &app.ids)
            || ticket.status != app.status
        {
            app.pending_presentation = None;
            return 0;
        }
        if !completion.completed {
            let pending = app.pending_presentation.as_mut().expect("绘制票据已核验");
            pending.attempts = pending.attempts.saturating_add(1);
            let delay = 16u32 << pending.attempts.saturating_sub(1).min(3);
            drop(app);
            if TRACE_FILE.get().is_some() {
                trace_note(
                    hwnd,
                    "search_presentation_deferred",
                    serde_json::json!({"ticket":ticket.ticket,"generation":ticket.generation,"revision":ticket.revision,"retry_ms":delay,"render_completion":completion}),
                );
            }
            SetTimer(hwnd, PRESENTATION_RETRY, delay, None);
            return 0;
        }
        let current_ids_ptr = Arc::as_ptr(&app.ids) as usize;
        app.pending_presentation = None;
        if let Some(counts) = app.deferred_index_counts.take() {
            app.update_index_counts(counts);
        }
        drop(app);
        if let Some(mut details) = ticket.trace_details
            && let Ok(mut render) = serde_json::to_value(completion)
        {
            render["contract"] = "quicksearch.win32-paint-dwm.v1".into();
            render["ticket"] = ticket.ticket.into();
            render["ordinary_path"] = true.into();
            render["identity_match"] = true.into();
            render["status_match"] = true.into();
            render["generation"] = ticket.generation.into();
            render["revision"] = ticket.revision.into();
            render["query"] = details["query"].clone();
            render["ids_ptr"] = (Arc::as_ptr(&ticket.ids) as usize).into();
            render["current_ids_ptr"] = current_ids_ptr.into();
            render["ids_len"] = ticket.ids.len().into();
            render["main_hwnd"] = (hwnd as usize).into();
            render["list_hwnd"] = (list as usize).into();
            render["status_hwnd"] = (status as usize).into();
            render["iconic"] = false.into();
            details["render_completion"] = render;
            trace_note(hwnd, "search_presented", details);
        }
        if let Ok(mut app) = (*ptr).try_borrow_mut()
            && app.generation == ticket.generation
        {
            app.animate_result(ticket.generation);
        }
        0
    }
}

// Native controls can request their colors synchronously while App is borrowed
// by SetWindowText or layout. Keep their palette independent of that borrow.
unsafe fn native_control_color(
    message: u32,
    dc: HDC,
    control: HWND,
    settings: bool,
) -> Option<LRESULT> {
    if !matches!(
        message,
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLOREDIT
    ) {
        return None;
    }
    unsafe {
        if main_style::high_contrast() {
            SetTextColor(dc, GetSysColor(COLOR_WINDOWTEXT));
            SetBkColor(dc, GetSysColor(COLOR_WINDOW));
            return Some(GetSysColorBrush(COLOR_WINDOW) as isize);
        }
        let p = main_style::palette();
        let background = if settings {
            if message == WM_CTLCOLOREDIT {
                p.bg_control
            } else {
                p.bg_surface
            }
        } else if message == WM_CTLCOLOREDIT {
            p.bg_control
        } else {
            match GetDlgCtrlID(control) as u16 {
                RESULTS_LABEL | QUERY => p.bg_surface,
                _ => p.bg_canvas,
            }
        };
        SetTextColor(dc, p.text_primary);
        SetBkColor(dc, background);
        Some(main_style::brush(dc, background) as isize)
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if let Some(color) = native_control_color(message, w as HDC, l as HWND, false) {
            return color;
        }
        if message == CONTROL && TRACE_FILE.get().is_some() {
            trace_note(hwnd, "control_received", serde_json::json!({"command":w}));
        }
        trace_window_message("main", hwnd, message, w, l);
        trace_header_notification("main", hwnd, hwnd, message, l, false);
        if message == HEADER_SORT && (w >= 4 || l != 0) {
            return 0;
        }
        if message == WM_NCCREATE {
            let create = &*(l as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            (*(create.lpCreateParams as *mut RefCell<App>))
                .borrow_mut()
                .hwnd = hwnd;
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RefCell<App>;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, message, w, l);
        }
        if message == PRESENTATION_FENCE || (message == WM_TIMER && w == PRESENTATION_RETRY) {
            // No external message carries a pointer, generation or data to use.
            return complete_presentation(hwnd, ptr);
        }
        let query_focus_message = message == WM_COMMAND
            && (w & 0xffff) as u16 == QUERY
            && matches!((w >> 16) as u32, EN_SETFOCUS | EN_KILLFOCUS)
            && l as HWND == GetDlgItem(hwnd, QUERY as i32);
        let Ok(mut app) = (*ptr).try_borrow_mut() else {
            if message == EVENT || (message == WM_TIMER && w == EVENT_RETRY) {
                // Modal/native callbacks may pump this wake while another
                // App operation is still borrowed. The channel owns the
                // event; retain a bounded timer wake rather than losing it.
                SetTimer(hwnd, EVENT_RETRY, 20, None);
                return 0;
            }
            if message == WM_NOTIFY {
                crate::presentation::notification_unavailable(hwnd);
            }
            trace_header_notification("main", hwnd, hwnd, message, l, true);
            if message == HEADER_SORT {
                defer_header_sort(hwnd, w);
                return 0;
            }
            if query_focus_message {
                PostMessageW(hwnd, MOTION_FOCUS, 0, 0);
                return 0;
            }
            return DefWindowProcW(hwnd, message, w, l);
        };
        if message == app.taskbar_created {
            app.add_tray();
            return 0;
        }
        match message {
            WM_CREATE => match app.create_controls() {
                Ok(()) => 0,
                Err(error) => {
                    app.startup_error = Some(format!("无法初始化极搜窗口：{error:#}"));
                    -1
                }
            },
            HEADER_SORT => {
                app.sort_by_column(w);
                0
            }
            HEADER_SORT_WAKE => {
                if let Some(column) = take_pending_header_sort(hwnd) {
                    app.sort_by_column(column);
                }
                0
            }
            WM_SIZE => {
                app.layout();
                if w as u32 == SIZE_MINIMIZED {
                    app.conceal_motion("minimized");
                    app.defer_search();
                } else {
                    app.reveal_motion();
                    if app.search_dirty && app.can_search() {
                        app.queue_search();
                    }
                }
                0
            }
            WM_SHOWWINDOW => {
                if w == 0 {
                    app.conceal_motion("hide");
                    app.defer_search();
                } else {
                    app.reveal_motion();
                }
                default_window_proc(app, hwnd, message, w, l)
            }
            WM_ACTIVATE => {
                if (w & 0xffff) as u32 == WA_INACTIVE {
                    app.cancel_motion("inactive");
                } else {
                    app.reveal_motion();
                    app.update_motion_focus();
                }
                default_window_proc(app, hwnd, message, w, l)
            }
            WM_GETMINMAXINFO => {
                let info = &mut *(l as *mut MINMAXINFO);
                info.ptMinTrackSize = POINT {
                    x: app.scale(MIN_MAIN_WIDTH),
                    y: app.scale(MIN_MAIN_HEIGHT),
                };
                0
            }
            WM_DPICHANGED => {
                app.cancel_motion("dpi_changed");
                app.dpi = (w & 0xffff) as u32;
                let rect = &*(l as *const RECT);
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                app.fonts();
                app.layout();
                app.load_result_icons();
                0
            }
            WM_SETTINGCHANGE | WM_SYSCOLORCHANGE => {
                app.high_contrast = main_style::high_contrast();
                main_style::set_active_theme(app.config.theme_mode);
                app.refresh_motion_preference();
                main_style::apply_window_chrome(hwnd, app.high_contrast);
                if !app.settings.is_null() {
                    main_style::apply_window_chrome(app.settings, app.high_contrast);
                }
                if !app.about.is_null() {
                    main_style::apply_window_chrome(app.about, app.high_contrast);
                }
                app.result_colors(GetDlgItem(hwnd, RESULTS as i32));
                RedrawWindow(
                    hwnd,
                    null(),
                    null_mut(),
                    RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
                );
                default_window_proc(app, hwnd, message, w, l)
            }
            WM_SYSCOMMAND if w & 0xfff0 == SC_HIDE_TO_TRAY => {
                app.act(HIDE);
                0
            }
            WM_SYSCOMMAND if w & 0xfff0 == SC_DEFAULT_SORT => {
                app.apply_sort(None);
                0
            }
            WM_LBUTTONDOWN => {
                let mut client: RECT = zeroed();
                GetClientRect(hwnd, &mut client);
                let point = POINT {
                    x: l as i16 as i32,
                    y: (l >> 16) as i16 as i32,
                };
                if PtInRect(&app.query_frame(client.right), point) != 0 {
                    SetFocus(GetDlgItem(hwnd, QUERY as i32));
                    return 0;
                }
                default_window_proc(app, hwnd, message, w, l)
            }
            WM_COMMAND => {
                let id = (w & 0xffff) as u16;
                let code = ((w >> 16) & 0xffff) as u16;
                if query_focus_message {
                    app.update_motion_focus();
                } else if id == QUERY && code == EN_CHANGE as u16 {
                    app.pending_presentation = None;
                    KillTimer(hwnd, PRESENTATION_RETRY);
                    app.generation = app.generation.wrapping_add(1);
                    app.search_epoch.store(app.generation, Ordering::Release);
                    app.search_dirty = true;
                    SetTimer(hwnd, DEBOUNCE, 150, None);
                } else if code == BN_CLICKED as u16 {
                    app.act(id);
                }
                0
            }
            MOTION_FOCUS => {
                app.update_motion_focus();
                0
            }
            WM_TIMER if w == MOTION_FRAME => {
                app.motion_tick();
                0
            }
            WM_TIMER if w == DEBOUNCE => {
                app.queue_search();
                0
            }
            WM_TIMER if w == CHANGE_REFRESH => {
                KillTimer(hwnd, CHANGE_REFRESH);
                app.change_timer_active = false;
                if app.search_dirty {
                    app.queue_search();
                }
                0
            }
            EVENT => {
                KillTimer(hwnd, EVENT_RETRY);
                app.events();
                0
            }
            WM_TIMER if w == EVENT_RETRY => {
                KillTimer(hwnd, EVENT_RETRY);
                app.events();
                0
            }
            WM_TIMER if w == 32 => {
                if crate::supervisor::validate_worker_owner(&app.config_dir).is_err() {
                    app.exiting = true;
                    PostMessageW(hwnd, WM_CLOSE, 0, 0);
                }
                0
            }
            CONTROL => {
                match w {
                    0 => {}
                    2 => app.show_settings(),
                    4 => {
                        if app.indexing
                            || !app.settings.is_null()
                            || windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(
                                hwnd,
                            ) == 0
                        {
                            crate::supervisor::notify_host(crate::supervisor::WORKER_ASLEEP, 0);
                            return 0;
                        }
                        app.hibernating = true;
                        app.exiting = true;
                        app.defer_search();
                        PostMessageW(hwnd, WM_CLOSE, 0, 0);
                    }
                    5 => {
                        app.exiting = true;
                        app.defer_search();
                        PostMessageW(hwnd, WM_CLOSE, 0, 0);
                    }
                    3 => {
                        app.exiting = true;
                        app.defer_search();
                        PostMessageW(hwnd, WM_CLOSE, 0, 0);
                    }
                    6 => match AppConfig::load(&app.config_dir) {
                        Ok(config) => {
                            app.config = config;
                            app.settings_autostart_initial = autostart_enabled();
                            if !app.settings.is_null() {
                                app.close_settings();
                            }
                            app.defer_search();
                            app.notice("设置已从外部更新。".into());
                        }
                        Err(error) => {
                            app.notice(format!("无法读取外部更新后的设置：{error:#}"));
                        }
                    },
                    7 => app.act(HIDE),
                    _ => app.show(),
                }
                0
            }
            WM_NOTIFY if l != 0 => {
                let header = &*(l as *const NMHDR);
                if header.code == NM_CUSTOMDRAW && !app.high_contrast {
                    use main_style::Button;
                    let style = match header.idFrom as u16 {
                        SEARCH => Some(Button::Primary),
                        OPEN => Some(Button::Outline),
                        SORT | REBUILD | HELP | SETTINGS | ABOUT | FOLDER | COPY => {
                            Some(Button::Secondary)
                        }
                        id => category_for_control(id)
                            .map(|category| Button::Category(category == app.category)),
                    };
                    if let Some(style) = style {
                        let draw = &*(l as *const NMCUSTOMDRAW);
                        if draw.dwDrawStage == CDDS_PREPAINT {
                            let level = app.animated_button_level(header.idFrom as u16, draw);
                            main_style::draw_button(draw, style, app.font, app.dpi, level);
                            return CDRF_SKIPDEFAULT as LRESULT;
                        }
                        return CDRF_DODEFAULT as LRESULT;
                    }
                }
                if header.idFrom == RESULTS as usize {
                    match header.code {
                        LVN_ITEMCHANGED => {
                            let info = &*(l as *const NMLISTVIEW);
                            if info.uChanged & LVIF_STATE != 0 {
                                app.capture_selection();
                                app.invalidate_detail();
                            }
                            0
                        }
                        LVN_GETDISPINFOW => {
                            let info = &mut *(l as *mut NMLVDISPINFOW);
                            let text_requested = info.item.mask & LVIF_TEXT != 0
                                && !info.item.pszText.is_null()
                                && info.item.cchTextMax > 0;
                            let icon_requested = info.item.mask & LVIF_IMAGE != 0
                                && info.item.iSubItem == 0
                                && app.result_icons.is_some();
                            let row = info.item.iItem as usize;
                            let mut value = None;
                            if info.item.mask & LVIF_IMAGE != 0 {
                                info.item.iImage = I_IMAGENONE;
                            }
                            if (text_requested || icon_requested)
                                && let Some(&id) = app.ids.get(row)
                                && let Some(index) = app.displayed_index()
                            {
                                let id = id as usize;
                                if text_requested {
                                    value = result_cell_text(
                                        &index,
                                        id,
                                        info.item.iSubItem,
                                        app.displayed_category.applications(),
                                    );
                                }
                                if icon_requested && let Some(entry) = index.entries().get(id) {
                                    info.item.iImage = ResultIcons::index(
                                        index.name(id),
                                        entry.attributes & 0x10 != 0,
                                    );
                                }
                            }
                            if text_requested {
                                let value = value.unwrap_or_default();
                                let encoded = wide(&value);
                                let n = encoded
                                    .len()
                                    .saturating_sub(1)
                                    .min(info.item.cchTextMax as usize - 1);
                                crate::presentation::cell_serviced(
                                    hwnd,
                                    row,
                                    info.item.iSubItem,
                                    n > 0,
                                );
                                std::ptr::copy_nonoverlapping(
                                    encoded.as_ptr(),
                                    info.item.pszText,
                                    n,
                                );
                                *info.item.pszText.add(n) = 0;
                            } else if info.item.mask & LVIF_TEXT != 0 {
                                crate::presentation::notification_unavailable(hwnd);
                            }
                            0
                        }
                        LVN_ITEMACTIVATE => {
                            app.act(OPEN);
                            0
                        }
                        LVN_COLUMNCLICK => {
                            let info = &*(l as *const NMLISTVIEW);
                            if (0..4).contains(&info.iSubItem) {
                                app.sort_by_column(info.iSubItem as usize);
                            }
                            0
                        }
                        _ => default_window_proc(app, hwnd, message, w, l),
                    }
                } else {
                    default_window_proc(app, hwnd, message, w, l)
                }
            }
            TRAY => {
                match l as u32 {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_SELECT | NIN_KEYSELECT => app.show(),
                    WM_RBUTTONUP | WM_CONTEXTMENU => app.tray_menu(),
                    _ => {}
                }
                0
            }
            WM_ERASEBKGND => {
                app.paint_main_background(w as HDC);
                if app.motion.timer_running {
                    app.motion.paints = app.motion.paints.saturating_add(1);
                }
                1
            }
            WM_DRAWITEM => {
                let draw = &*(l as *const DRAWITEMSTRUCT);
                if draw.CtlID == DETAIL_PANEL as u32 {
                    app.paint_detail(draw.hDC, draw.rcItem);
                    return 1;
                }
                default_window_proc(app, hwnd, message, w, l)
            }
            WM_CLOSE => {
                if !app.settings.is_null() && !app.exiting {
                    SetForegroundWindow(app.settings);
                } else if app.config.close_to_tray && app.tray_ok && !app.exiting {
                    app.conceal_motion("hide");
                    app.defer_search();
                    trace_note(
                        hwnd,
                        "app_hide_intent",
                        serde_json::json!({"reason":"WM_CLOSE close_to_tray"}),
                    );
                    ShowWindow(hwnd, SW_HIDE);
                } else {
                    let session = app.capture_session();
                    if let Err(e) = crate::supervisor::write_session(&app.config_dir, &session) {
                        app.exiting = false;
                        app.hibernating = false;
                        app.notice(format!("无法保存窗口状态，已暂缓休眠或退出：{e:#}"));
                        crate::supervisor::notify_host(crate::supervisor::WORKER_ASLEEP, 0);
                        return 0;
                    }
                    app.hibernate_empty_sort = if app.hibernating {
                        app.empty_name_sort(&session.query)
                    } else {
                        None
                    };
                    if !app.hibernating {
                        app.shutdown_cancel.store(true, Ordering::Release);
                    }
                    app.defer_search();
                    drop(app);
                    DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                app.pending_presentation = None;
                KillTimer(hwnd, PRESENTATION_RETRY);
                app.exiting = true;
                app.cancel_motion("close");
                app.cancel.store(true, Ordering::Release);
                app.close_about();
                app.close_settings();
                PostQuitMessage(0);
                0
            }
            WM_NCDESTROY => {
                let _ = take_pending_header_sort(hwnd);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                default_window_proc(app, hwnd, message, w, l)
            }
            _ => default_window_proc(app, hwnd, message, w, l),
        }
    }
}
unsafe extern "system" fn settings_proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if let Some(color) = native_control_color(message, w as HDC, l as HWND, true) {
            return color;
        }
        trace_window_message("settings", hwnd, message, w, l);
        if message == WM_NCCREATE {
            let create = &*(l as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RefCell<App>;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, message, w, l);
        }
        let Ok(mut app) = (*ptr).try_borrow_mut() else {
            return DefWindowProcW(hwnd, message, w, l);
        };
        match message {
            WM_SIZE => {
                app.settings_layout(hwnd);
                0
            }
            WM_COMMAND => {
                match (w & 0xffff) as u16 {
                    SAVE => app.save_settings(hwnd),
                    CANCEL => {
                        app.close_settings();
                    }
                    _ => {}
                }
                0
            }
            WM_ERASEBKGND => {
                let mut r: RECT = zeroed();
                GetClientRect(hwnd, &mut r);
                if app.high_contrast {
                    FillRect(w as HDC, &r, GetSysColorBrush(COLOR_WINDOW));
                } else {
                    main_style::fill(w as HDC, r, main_style::palette().bg_surface);
                }
                1
            }
            WM_CLOSE => {
                app.close_settings();
                0
            }
            WM_DESTROY => {
                app.settings = null_mut();
                EnableWindow(app.hwnd, 1);
                if !app.exiting {
                    SetForegroundWindow(app.hwnd);
                    SetFocus(GetDlgItem(app.hwnd, SETTINGS as i32));
                }
                0
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                default_window_proc(app, hwnd, message, w, l)
            }
            _ => default_window_proc(app, hwnd, message, w, l),
        }
    }
}
unsafe extern "system" fn about_proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if let Some(color) = native_control_color(message, w as HDC, l as HWND, true) {
            return color;
        }
        if message == WM_NCCREATE {
            let create = &*(l as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RefCell<App>;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, message, w, l);
        }
        let Ok(mut app) = (*ptr).try_borrow_mut() else {
            return DefWindowProcW(hwnd, message, w, l);
        };
        match message {
            WM_SIZE => {
                app.about_layout(hwnd);
                0
            }
            WM_COMMAND => {
                if (w & 0xffff) as u16 == ABOUT_CLOSE {
                    app.close_about();
                }
                0
            }
            WM_ERASEBKGND => {
                let mut r: RECT = zeroed();
                GetClientRect(hwnd, &mut r);
                if app.high_contrast {
                    FillRect(w as HDC, &r, GetSysColorBrush(COLOR_WINDOW));
                } else {
                    main_style::fill(w as HDC, r, main_style::palette().bg_surface);
                }
                1
            }
            WM_CLOSE => {
                app.close_about();
                0
            }
            WM_DESTROY => {
                app.about = null_mut();
                EnableWindow(app.hwnd, 1);
                if !app.exiting {
                    SetForegroundWindow(app.hwnd);
                    SetFocus(GetDlgItem(app.hwnd, ABOUT as i32));
                }
                0
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                default_window_proc(app, hwnd, message, w, l)
            }
            _ => default_window_proc(app, hwnd, message, w, l),
        }
    }
}
unsafe fn clipboard(hwnd: HWND, value: &str) -> Result<()> {
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return Err(anyhow!("剪贴板暂被其他程序占用，请重试"));
        }
        let value = wide(value);
        let memory = GlobalAlloc(GMEM_MOVEABLE, value.len() * 2);
        if memory.is_null() {
            CloseClipboard();
            return Err(anyhow!("无法分配剪贴板内存"));
        }
        let target = GlobalLock(memory);
        if target.is_null() {
            GlobalFree(memory);
            CloseClipboard();
            return Err(anyhow!("无法写入剪贴板内存"));
        }
        std::ptr::copy_nonoverlapping(value.as_ptr(), target.cast::<u16>(), value.len());
        GlobalUnlock(memory);
        if EmptyClipboard() == 0 || SetClipboardData(13, memory).is_null() {
            GlobalFree(memory);
            CloseClipboard();
            return Err(anyhow!("Windows 未接受剪贴板内容"));
        }
        CloseClipboard();
        Ok(())
    }
}
pub(crate) fn result_cell_text(
    index: &Index,
    id: usize,
    column: i32,
    applications: bool,
) -> Option<String> {
    let entry = index.entries().get(id)?;
    if entry.attributes & 0x8000 != 0 {
        return None;
    }
    Some(match column {
        0 => index.name(id).to_owned(),
        1 => index.parent_path(id).to_owned(),
        2 if applications => "应用程序".into(),
        2 if entry.attributes & 0x10 != 0 => "目录".into(),
        2 => format_size(index.entry_size(id)),
        3 => format_utc(u64::from(entry.modified)),
        _ => return None,
    })
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024. * 1024.))
    } else {
        format!("{:.2} GiB", bytes as f64 / (1024. * 1024. * 1024.))
    }
}
fn format_utc(seconds: u64) -> String {
    if seconds == 0 {
        return "—".into();
    }
    // Gregorian civil date conversion, Unix epoch; no locale or time-zone ambiguity.
    let z = seconds as i64 / 86400 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        seconds / 3600 % 24,
        seconds / 60 % 60
    )
}

//! GUI 生命周期内的只读元数据辅助进程；不安装服务，只返回元数据，不请求/返回文件正文。
use crate::engine::ScanOptions;
use crate::ntfs::{JournalCursor, JournalReplay};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Metadata {
    pub name: String,
    pub attributes: u32,
    pub size: u64,
    pub modified: u64,
    pub links: u32,
}

#[derive(Serialize, Deserialize)]
enum Request {
    Metadata(PathBuf),
    DirectoryBegin(PathBuf),
    DirectoryNext,
    HardLinks(PathBuf),
    ReplayOffline(Vec<JournalCursor>),
    Quit,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Metadata(Metadata),
    DirectoryPage { entries: Vec<Metadata>, done: bool },
    HardLinks(Vec<PathBuf>),
    ReplayOffline(JournalReplay),
    Error { code: Option<i32>, message: String },
    ReservedNamespace { file_reference: u64 },
    Ack,
}

#[derive(Debug)]
struct ReservedNamespace {
    file_reference: u64,
}
impl std::fmt::Display for ReservedNamespace {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "已由FRN {:016X}确认是NTFS保留元数据命名空间",
            self.file_reference
        )
    }
}
impl std::error::Error for ReservedNamespace {}
pub(crate) fn is_reserved_namespace(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.is::<ReservedNamespace>())
}

impl Reply {
    fn error(error: io::Error) -> Self {
        Self::Error {
            code: error.raw_os_error(),
            message: error.to_string(),
        }
    }
    fn into_result(self) -> io::Result<Self> {
        match self {
            Self::Error { code, message } => {
                Err(code.map_or_else(|| io::Error::other(message), io::Error::from_raw_os_error))
            }
            Self::ReservedNamespace { file_reference } => {
                Err(io::Error::other(ReservedNamespace { file_reference }))
            }
            reply => Ok(reply),
        }
    }
}

#[cfg(windows)]
pub use platform::{Session, replay_offline, run_worker};

#[cfg(windows)]
pub(crate) use platform::{enumerate, hard_links, metadata};

#[cfg(not(windows))]
pub struct Session;
#[cfg(not(windows))]
impl Session {
    pub fn start(_: &ScanOptions, _: &Path) -> Result<Self> {
        anyhow::bail!("当前系统不支持管理员元数据辅助进程")
    }
}
#[cfg(not(windows))]
pub fn run_worker(_: &str, _: u32, _: u64, _: &ScanOptions, _: &Path) -> Result<()> {
    anyhow::bail!("当前系统不支持管理员元数据辅助进程")
}

#[cfg(not(windows))]
pub fn replay_offline(_: &[JournalCursor]) -> io::Result<JournalReplay> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "当前系统不支持 NTFS 变更日志回放",
    ))
}

#[cfg(windows)]
mod platform {
    use super::*;
    use anyhow::{Context, ensure};
    use std::{
        mem::{size_of, zeroed},
        ptr,
        sync::{Arc, Mutex, Weak},
        time::{SystemTime, UNIX_EPOCH},
    };
    use windows_sys::Win32::{
        Foundation::*,
        Storage::FileSystem::*,
        System::{IO::*, Pipes::*, Threading::*},
        UI::{Shell::*, WindowsAndMessaging::SW_HIDE},
    };

    const FRAME_LIMIT: usize = 1024 * 1024;
    const REQUEST_TIMEOUT: u32 = 5000;
    const JOURNAL_CURSOR_LIMIT: usize = 26;
    static CLIENT: Mutex<Weak<Mutex<Client>>> = Mutex::new(Weak::new());

    struct Handle(HANDLE);
    // Kernel handle ownership may cross threads; operations are serialized by
    // Client's mutex and no raw application pointer enters the protocol.
    unsafe impl Send for Handle {}
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }
    fn now() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    }
    fn created(process: HANDLE) -> io::Result<u64> {
        let (mut a, mut b, mut c, mut d) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        if unsafe { GetProcessTimes(process, &mut a, &mut b, &mut c, &mut d) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((u64::from(a.dwHighDateTime) << 32) | u64::from(a.dwLowDateTime))
    }
    fn image(process: HANDLE) -> io::Result<PathBuf> {
        let mut buf = vec![0u16; 32768];
        let mut length = buf.len() as u32;
        if unsafe { QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut length) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(PathBuf::from(
            String::from_utf16(&buf[..length as usize]).map_err(io::Error::other)?,
        ))
    }
    fn event() -> io::Result<Handle> {
        let h = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if h.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Handle(h))
        }
    }
    fn await_io(
        pipe: HANDLE,
        operation: &OVERLAPPED,
        peer: HANDLE,
        timeout: u32,
    ) -> io::Result<u32> {
        let handles = [operation.hEvent, peer];
        let result = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout) };
        if result != WAIT_OBJECT_0 {
            // Preserve the wait failure before cancellation changes LastError.
            let wait_error = (result == WAIT_FAILED).then(io::Error::last_os_error);
            unsafe {
                CancelIoEx(pipe, operation);
            }
            // OVERLAPPED and its buffer must remain alive until cancellation
            // completes; a named-pipe operation is always cancellable.
            let mut ignored = 0;
            unsafe {
                GetOverlappedResult(pipe, operation, &mut ignored, 1);
            }
            return Err(if let Some(error) = wait_error {
                error
            } else if result == WAIT_TIMEOUT {
                io::Error::new(io::ErrorKind::TimedOut, "元数据辅助进程响应超时")
            } else if result == WAIT_OBJECT_0 + 1 {
                io::Error::new(io::ErrorKind::BrokenPipe, "元数据辅助进程或所属窗口已退出")
            } else {
                io::Error::other(format!("等待元数据连接返回未知状态：{result:#x}"))
            });
        }
        let mut bytes = 0;
        if unsafe { GetOverlappedResult(pipe, operation, &mut bytes, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(bytes)
    }
    fn transfer(
        pipe: HANDLE,
        peer: HANDLE,
        buf: &mut [u8],
        read: bool,
        timeout: u32,
    ) -> io::Result<()> {
        let event = event()?;
        let mut offset = 0;
        while offset < buf.len() {
            let mut operation = OVERLAPPED {
                hEvent: event.0,
                ..unsafe { zeroed() }
            };
            unsafe {
                ResetEvent(event.0);
            }
            let mut bytes = 0;
            let ok = unsafe {
                if read {
                    ReadFile(
                        pipe,
                        buf[offset..].as_mut_ptr(),
                        (buf.len() - offset) as u32,
                        &mut bytes,
                        &mut operation,
                    )
                } else {
                    WriteFile(
                        pipe,
                        buf[offset..].as_ptr(),
                        (buf.len() - offset) as u32,
                        &mut bytes,
                        &mut operation,
                    )
                }
            };
            if ok == 0 {
                let code = unsafe { GetLastError() };
                if code != ERROR_IO_PENDING {
                    return Err(io::Error::from_raw_os_error(code as i32));
                }
                bytes = match await_io(pipe, &operation, peer, timeout) {
                    Err(error) if offset != 0 && error.kind() == io::ErrorKind::TimedOut => {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "元数据响应不完整",
                        ));
                    }
                    result => result?,
                };
            }
            if bytes == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "元数据连接已关闭",
                ));
            }
            offset += bytes as usize;
        }
        Ok(())
    }
    fn write_frame<T: Serialize>(pipe: HANDLE, peer: HANDLE, value: &T) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
        if bytes.len() > FRAME_LIMIT {
            return Err(io::Error::other("元数据消息超过容量上限"));
        }
        transfer(
            pipe,
            peer,
            &mut (bytes.len() as u32).to_le_bytes(),
            false,
            REQUEST_TIMEOUT,
        )?;
        transfer(pipe, peer, &mut bytes, false, REQUEST_TIMEOUT)
    }
    fn read_frame<T: serde::de::DeserializeOwned>(pipe: HANDLE, peer: HANDLE) -> io::Result<T> {
        read_frame_with_timeout(pipe, peer, REQUEST_TIMEOUT)
    }
    fn read_frame_with_timeout<T: serde::de::DeserializeOwned>(
        pipe: HANDLE,
        peer: HANDLE,
        timeout: u32,
    ) -> io::Result<T> {
        let mut length = [0; 4];
        transfer(pipe, peer, &mut length, true, timeout)?;
        let length = u32::from_le_bytes(length) as usize;
        if length == 0 || length > FRAME_LIMIT {
            return Err(io::Error::other("元数据消息长度无效"));
        }
        let mut bytes = vec![0; length];
        transfer(pipe, peer, &mut bytes, true, timeout).map_err(|error| {
            if error.kind() == io::ErrorKind::TimedOut {
                // A complete header already started this frame. Even zero
                // payload bytes cannot be retried as an idle/new header.
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    format!("元数据帧正文不完整：{error}"),
                )
            } else {
                error
            }
        })?;
        serde_json::from_slice(&bytes).map_err(io::Error::other)
    }
    struct Client {
        pipe: Handle,
        process: Handle,
        failed: bool,
    }
    impl Client {
        fn request(&mut self, request: &Request) -> io::Result<Reply> {
            if self.failed {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "元数据会话已中断，请重新建立索引监测",
                ));
            }
            let reply = write_frame(self.pipe.0, self.process.0, request)
                .and_then(|()| read_frame::<Reply>(self.pipe.0, self.process.0));
            match reply {
                Ok(reply) => reply.into_result(),
                Err(error) => {
                    // A partial/timed-out frame must never be consumed as the
                    // response for a subsequent path. Close this exact pipe.
                    self.failed = true;
                    unsafe {
                        CloseHandle(self.pipe.0);
                    }
                    self.pipe.0 = ptr::null_mut();
                    Err(error)
                }
            }
        }
    }
    pub struct Session {
        client: Arc<Mutex<Client>>,
    }
    impl Session {
        pub fn start(options: &ScanOptions, data_dir: &Path) -> Result<Self> {
            crate::engine::prepare_path_keys()?;
            ensure!(!options.roots.is_empty(), "元数据读取范围不能为空");
            let guid = unsafe { windows::Win32::System::Com::CoCreateGuid() }
                .context("无法建立元数据会话标识")?;
            let pipe_name = format!(r"\\.\pipe\QuickSearchMetadata-{}-{guid:?}", std::process::id());
            let pipe_wide = wide(&pipe_name);
            let pipe = unsafe {
                CreateNamedPipeW(
                    pipe_wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    65536,
                    65536,
                    0,
                    ptr::null(),
                )
            };
            ensure!(
                pipe != INVALID_HANDLE_VALUE,
                "无法创建元数据连接：{}",
                io::Error::last_os_error()
            );
            let pipe = Handle(pipe);
            let current = unsafe { GetCurrentProcess() };
            let owner_created = created(current)?;
            let executable = std::env::current_exe()?;
            let error_file = data_dir.join(format!(
                "metadata-broker-error-{}-{owner_created}.txt",
                std::process::id()
            ));
            let args = [
                "--metadata-broker".to_owned(),
                "--data-dir".into(),
                data_dir.to_string_lossy().into_owned(),
                "--error-file".into(),
                error_file.to_string_lossy().into_owned(),
                "--broker-pipe".into(),
                pipe_name,
                "--owner-pid".into(),
                std::process::id().to_string(),
                "--owner-created".into(),
                owner_created.to_string(),
                "--roots-json".into(),
                serde_json::to_string(&options.roots)?,
                "--excluded-json".into(),
                serde_json::to_string(&options.excluded)?,
            ];
            let parameters = wide(
                &args
                    .iter()
                    .map(|arg| crate::elevation::quote_argument(arg))
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            let executable_wide = wide(&executable.to_string_lossy());
            let verb = wide("runas");
            let mut launch: SHELLEXECUTEINFOW = unsafe { zeroed() };
            launch.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
            launch.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
            launch.lpVerb = verb.as_ptr();
            launch.lpFile = executable_wide.as_ptr();
            launch.lpParameters = parameters.as_ptr();
            launch.nShow = SW_HIDE;
            if unsafe { ShellExecuteExW(&mut launch) } == 0 {
                return Err(io::Error::last_os_error()).context("无法启动管理员元数据辅助进程");
            }
            ensure!(!launch.hProcess.is_null(), "未取得元数据辅助进程句柄");
            let process = Handle(launch.hProcess);
            let connect_event = event()?;
            let mut operation = OVERLAPPED {
                hEvent: connect_event.0,
                ..unsafe { zeroed() }
            };
            if unsafe { ConnectNamedPipe(pipe.0, &mut operation) } == 0 {
                match unsafe { GetLastError() } {
                    ERROR_PIPE_CONNECTED => {}
                    ERROR_IO_PENDING => {
                        await_io(pipe.0, &operation, process.0, REQUEST_TIMEOUT)
                            .context("元数据辅助进程未就绪")?;
                    }
                    code => {
                        return Err(io::Error::from_raw_os_error(code as i32))
                            .context("连接元数据辅助进程失败");
                    }
                }
            }
            let mut client_pid = 0;
            ensure!(
                unsafe { GetNamedPipeClientProcessId(pipe.0, &mut client_pid) } != 0
                    && client_pid == unsafe { GetProcessId(process.0) },
                "元数据连接进程身份不匹配"
            );
            ensure!(
                crate::engine::path_key(&image(process.0)?.to_string_lossy())
                    == crate::engine::path_key(&executable.to_string_lossy()),
                "元数据辅助程序路径不匹配"
            );
            let client = Arc::new(Mutex::new(Client {
                pipe,
                process,
                failed: false,
            }));
            *CLIENT
                .lock()
                .map_err(|_| anyhow::anyhow!("元数据会话锁不可用"))? = Arc::downgrade(&client);
            Ok(Self { client })
        }
    }
    impl Drop for Session {
        fn drop(&mut self) {
            if let Ok(mut registered) = CLIENT.lock()
                && registered.ptr_eq(&Arc::downgrade(&self.client))
            {
                *registered = Weak::new();
            }
            if let Ok(mut client) = self.client.lock() {
                let _ = client.request(&Request::Quit);
                if unsafe { WaitForSingleObject(client.process.0, 2000) } == WAIT_TIMEOUT {
                    // Only the exact child handle we launched may be stopped.
                    unsafe {
                        TerminateProcess(client.process.0, 1);
                        WaitForSingleObject(client.process.0, 2000);
                    }
                }
            }
        }
    }
    fn connection() -> Option<Arc<Mutex<Client>>> {
        CLIENT.lock().ok()?.upgrade()
    }
    pub fn replay_offline(cursors: &[JournalCursor]) -> io::Result<JournalReplay> {
        check_journal_cursors(cursors)?;
        let connection = connection()
            .ok_or_else(|| io::Error::other("元数据辅助进程尚未连接，无法回放 NTFS 变更日志"))?;
        match connection
            .lock()
            .map_err(|_| io::Error::other("元数据会话锁不可用"))?
            .request(&Request::ReplayOffline(cursors.to_vec()))?
        {
            Reply::ReplayOffline(value) => Ok(value),
            _ => Err(io::Error::other("NTFS 变更日志回放响应类型无效")),
        }
    }
    fn check_journal_cursors(cursors: &[JournalCursor]) -> io::Result<()> {
        if cursors.is_empty() || cursors.len() > JOURNAL_CURSOR_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "NTFS 变更日志回放卷数无效",
            ));
        }
        Ok(())
    }
    pub(crate) fn metadata(path: &Path) -> Option<io::Result<Metadata>> {
        let connection = connection()?;
        Some((|| match connection
            .lock()
            .map_err(|_| io::Error::other("元数据会话锁不可用"))?
            .request(&Request::Metadata(path.to_owned()))?
        {
            Reply::Metadata(value) => Ok(value),
            _ => Err(io::Error::other("元数据响应类型无效")),
        })())
    }
    pub(crate) fn hard_links(path: &Path) -> Option<io::Result<Vec<PathBuf>>> {
        let connection = connection()?;
        Some((|| match connection
            .lock()
            .map_err(|_| io::Error::other("元数据会话锁不可用"))?
            .request(&Request::HardLinks(path.to_owned()))?
        {
            Reply::HardLinks(value) => Ok(value),
            _ => Err(io::Error::other("硬链接响应类型无效")),
        })())
    }
    pub(crate) fn enumerate(
        path: &Path,
        visitor: &mut dyn FnMut(&Metadata) -> Result<()>,
    ) -> Option<Result<()>> {
        let connection = connection()?;
        Some((|| {
            let mut client = connection
                .lock()
                .map_err(|_| anyhow::anyhow!("元数据会话锁不可用"))?;
            let mut request = Request::DirectoryBegin(path.to_owned());
            loop {
                match client.request(&request)? {
                    Reply::DirectoryPage { entries, done } => {
                        for entry in &entries {
                            visitor(entry)?;
                        }
                        if done {
                            return Ok(());
                        }
                        request = Request::DirectoryNext;
                    }
                    _ => anyhow::bail!("目录枚举响应类型无效"),
                }
            }
        })())
    }

    struct Directory {
        handle: HANDLE,
        first: Option<WIN32_FIND_DATAW>,
        done: bool,
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            unsafe {
                FindClose(self.handle);
            }
        }
    }
    impl Directory {
        fn begin(path: &Path) -> io::Result<Self> {
            let (_, attributes, _, _, _) = crate::engine::metadata_fields_actual_name_local(path)?;
            if attributes & FILE_ATTRIBUTE_DIRECTORY == 0
                || attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "辅助进程不能枚举非目录或跟随目录重解析点",
                ));
            }
            let path = crate::engine::long_wide(&path.join("*"));
            let mut data = WIN32_FIND_DATAW::default();
            let handle = unsafe {
                FindFirstFileExW(
                    path.as_ptr(),
                    FindExInfoBasic,
                    &mut data as *mut _ as *mut _,
                    FindExSearchNameMatch,
                    ptr::null(),
                    0,
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                handle,
                first: Some(data),
                done: false,
            })
        }
        fn page(&mut self) -> io::Result<Reply> {
            let mut entries = Vec::new();
            while entries.len() < 128 && !self.done {
                let data = if let Some(data) = self.first.take() {
                    data
                } else {
                    let mut data = WIN32_FIND_DATAW::default();
                    if unsafe { FindNextFileW(self.handle, &mut data) } == 0 {
                        let code = unsafe { GetLastError() };
                        if code == ERROR_NO_MORE_FILES {
                            self.done = true;
                            break;
                        }
                        return Err(io::Error::from_raw_os_error(code as i32));
                    }
                    data
                };
                let length = data
                    .cFileName
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(data.cFileName.len());
                let name =
                    String::from_utf16(&data.cFileName[..length]).map_err(io::Error::other)?;
                if name == "." || name == ".." {
                    continue;
                }
                let ticks = (u64::from(data.ftLastWriteTime.dwHighDateTime) << 32)
                    | u64::from(data.ftLastWriteTime.dwLowDateTime);
                entries.push(Metadata {
                    name,
                    attributes: data.dwFileAttributes,
                    size: if data.dwFileAttributes & 0x10 != 0 {
                        0
                    } else {
                        (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow)
                    },
                    modified: (ticks / 10_000_000).saturating_sub(11_644_473_600),
                    links: 0,
                });
            }
            Ok(Reply::DirectoryPage {
                entries,
                done: self.done,
            })
        }
    }

    #[repr(C)]
    struct Memory {
        cb: u32,
        faults: u32,
        peak_ws: usize,
        ws: usize,
        peak_paged: usize,
        paged: usize,
        peak_nonpaged: usize,
        nonpaged: usize,
        pagefile: usize,
        peak_pagefile: usize,
        private: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn K32GetProcessMemoryInfo(process: HANDLE, counters: *mut Memory, size: u32) -> i32;
    }
    fn resources() -> serde_json::Value {
        let process = unsafe { GetCurrentProcess() };
        let mut memory: Memory = unsafe { zeroed() };
        memory.cb = size_of::<Memory>() as u32;
        let memory_ok =
            unsafe { K32GetProcessMemoryInfo(process, &mut memory, size_of::<Memory>() as u32) }
                != 0;
        let (mut a, mut b, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let times_ok =
            unsafe { GetProcessTimes(process, &mut a, &mut b, &mut kernel, &mut user) } != 0;
        let cpu = ((u64::from(kernel.dwHighDateTime) << 32) | u64::from(kernel.dwLowDateTime))
            + ((u64::from(user.dwHighDateTime) << 32) | u64::from(user.dwLowDateTime));
        serde_json::json!({"cpu_ms":times_ok.then_some(cpu as f64/10000.0),"private_bytes":memory_ok.then_some(memory.private),"working_set_bytes":memory_ok.then_some(memory.ws),"native_peak_working_set_bytes":memory_ok.then_some(memory.peak_ws)})
    }
    fn replace_status_snapshot(source: &Path, target: &Path) -> io::Result<()> {
        let source = wide(&source.to_string_lossy());
        let target = wide(&target.to_string_lossy());
        let mut retries = 0;
        loop {
            if unsafe {
                MoveFileExW(
                    source.as_ptr(),
                    target.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            } != 0
            {
                return Ok(());
            }
            // Capture immediately; sleep/formatting must not overwrite it.
            let error = io::Error::last_os_error();
            if !matches!(error.raw_os_error(), Some(5 | 32 | 33)) || retries == 20 {
                return Err(error);
            }
            retries += 1;
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
    fn persist(data_dir: &Path, report: &mut serde_json::Value) -> Result<()> {
        report["last_updated_unix_ms"] = serde_json::json!(now());
        report["resources"] = resources();
        let temporary = data_dir.join(format!(".metadata-broker-{}.tmp", std::process::id()));
        std::fs::write(&temporary, serde_json::to_vec_pretty(report)?)?;
        replace_status_snapshot(&temporary, &data_dir.join("last-metadata-broker.json"))
            .context("无法保存元数据辅助进程状态")
    }
    fn allowed(path: &Path, roots: &[String], excluded: &[String]) -> bool {
        let text = path.to_string_lossy();
        if !path.is_absolute()
            || text.starts_with(r"\\")
            || path
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            return false;
        }
        let key = crate::engine::path_key(&text);
        let inside = |parent: &String| {
            key == *parent
                || key
                    .strip_prefix(parent)
                    .is_some_and(|tail| tail.starts_with('\\'))
        };
        roots.iter().any(inside) && !excluded.iter().any(inside)
    }
    #[derive(Debug, PartialEq, Eq)]
    enum AncestryStep {
        Continue,
        Stop,
        Reserved(u64),
    }
    fn classify_ancestor_volume(
        bound: &mut Option<u32>,
        volume: u32,
        reference: u64,
    ) -> AncestryStep {
        if let Some(expected) = *bound {
            if expected != volume {
                return AncestryStep::Stop;
            }
        } else {
            *bound = Some(volume);
        }
        let segment = reference & 0x0000_ffff_ffff_ffff;
        if segment == 5 {
            AncestryStep::Stop
        } else if segment < 16 {
            AncestryStep::Reserved(reference)
        } else {
            AncestryStep::Continue
        }
    }
    fn reserved_ancestor(path: &Path) -> io::Result<Option<u64>> {
        let mut bound_volume = None;
        for ancestor in path.ancestors() {
            let name = crate::engine::long_wide(ancestor);
            let file = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    FILE_READ_ATTRIBUTES,
                    7,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    ptr::null_mut(),
                )
            };
            if file == INVALID_HANDLE_VALUE {
                continue;
            }
            let file = Handle(file);
            let mut information = BY_HANDLE_FILE_INFORMATION::default();
            if unsafe { GetFileInformationByHandle(file.0, &mut information) } == 0 {
                continue;
            }
            if bound_volume.is_none() {
                let mut filesystem = [0u16; 32];
                if unsafe {
                    GetVolumeInformationByHandleW(
                        file.0,
                        ptr::null_mut(),
                        0,
                        ptr::null_mut(),
                        ptr::null_mut(),
                        ptr::null_mut(),
                        filesystem.as_mut_ptr(),
                        filesystem.len() as u32,
                    )
                } == 0
                {
                    continue;
                }
                let length = filesystem
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(filesystem.len());
                if String::from_utf16_lossy(&filesystem[..length]) != "NTFS" {
                    return Ok(None);
                }
            }
            let reference = (u64::from(information.nFileIndexHigh) << 32)
                | u64::from(information.nFileIndexLow);
            match classify_ancestor_volume(
                &mut bound_volume,
                information.dwVolumeSerialNumber,
                reference,
            ) {
                AncestryStep::Reserved(reference) => return Ok(Some(reference)),
                AncestryStep::Stop => return Ok(None),
                AncestryStep::Continue => {}
            }
        }
        Ok(None)
    }

    pub fn run_worker(
        pipe_name: &str,
        owner_pid: u32,
        owner_created: u64,
        options: &ScanOptions,
        data_dir: &Path,
    ) -> Result<()> {
        ensure!(
            unsafe { IsUserAnAdmin() } != 0,
            "元数据辅助进程需要管理员读取权限"
        );
        ensure!(
            pipe_name.starts_with(&format!(r"\\.\pipe\QuickSearchMetadata-{owner_pid}-")),
            "元数据连接名称无效"
        );
        crate::engine::prepare_path_keys()?;
        let owner = unsafe {
            OpenProcess(
                SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                owner_pid,
            )
        };
        ensure!(!owner.is_null(), "所属窗口进程不存在");
        let owner = Handle(owner);
        ensure!(
            created(owner.0)? == owner_created,
            "所属窗口进程创建时间不符"
        );
        let executable = std::env::current_exe()?;
        ensure!(
            crate::engine::path_key(&image(owner.0)?.to_string_lossy())
                == crate::engine::path_key(&executable.to_string_lossy()),
            "所属窗口程序身份不符"
        );
        let pipe_wide = wide(pipe_name);
        let pipe = unsafe {
            CreateFileW(
                pipe_wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        ensure!(
            pipe != INVALID_HANDLE_VALUE,
            "无法连接所属窗口元数据通道：{}",
            io::Error::last_os_error()
        );
        let pipe = Handle(pipe);
        let mut server_pid = 0;
        ensure!(
            unsafe { GetNamedPipeServerProcessId(pipe.0, &mut server_pid) } != 0
                && server_pid == owner_pid,
            "元数据通道所属进程不符"
        );
        let roots: Vec<_> = options
            .roots
            .iter()
            .map(|p| std::path::absolute(p).map(|p| crate::engine::path_key(&p.to_string_lossy())))
            .collect::<io::Result<_>>()?;
        let excluded: Vec<_> = options
            .excluded
            .iter()
            .map(|p| std::path::absolute(p).map(|p| crate::engine::path_key(&p.to_string_lossy())))
            .collect::<io::Result<_>>()?;
        ensure!(!roots.is_empty(), "元数据读取范围不能为空");
        let mut scope = crate::ntfs::backup_privilege::Scope::start();
        let mut report = serde_json::json!({"schema":"quicksearch.metadata-broker.v1","helper_pid":std::process::id(),"helper_created_filetime":created(unsafe {GetCurrentProcess()})?,"helper_executable":executable,"owner_pid":owner_pid,"owner_created_filetime":owner_created,"roots":options.roots,"excluded":options.excluded,"started_unix_ms":now(),"requests_total":0u64,"metadata_requests":0u64,"directory_pages":0u64,"hard_link_requests":0u64,"successful_requests":0u64,"failed_requests":0u64,"reserved_namespace_requests":0u64,"last_reserved_proof":null,"status":"ready","exit_reason":null,"backup_privilege":scope.report()});
        persist(data_dir, &mut report)?;
        let mut last_write = std::time::Instant::now();
        let mut directory: Option<Directory> = None;
        let exit_reason = loop {
            let request: Request = match read_frame(pipe.0, owner.0) {
                Ok(request) => request,
                Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                    persist(data_dir, &mut report)?;
                    last_write = std::time::Instant::now();
                    continue;
                }
                Err(error) => break format!("连接关闭：{error}"),
            };
            if matches!(request, Request::Quit) {
                let _ = write_frame(pipe.0, owner.0, &Reply::Ack);
                break "所属窗口正常关闭会话".to_owned();
            }
            let requested_path = match &request {
                Request::Metadata(path)
                | Request::DirectoryBegin(path)
                | Request::HardLinks(path) => Some(path),
                _ => None,
            };
            let result = if requested_path.is_some_and(|path| !allowed(path, &roots, &excluded)) {
                Err(io::Error::from_raw_os_error(5))
            } else if let Some(path) = requested_path
                && let Some(file_reference) = reserved_ancestor(path)?
            {
                report["reserved_namespace_requests"] = serde_json::json!(
                    report["reserved_namespace_requests"].as_u64().unwrap_or(0) + 1
                );
                report["last_reserved_proof"] = serde_json::json!({"path":path,"file_reference":file_reference,"record_segment":file_reference & 0x0000_ffff_ffff_ffff});
                Ok(Reply::ReservedNamespace { file_reference })
            } else {
                match request {
                    Request::Metadata(path) => {
                        report["metadata_requests"] =
                            serde_json::json!(report["metadata_requests"].as_u64().unwrap() + 1);
                        let local = crate::engine::metadata_fields_actual_name_local(&path);
                        let metadata = match local {
                            Err(original) if original.raw_os_error() == Some(5) => {
                                report["ntfs_metadata_fallback_requests"] = serde_json::json!(
                                    report["ntfs_metadata_fallback_requests"]
                                        .as_u64()
                                        .unwrap_or(0)
                                        + 1
                                );
                                match crate::ntfs::metadata_by_exact_record(&path) {
                                    Ok(value) => {
                                        report["last_ntfs_metadata_fallback"] = serde_json::json!({
                                            "path":path.to_string_lossy(), "success":true,
                                            "original_os_error":5, "proof":value.proof,
                                            "actual_name":value.name, "attributes":value.attributes,
                                            "size":value.size, "modified":value.modified, "links":value.links,
                                        });
                                        Ok((
                                            value.name,
                                            value.attributes,
                                            value.size,
                                            value.modified,
                                            value.links,
                                        ))
                                    }
                                    Err(error) => {
                                        report["last_ntfs_metadata_fallback"] = serde_json::json!({
                                            "path":path.to_string_lossy(), "success":false,
                                            "original_os_error":5, "fallback_error":error.to_string(),
                                        });
                                        Err(original)
                                    }
                                }
                            }
                            result => result,
                        };
                        metadata.map(|(name, attributes, size, modified, links)| {
                            Reply::Metadata(Metadata {
                                name,
                                attributes,
                                size,
                                modified,
                                links,
                            })
                        })
                    }
                    Request::HardLinks(path) => {
                        report["hard_link_requests"] =
                            serde_json::json!(report["hard_link_requests"].as_u64().unwrap() + 1);
                        crate::engine::hard_link_paths_local(&path).map(|mut paths| {
                            paths.retain(|path| allowed(path, &roots, &excluded));
                            Reply::HardLinks(paths)
                        })
                    }
                    Request::DirectoryBegin(path) => {
                        directory = None;
                        match Directory::begin(&path) {
                            Ok(value) => {
                                directory = Some(value);
                                directory.as_mut().unwrap().page()
                            }
                            Err(error) if error.raw_os_error() == Some(2) => {
                                Ok(Reply::DirectoryPage {
                                    entries: Vec::new(),
                                    done: true,
                                })
                            }
                            Err(error) => Err(error),
                        }
                    }
                    Request::DirectoryNext => directory
                        .as_mut()
                        .ok_or_else(|| io::Error::other("没有正在进行的目录枚举"))
                        .and_then(Directory::page),
                    Request::ReplayOffline(cursors) => {
                        report["offline_replay_requests"] = serde_json::json!(
                            report["offline_replay_requests"].as_u64().unwrap_or(0) + 1
                        );
                        check_journal_cursors(&cursors)
                            .and_then(|()| {
                                crate::ntfs::replay_paths(options, &cursors)
                                    .map_err(|error| io::Error::other(format!("{error:#}")))
                            })
                            .and_then(|replay| {
                                if replay.changes.iter().any(|change| {
                                    !allowed(Path::new(&change.path), &roots, &excluded)
                                }) {
                                    return Err(io::Error::other("NTFS 变更日志回放超出索引范围"));
                                }
                                Ok(Reply::ReplayOffline(replay))
                            })
                    }
                    Request::Quit => unreachable!(),
                }
            };
            report["requests_total"] =
                serde_json::json!(report["requests_total"].as_u64().unwrap() + 1);
            let counter = if result.is_ok() {
                "successful_requests"
            } else {
                "failed_requests"
            };
            report[counter] = serde_json::json!(report[counter].as_u64().unwrap() + 1);
            if matches!(result, Ok(Reply::DirectoryPage { .. })) {
                report["directory_pages"] =
                    serde_json::json!(report["directory_pages"].as_u64().unwrap() + 1);
            }
            let reply = result.unwrap_or_else(Reply::error);
            if let Err(error) = write_frame(pipe.0, owner.0, &reply) {
                break format!("响应连接关闭：{error}");
            }
            if last_write.elapsed() >= std::time::Duration::from_secs(1) {
                persist(data_dir, &mut report)?;
                last_write = std::time::Instant::now();
            }
        };
        drop(directory);
        report["backup_privilege"] = serde_json::to_value(scope.finish()?)?;
        report["status"] = serde_json::json!("stopped");
        report["exit_reason"] = serde_json::json!(exit_reason);
        persist(data_dir, &mut report)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn snapshot_replace_retries_short_sharing_lock_without_partial_target() {
            use std::os::windows::fs::OpenOptionsExt;
            let directory = tempfile::tempdir().unwrap();
            let target = directory.path().join("last-metadata-broker.json");
            let old = br#"{"status":"old","directory_pages":0}"#;
            std::fs::write(&target, old).unwrap();
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&target)
                .unwrap();
            let data_dir = directory.path().to_path_buf();
            let (tx, rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let mut report = serde_json::json!({"status":"ready","directory_pages":3});
                let _ = tx.send(persist(&data_dir, &mut report));
            });
            let temporary = directory
                .path()
                .join(format!(".metadata-broker-{}.tmp", std::process::id()));
            let started = std::time::Instant::now();
            while !temporary.is_file() && started.elapsed() < std::time::Duration::from_secs(1) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let temporary_observed = temporary.is_file();
            std::thread::sleep(std::time::Duration::from_millis(75));
            let before_unlock = std::fs::read(&target).unwrap();
            let early = rx.try_recv();
            drop(lock);
            let (returned_before_unlock, result) = match early {
                Ok(result) => (true, result),
                Err(std::sync::mpsc::TryRecvError::Empty) => (
                    false,
                    rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap(),
                ),
                Err(error) => panic!("snapshot worker disconnected: {error}"),
            };
            worker.join().unwrap();
            assert!(temporary_observed);
            assert!(
                !returned_before_unlock,
                "must retry while deletion is denied"
            );
            assert_eq!(before_unlock, old);
            result.unwrap();
            let actual: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&target).unwrap()).unwrap();
            assert_eq!(actual["directory_pages"], 3);
            assert_eq!(actual["status"], "ready");
            assert!(!temporary.exists());
        }

        #[test]
        fn snapshot_replace_keeps_old_target_and_reports_permanent_lock() {
            use std::os::windows::fs::OpenOptionsExt;
            let directory = tempfile::tempdir().unwrap();
            let target = directory.path().join("last-metadata-broker.json");
            let old = br#"{"status":"old","directory_pages":0}"#;
            std::fs::write(&target, old).unwrap();
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&target)
                .unwrap();
            let data_dir = directory.path().to_path_buf();
            let (tx, rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let mut report = serde_json::json!({"status":"ready","directory_pages":9});
                let _ = tx.send(persist(&data_dir, &mut report));
            });
            let completed = rx.recv_timeout(std::time::Duration::from_secs(3));
            let before_unlock = std::fs::read(&target).unwrap();
            let temporary = directory
                .path()
                .join(format!(".metadata-broker-{}.tmp", std::process::id()));
            let temporary_bytes = std::fs::read(&temporary).ok();
            // Always release the test's exact handle before joining, even if
            // a broken implementation exceeded the bounded retry contract.
            drop(lock);
            worker.join().unwrap();
            let error = completed
                .expect("snapshot retry must be bounded")
                .unwrap_err();
            assert!(matches!(
                error
                    .downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error),
                Some(5 | 32 | 33)
            ));
            assert_eq!(before_unlock, old);
            assert_eq!(std::fs::read(&target).unwrap(), old);
            let staged: serde_json::Value =
                serde_json::from_slice(&temporary_bytes.expect("staged snapshot retained"))
                    .unwrap();
            assert_eq!(staged["directory_pages"], 9);
            let missing = directory.path().join("missing-snapshot.tmp");
            assert_eq!(
                replace_status_snapshot(&missing, &target)
                    .unwrap_err()
                    .raw_os_error(),
                Some(2)
            );
            assert_eq!(std::fs::read(&target).unwrap(), old);
        }

        #[test]
        fn framed_pipe_preserves_errors_and_poisoned_connections_cannot_reuse_old_replies() {
            let guid = unsafe { windows::Win32::System::Com::CoCreateGuid() }.unwrap();
            let name = format!(
                r"\\.\pipe\QuickSearchMetadataTest-{}-{guid:?}",
                std::process::id()
            );
            let wide_name = wide(&name);
            let server = unsafe {
                CreateNamedPipeW(
                    wide_name.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    65536,
                    65536,
                    0,
                    ptr::null(),
                )
            };
            assert_ne!(server, INVALID_HANDLE_VALUE);
            let server = Handle(server);
            let thread = std::thread::spawn(move || {
                let pipe = unsafe {
                    CreateFileW(
                        wide_name.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        ptr::null(),
                        OPEN_EXISTING,
                        FILE_FLAG_OVERLAPPED,
                        ptr::null_mut(),
                    )
                };
                assert_ne!(pipe, INVALID_HANDLE_VALUE);
                let pipe = Handle(pipe);
                let peer = unsafe {
                    OpenProcess(
                        SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                        0,
                        std::process::id(),
                    )
                };
                assert!(!peer.is_null());
                let peer = Handle(peer);
                for _ in 0..2 {
                    let request: Request = read_frame(pipe.0, peer.0).unwrap();
                    assert!(
                        matches!(request, Request::Metadata(path) if path.to_string_lossy().len() > 65536)
                    );
                    write_frame(
                        pipe.0,
                        peer.0,
                        &Reply::Error {
                            code: Some(5),
                            message: "真实权限错误".into(),
                        },
                    )
                    .unwrap();
                }
                let _: Request = read_frame(pipe.0, peer.0).unwrap();
                // Close without a response. The next caller cannot mistake a
                // delayed/partial reply for metadata of a different path.
            });
            let process = unsafe {
                OpenProcess(
                    SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    std::process::id(),
                )
            };
            assert!(!process.is_null());
            let process = Handle(process);
            let connected = event().unwrap();
            let mut operation = OVERLAPPED {
                hEvent: connected.0,
                ..unsafe { zeroed() }
            };
            if unsafe { ConnectNamedPipe(server.0, &mut operation) } == 0 {
                let error = unsafe { GetLastError() };
                if error == ERROR_IO_PENDING {
                    await_io(server.0, &operation, process.0, REQUEST_TIMEOUT).unwrap();
                } else {
                    assert_eq!(error, ERROR_PIPE_CONNECTED);
                }
            }
            let mut client = Client {
                pipe: server,
                process,
                failed: false,
            };
            let request = Request::Metadata(PathBuf::from("a".repeat(100_000)));
            for _ in 0..2 {
                assert_eq!(
                    client.request(&request).err().unwrap().raw_os_error(),
                    Some(5)
                );
                assert!(!client.failed);
            }
            assert!(client.request(&request).is_err());
            assert!(client.failed);
            assert_eq!(
                client.request(&request).err().unwrap().kind(),
                io::ErrorKind::BrokenPipe
            );
            thread.join().unwrap();
        }

        fn frame_timeout_case(header_only: bool) {
            let guid = unsafe { windows::Win32::System::Com::CoCreateGuid() }.unwrap();
            let name = wide(&format!(
                r"\\.\pipe\QuickSearchMetadataTimeout-{}-{guid:?}",
                std::process::id()
            ));
            let server = unsafe {
                CreateNamedPipeW(
                    name.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    65536,
                    65536,
                    0,
                    ptr::null(),
                )
            };
            assert_ne!(server, INVALID_HANDLE_VALUE);
            let server = Handle(server);
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (go_tx, go_rx) = std::sync::mpsc::channel();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let pipe = unsafe {
                    CreateFileW(
                        name.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        ptr::null(),
                        OPEN_EXISTING,
                        FILE_FLAG_OVERLAPPED,
                        ptr::null_mut(),
                    )
                };
                assert_ne!(pipe, INVALID_HANDLE_VALUE);
                let pipe = Handle(pipe);
                let peer = unsafe {
                    OpenProcess(
                        SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                        0,
                        std::process::id(),
                    )
                };
                assert!(!peer.is_null());
                let peer = Handle(peer);
                if header_only {
                    transfer(
                        pipe.0,
                        peer.0,
                        &mut 17u32.to_le_bytes(),
                        false,
                        REQUEST_TIMEOUT,
                    )
                    .unwrap();
                }
                ready_tx.send(()).unwrap();
                if go_rx.recv().unwrap_or(false) {
                    write_frame(pipe.0, peer.0, &Request::Quit).unwrap();
                    let _ = done_rx.recv();
                }
            });
            let peer = unsafe {
                OpenProcess(
                    SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    std::process::id(),
                )
            };
            assert!(!peer.is_null());
            let peer = Handle(peer);
            let connected = event().unwrap();
            let mut operation = OVERLAPPED {
                hEvent: connected.0,
                ..unsafe { zeroed() }
            };
            if unsafe { ConnectNamedPipe(server.0, &mut operation) } == 0 {
                let code = unsafe { GetLastError() };
                if code == ERROR_IO_PENDING {
                    await_io(server.0, &operation, peer.0, REQUEST_TIMEOUT).unwrap();
                } else {
                    assert_eq!(code, ERROR_PIPE_CONNECTED);
                }
            }
            ready_rx.recv().unwrap();
            let error = read_frame_with_timeout::<Request>(server.0, peer.0, 50)
                .err()
                .unwrap();
            assert_eq!(
                error.kind(),
                if header_only {
                    io::ErrorKind::BrokenPipe
                } else {
                    io::ErrorKind::TimedOut
                }
            );
            go_tx.send(!header_only).unwrap();
            if !header_only {
                assert!(matches!(
                    read_frame::<Request>(server.0, peer.0).unwrap(),
                    Request::Quit
                ));
                let _ = done_tx.send(());
            }
            worker.join().unwrap();
        }
        #[test]
        fn no_header_timeout_is_idle_and_a_later_complete_frame_is_readable() {
            frame_timeout_case(false);
        }
        #[test]
        fn complete_header_with_zero_payload_timeout_is_not_idle() {
            frame_timeout_case(true);
        }
        #[test]
        fn reserved_ancestry_stops_at_root_or_volume_boundary() {
            let mut volume = None;
            assert_eq!(
                classify_ancestor_volume(&mut volume, 100, (3u64 << 48) | 200),
                AncestryStep::Continue
            );
            assert_eq!(
                classify_ancestor_volume(&mut volume, 200, 1),
                AncestryStep::Stop
            );
            assert_eq!(volume, Some(100));
            assert_eq!(
                classify_ancestor_volume(&mut volume, 100, (3u64 << 48) | 5),
                AncestryStep::Stop
            );
            assert_eq!(
                classify_ancestor_volume(&mut volume, 100, (3u64 << 48) | 11),
                AncestryStep::Reserved((3u64 << 48) | 11)
            );
        }

        #[test]
        fn scope_boundaries_exclusions_and_parent_traversal_are_enforced() {
            crate::engine::prepare_path_keys().unwrap();
            let roots = vec![crate::engine::path_key(r"C:\data")];
            let excluded = vec![crate::engine::path_key(r"C:\data\private")];
            assert!(allowed(Path::new(r"C:\data\中文.txt"), &roots, &excluded));
            for path in [
                r"C:\database\a",
                r"C:\data\private\a",
                r"C:\data\..\secret",
                r"\\server\share\a",
                r"a",
            ] {
                assert!(!allowed(Path::new(path), &roots, &excluded), "{path}");
            }
        }
    }
}

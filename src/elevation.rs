//! 管理员辅助进程只建立索引，完成后退出；桌面窗口和文件操作不提权。
use crate::engine::{Index, ScanOptions, ScanProgress};
use crate::ntfs::JournalCursor;
use anyhow::{Context, Result, bail};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

#[cfg(windows)]
fn is_admin() -> bool {
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}

pub(crate) fn quote_argument(value: &str) -> String {
    let mut output = String::from("\"");
    let mut slashes = 0;
    for character in value.chars() {
        if character == '\\' {
            slashes += 1;
            continue;
        }
        if character == '"' {
            output.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
            output.push('"');
        } else {
            output.extend(std::iter::repeat_n('\\', slashes));
            output.push(character);
        }
        slashes = 0;
    }
    output.extend(std::iter::repeat_n('\\', slashes * 2));
    output.push('"');
    output
}

#[cfg(windows)]
pub fn build_for_gui(
    options: &ScanOptions,
    data_dir: &Path,
    cancel: &AtomicBool,
    progress: &dyn Fn(ScanProgress),
) -> Result<(Index, Vec<JournalCursor>)> {
    use windows_sys::Win32::{
        Foundation::*,
        System::Threading::*,
        UI::{Shell::*, WindowsAndMessaging::SW_HIDE},
    };
    if is_admin() {
        let (index, report) = crate::ntfs::build_with_report(options, cancel, progress)?;
        std::fs::write(
            data_dir.join("last-index-method.json"),
            serde_json::to_vec_pretty(&report)?,
        )
        .context("无法保存索引方式记录")?;
        return Ok((index, report.journal_cursors));
    }
    if cancel.load(Ordering::Relaxed) {
        bail!("索引已取消");
    }
    let token = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let db = data_dir.join(format!("build-{token}.db"));
    let output = data_dir.join(format!("build-{token}.json"));
    let errors = data_dir.join(format!("build-{token}-error.txt"));
    let cancelled = data_dir.join(format!("build-{token}-cancel"));
    let progress_file = data_dir.join(format!("build-{token}-progress.json"));
    let result = (|| -> Result<(Index, Vec<JournalCursor>)> {
        let executable = std::env::current_exe().context("无法取得索引辅助程序路径")?;
        let parameters = [
            "--index-ntfs".to_owned(),
            "--data-dir".into(),
            data_dir.to_string_lossy().into_owned(),
            "--roots-json".into(),
            serde_json::to_string(&options.roots)?,
            "--excluded-json".into(),
            serde_json::to_string(&options.excluded)?,
            "--db-output".into(),
            db.to_string_lossy().into_owned(),
            "--output".into(),
            output.to_string_lossy().into_owned(),
            "--error-file".into(),
            errors.to_string_lossy().into_owned(),
            "--cancel-file".into(),
            cancelled.to_string_lossy().into_owned(),
            "--progress-file".into(),
            progress_file.to_string_lossy().into_owned(),
        ]
        .iter()
        .map(|v| quote_argument(v))
        .collect::<Vec<_>>()
        .join(" ");
        let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let executable = wide(&executable.to_string_lossy());
        let parameters = wide(&parameters);
        let verb = wide("runas");
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
        info.lpVerb = verb.as_ptr();
        info.lpFile = executable.as_ptr();
        info.lpParameters = parameters.as_ptr();
        info.nShow = SW_HIDE;
        progress(ScanProgress {
            files: 0,
            folders: 0,
            errors: 0,
            current: "正在启动管理员 NTFS 索引辅助进程".into(),
        });
        if unsafe { ShellExecuteExW(&mut info) } == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_CANCELLED as i32) {
                bail!("管理员授权未完成，保留现有索引；可再次重建索引");
            }
            return Err(error).context("无法启动管理员索引辅助进程");
        }
        if info.hProcess.is_null() {
            bail!("未取得管理员索引进程句柄");
        }
        struct Process(HANDLE);
        impl Drop for Process {
            fn drop(&mut self) {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
        let process = Process(info.hProcess);
        let mut cancel_written = false;
        let mut last_progress = Vec::new();
        loop {
            let wait = unsafe { WaitForSingleObject(process.0, 100) };
            if wait == WAIT_OBJECT_0 {
                break;
            }
            if wait == WAIT_FAILED {
                return Err(std::io::Error::last_os_error()).context("无法等待索引辅助进程");
            }
            if cancel.load(Ordering::Relaxed) && !cancel_written {
                std::fs::write(&cancelled, b"cancel")?;
                cancel_written = true;
            }
            if let Ok(bytes) = std::fs::read(&progress_file)
                && bytes != last_progress
            {
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    progress(ScanProgress {
                        files: value["files"].as_u64().unwrap_or(0),
                        folders: value["folders"].as_u64().unwrap_or(0),
                        errors: value["errors"].as_u64().unwrap_or(0),
                        current: value["current"].as_str().unwrap_or("").to_owned(),
                    });
                }
                last_progress = bytes;
            }
        }
        let mut exit_code = 0;
        if unsafe { GetExitCodeProcess(process.0, &mut exit_code) } == 0 {
            return Err(std::io::Error::last_os_error()).context("无法读取索引辅助进程结果");
        }
        if exit_code != 0 {
            let detail = std::fs::read_to_string(&errors)
                .unwrap_or_else(|_| format!("辅助进程退出码 {exit_code}"));
            bail!("管理员索引失败：{detail}");
        }
        if cancel.load(Ordering::Relaxed) {
            bail!("索引已取消");
        }
        let summary: serde_json::Value = serde_json::from_slice(&std::fs::read(&output)?)?;
        std::fs::write(
            data_dir.join("last-index-method.json"),
            serde_json::to_vec_pretty(&summary["ntfs"])?,
        )
        .context("无法保存索引方式记录")?;
        let cursors = serde_json::from_value(summary["ntfs"]["journal_cursors"].clone())?;
        Ok((Index::load(&db)?, cursors))
    })();
    for path in [&db, &output, &errors, &cancelled, &progress_file] {
        let _ = std::fs::remove_file(path);
    }
    result
}

#[cfg(not(windows))]
pub fn build_for_gui(
    options: &ScanOptions,
    _data_dir: &Path,
    cancel: &AtomicBool,
    progress: &dyn Fn(ScanProgress),
) -> Result<(Index, Vec<JournalCursor>)> {
    crate::engine::build(options, cancel, progress).map(|index| (index, Vec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_arguments_are_quoted() {
        assert_eq!(quote_argument("C:\\目录 space\\"), "\"C:\\目录 space\\\\\"");
        assert_eq!(quote_argument("a\"b"), "\"a\\\"b\"");
    }
}

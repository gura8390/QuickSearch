//! NTFS 3.x 只读快速索引。管理员权限不足或遇到不支持的结构时，整卷回退目录枚举。
//! 格式依据 Microsoft Developer Notes：Master File Table、FILE_RECORD_SEGMENT_HEADER、
//! ATTRIBUTE_RECORD_HEADER、ATTRIBUTE_LIST_ENTRY，以及 MS-FSCC 的 USN_RECORD_V2。
//! 所有原始卷句柄都仅以读取权限打开；不会创建/更改 USN 日志或写入卷。
use crate::engine::{
    self, ATTR_DIRECTORY, ATTR_HIDDEN, ATTR_REPARSE_POINT, Entry, Index, IndexDiagnostic,
    IndexStats, ScanOptions, ScanProgress,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

#[derive(Default, Debug, Serialize)]
pub struct NtfsReport {
    pub volumes: Vec<VolumeReport>,
    pub records_scanned: u64,
    pub journal_records_replayed: u64,
    pub backup_privilege: BackupPrivilegeReport,
}

#[derive(Default, Debug, Serialize)]
pub struct BackupPrivilegeReport {
    pub state: String,
    pub enable_error: Option<u32>,
    pub before_enabled: Option<bool>,
    pub enabled_during: Option<bool>,
    pub previous_attributes: Option<u32>,
    pub restore_attempted: bool,
    pub restore_succeeded: Option<bool>,
    pub restore_error: Option<u32>,
    pub after_enabled: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct VolumeReport {
    pub drive: String,
    pub mode: String,
    pub fallback_reason: Option<String>,
    pub stats: IndexStats,
    pub diagnostics: Vec<IndexDiagnostic>,
    pub stages: Vec<StageMarker>,
}

#[derive(Debug, Serialize)]
pub struct StageMarker {
    pub phase: String,
    pub unix_ms: u128,
    pub elapsed_ms: f64,
    pub buffers: BTreeMap<String, u64>,
}

fn marker(phase: &str, started: Instant, values: &[(&str, usize)]) -> StageMarker {
    StageMarker {
        phase: phase.to_owned(),
        unix_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        buffers: values
            .iter()
            .map(|(name, value)| ((*name).to_owned(), *value as u64))
            .collect(),
    }
}

fn index_marker(phase: &str, started: Instant, index: &Index) -> StageMarker {
    marker(
        phase,
        started,
        &[
            ("entries_len", index.entries.len()),
            ("entries_capacity", index.entries.capacity()),
            ("entry_stride", std::mem::size_of::<Entry>()),
            ("names_len", index.names.len()),
            ("names_capacity", index.names.capacity()),
            ("directories_len", index.directories.len()),
            ("directories_capacity", index.directories.capacity()),
        ],
    )
}

#[cfg(windows)]
#[derive(Debug, Serialize)]
pub(crate) struct ExactRecordProof {
    pub volume_serial: u64,
    pub file_reference: u64,
    pub parent_reference: u64,
    pub returned_ordinal: u64,
    pub raw_filename_attributes: u16,
    pub logical_links: u32,
}

#[cfg(windows)]
pub(crate) struct ExactRecordMetadata {
    pub name: String,
    pub attributes: u32,
    pub size: u64,
    pub modified: u64,
    pub links: u32,
    pub proof: ExactRecordProof,
}

#[cfg(windows)]
pub(crate) fn metadata_by_exact_record(path: &Path) -> Result<ExactRecordMetadata> {
    engine::prepare_path_keys()?;
    windows::metadata_by_exact_record(path)
}

pub fn build(
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &dyn Fn(ScanProgress),
) -> Result<Index> {
    build_with_report(options, cancel, progress).map(|(index, _)| index)
}

pub fn build_with_report(
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &dyn Fn(ScanProgress),
) -> Result<(Index, NtfsReport)> {
    ensure!(!options.roots.is_empty(), "请先选择至少一个索引目录");
    engine::prepare_path_keys()?;
    #[cfg(windows)]
    let mut backup_scope = backup_privilege::Scope::start();
    let started = Instant::now();
    let mut groups: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for path in &options.roots {
        let absolute = std::path::absolute(path)?;
        let key = drive_letter(&absolute)
            .map(|letter| format!("{letter}:"))
            .unwrap_or_else(|| absolute.to_string_lossy().into_owned());
        groups.entry(key).or_default().push(absolute);
    }
    let mut result: Option<Index> = None;
    let mut report = NtfsReport::default();
    for (drive, roots) in groups {
        ensure!(!cancel.load(Ordering::Relaxed), "索引已取消");
        let volume_options = ScanOptions {
            roots,
            excluded: options.excluded.clone(),
            include_hidden: options.include_hidden,
        };
        let full_volume = volume_options.roots.iter().any(|path| is_drive_root(path));
        #[cfg(windows)]
        let fast = if full_volume {
            match drive.chars().next() {
                Some(letter) => windows::scan_volume(letter, &volume_options, cancel, progress),
                None => bail!("驱动器无效"),
            }
        } else {
            Err(anyhow::anyhow!(
                "所选范围为子目录，直接目录枚举可避免读取整个卷的 MFT"
            ))
        };
        #[cfg(not(windows))]
        let fast: Result<(Index, u64, u64, Vec<StageMarker>)> = {
            let _ = full_volume;
            Err(anyhow::anyhow!("当前系统不支持 Windows 原始 NTFS 卷读取"))
        };
        let (index, mode, fallback_reason, mut stages) = match fast {
            Ok((index, records, journal_records, stages)) => {
                report.records_scanned += records;
                report.journal_records_replayed += journal_records;
                (index, "NTFS MFT + USN 回放".to_owned(), None, stages)
            }
            Err(error) => {
                ensure!(!cancel.load(Ordering::Relaxed), "索引已取消");
                let reason = format!("{error:#}");
                progress(ScanProgress {
                    files: 0,
                    folders: 0,
                    errors: 0,
                    current: format!("{drive} 快速索引不可用，转为目录枚举：{reason}"),
                });
                (
                    engine::build(&volume_options, cancel, progress)?,
                    "目录枚举".to_owned(),
                    Some(reason),
                    Vec::new(),
                )
            }
        };
        let stats = index.stats.clone();
        let diagnostics = index.diagnostics().to_vec();
        stages.push(index_marker("volume-ready", started, &index));
        if let Some(result) = &mut result {
            stages.push(index_marker("merge-before", started, result));
            result.merge(index)?;
            stages.push(index_marker("merge-after", started, result));
        } else {
            result = Some(index);
        }
        report.volumes.push(VolumeReport {
            drive,
            mode,
            fallback_reason,
            stats,
            diagnostics,
            stages,
        });
    }
    let mut index = result.context("没有可建立索引的目录")?;
    index.stats.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    #[cfg(windows)]
    {
        report.backup_privilege = backup_scope.finish()?;
    }
    Ok((index, report))
}

#[cfg(windows)]
pub(crate) mod backup_privilege {
    use super::BackupPrivilegeReport;
    use anyhow::{Result, bail, ensure};
    use std::sync::{Mutex, MutexGuard};
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, LUID, SetLastError};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, PRIVILEGE_SET,
        PrivilegeCheck, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
        TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // Prevent two index builds in the same process from restoring each other's state.
    static LOCK: Mutex<()> = Mutex::new(());

    struct Token {
        handle: HANDLE,
        previous: TOKEN_PRIVILEGES,
        needs_restore: bool,
    }

    impl Token {
        fn restore(&mut self) -> std::result::Result<(), u32> {
            if !self.needs_restore {
                return Ok(());
            }
            unsafe { SetLastError(0) };
            let changed = unsafe {
                AdjustTokenPrivileges(
                    self.handle,
                    0,
                    &self.previous,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            let error = unsafe { GetLastError() };
            if changed == 0 || error != 0 {
                return Err(error);
            }
            self.needs_restore = false;
            Ok(())
        }
    }

    impl Drop for Token {
        fn drop(&mut self) {
            // Also covers cancellation, scan errors and unwinding before finish().
            if let Err(error) = self.restore() {
                eprintln!("恢复临时备份读取特权失败（Win32 {error}）");
            }
            unsafe { CloseHandle(self.handle) };
        }
    }

    pub(crate) struct Scope {
        token: Option<Token>,
        luid: LUID,
        report: BackupPrivilegeReport,
        _lock: MutexGuard<'static, ()>,
    }

    fn enabled(handle: HANDLE, luid: LUID) -> Option<bool> {
        let mut privileges = PRIVILEGE_SET {
            PrivilegeCount: 1,
            Control: 1, // PRIVILEGE_SET_ALL_NECESSARY
            Privilege: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let mut result = 0;
        if unsafe { PrivilegeCheck(handle, &mut privileges, &mut result) } == 0 {
            None
        } else {
            Some(result != 0)
        }
    }

    impl Scope {
        pub(crate) fn report(&self) -> &BackupPrivilegeReport {
            &self.report
        }

        pub(crate) fn start() -> Self {
            let mut scope = Self {
                token: None,
                luid: LUID::default(),
                report: BackupPrivilegeReport {
                    state: "unavailable".to_owned(),
                    ..Default::default()
                },
                _lock: LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
            };
            let mut handle = std::ptr::null_mut();
            if unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                    &mut handle,
                )
            } == 0
            {
                scope.report.enable_error = Some(unsafe { GetLastError() });
                return scope;
            }
            let mut token = Token {
                handle,
                previous: TOKEN_PRIVILEGES::default(),
                needs_restore: false,
            };
            let name: Vec<u16> = "SeBackupPrivilege\0".encode_utf16().collect();
            if unsafe { LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut scope.luid) }
                == 0
            {
                scope.report.enable_error = Some(unsafe { GetLastError() });
                return scope;
            }
            scope.report.before_enabled = enabled(handle, scope.luid);
            let desired = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: scope.luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            let mut returned = 0;
            unsafe { SetLastError(0) };
            let changed = unsafe {
                AdjustTokenPrivileges(
                    handle,
                    0,
                    &desired,
                    std::mem::size_of::<TOKEN_PRIVILEGES>() as u32,
                    &mut token.previous,
                    &mut returned,
                )
            };
            let error = unsafe { GetLastError() };
            token.needs_restore = changed != 0 && token.previous.PrivilegeCount != 0;
            if token.needs_restore {
                scope.report.previous_attributes = Some(token.previous.Privileges[0].Attributes);
            }
            scope.report.enabled_during = enabled(handle, scope.luid);
            if changed == 0 || error != 0 {
                // Includes ERROR_NOT_ALL_ASSIGNED: never add a privilege to this token.
                scope.report.enable_error = Some(error);
            } else if scope.report.enabled_during == Some(true) {
                scope.report.state = if token.needs_restore {
                    "temporarily-enabled"
                } else {
                    "already-enabled"
                }
                .to_owned();
            } else {
                scope.report.state = "enable-not-verified".to_owned();
            }
            scope.token = Some(token);
            scope
        }

        pub(crate) fn finish(&mut self) -> Result<BackupPrivilegeReport> {
            if let Some(token) = &mut self.token {
                self.report.restore_attempted = token.needs_restore;
                if token.needs_restore {
                    if let Err(error) = token.restore() {
                        self.report.restore_succeeded = Some(false);
                        self.report.restore_error = Some(error);
                        bail!(
                            "恢复临时备份读取特权失败（Win32 {error}）；状态：{:?}",
                            self.report
                        );
                    }
                    self.report.restore_succeeded = Some(true);
                }
                self.report.after_enabled = enabled(token.handle, self.luid);
                if let (Some(before), Some(after)) =
                    (self.report.before_enabled, self.report.after_enabled)
                {
                    ensure!(
                        before == after,
                        "备份读取特权恢复状态不符：{:?}",
                        self.report
                    );
                }
            }
            Ok(std::mem::take(&mut self.report))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn process_backup_privilege_restores_existing_state() {
            let mut scope = Scope::start();
            let report = scope.finish().unwrap();
            if report.before_enabled.is_some() && report.after_enabled.is_some() {
                assert_eq!(report.before_enabled, report.after_enabled);
            }
            if report.state == "temporarily-enabled" {
                assert_eq!(report.before_enabled, Some(false));
                assert_eq!(report.enabled_during, Some(true));
                assert_eq!(report.after_enabled, Some(false));
                assert_eq!(report.restore_succeeded, Some(true));
            }
        }
    }
}

fn drive_letter(path: &Path) -> Option<char> {
    let value = path.to_str()?.trim_start_matches("\\\\?\\");
    let bytes = value.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        .then(|| (bytes[0] as char).to_ascii_uppercase())
}

fn is_drive_root(path: &Path) -> bool {
    let Some(value) = path.to_str() else {
        return false;
    };
    let value = value
        .trim_start_matches("\\\\?\\")
        .trim_end_matches(['/', '\\']);
    value.len() == 2 && value.as_bytes()[0].is_ascii_alphabetic() && value.as_bytes()[1] == b':'
}

const RECORD_MASK: u64 = 0x0000_ffff_ffff_ffff;
const MAX_METADATA_VALUE: u64 = 64 * 1024 * 1024;

fn windows_attributes(raw: u32, record_flags: u16) -> u32 {
    // NTFS SI 中 $Txf 等内部记录会使用 0x80000000；它不是 Win32 文件属性，
    // 不能泄漏到本程序保留的删除标记。目录类型以 FILE_RECORD 标志为准。
    (raw & 0x0fff_ffff & !ATTR_DIRECTORY)
        | if record_flags & 2 != 0 {
            ATTR_DIRECTORY
        } else {
            0
        }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Run {
    vcn: u64,
    clusters: u64,
    lcn: u64,
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        bytes
            .get(offset..offset + 2)
            .context("NTFS 字段越界")?
            .try_into()?,
    ))
}
fn read_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        bytes
            .get(offset..offset + 4)
            .context("NTFS 字段越界")?
            .try_into()?,
    ))
}
fn read_u64(bytes: &[u8], offset: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(
        bytes
            .get(offset..offset + 8)
            .context("NTFS 字段越界")?
            .try_into()?,
    ))
}

fn decode_runs(bytes: &[u8], lowest_vcn: u64) -> Result<Vec<Run>> {
    let mut position = 0;
    let mut vcn = lowest_vcn;
    let mut lcn: i64 = 0;
    let mut runs = Vec::new();
    loop {
        let header = *bytes.get(position).context("NTFS runlist 缺少结束符")?;
        position += 1;
        if header == 0 {
            break;
        }
        let length_bytes = (header & 15) as usize;
        let offset_bytes = (header >> 4) as usize;
        ensure!(
            (1..=8).contains(&length_bytes) && (1..=8).contains(&offset_bytes),
            "NTFS 元数据流包含稀疏或未知 runlist"
        );
        let length_slice = bytes
            .get(position..position + length_bytes)
            .context("NTFS runlist 长度越界")?;
        position += length_bytes;
        let offset_slice = bytes
            .get(position..position + offset_bytes)
            .context("NTFS runlist 位移越界")?;
        position += offset_bytes;
        let mut raw_length = [0u8; 8];
        raw_length[..length_bytes].copy_from_slice(length_slice);
        let clusters = u64::from_le_bytes(raw_length);
        let mut raw_offset = if offset_slice[offset_bytes - 1] & 0x80 != 0 {
            [255; 8]
        } else {
            [0; 8]
        };
        raw_offset[..offset_bytes].copy_from_slice(offset_slice);
        lcn = lcn
            .checked_add(i64::from_le_bytes(raw_offset))
            .context("NTFS runlist 位移溢出")?;
        ensure!(clusters > 0 && lcn >= 0, "NTFS runlist 范围无效");
        runs.push(Run {
            vcn,
            clusters,
            lcn: lcn as u64,
        });
        vcn = vcn.checked_add(clusters).context("NTFS runlist VCN 溢出")?;
    }
    ensure!(!runs.is_empty(), "NTFS 元数据流 runlist 为空");
    Ok(runs)
}

fn fixup_record(record: &mut [u8]) -> Result<()> {
    ensure!(record.get(..4) == Some(b"FILE"), "NTFS 记录签名无效");
    let offset = read_u16(record, 4)? as usize;
    let count = read_u16(record, 6)? as usize;
    ensure!(
        (2..=129).contains(&count) && offset >= 8 && offset + count * 2 <= record.len(),
        "NTFS USA 边界无效"
    );
    ensure!(
        record.len().is_multiple_of(count - 1),
        "NTFS USA 保护单元无效"
    );
    let stride = record.len() / (count - 1);
    ensure!(
        stride >= 512 && stride.is_power_of_two(),
        "NTFS USA 保护单元不受支持"
    );
    let sequence = read_u16(record, offset)?;
    for sector in 1..count {
        let tail = sector * stride - 2;
        ensure!(
            read_u16(record, tail)? == sequence,
            "NTFS USA 校验失败，记录可能正在写入或已损坏"
        );
        let replacement = read_u16(record, offset + sector * 2)?.to_le_bytes();
        record[tail..tail + 2].copy_from_slice(&replacement);
    }
    Ok(())
}

fn attribute_list_references(bytes: &[u8]) -> Result<Vec<(u32, u64)>> {
    let mut references = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let kind = read_u32(bytes, offset)?;
        if kind == 0xffff_ffff || kind == 0 {
            break;
        }
        let length = read_u16(bytes, offset + 4)? as usize;
        ensure!(
            length >= 26 && offset + length <= bytes.len(),
            "NTFS 属性列表记录越界"
        );
        let name_length = bytes[offset + 6];
        if name_length == 0 {
            references.push((kind, read_u64(bytes, offset + 16)?));
        }
        offset += length;
    }
    Ok(references)
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::alloc::{Layout, alloc_zeroed, dealloc};
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Seek, SeekFrom};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    mod exact_metadata {
        include!("ntfs_exact_metadata.rs");
    }

    pub(super) fn metadata_by_exact_record(path: &Path) -> Result<ExactRecordMetadata> {
        exact_metadata::metadata(path)
    }

    const FSCTL_GET_NTFS_VOLUME_DATA: u32 = 0x0009_0064;
    const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00f4;
    const FSCTL_READ_USN_JOURNAL: u32 = 0x0009_00bb;
    const CHUNK: usize = 4 * 1024 * 1024;

    struct AlignedBuffer {
        pointer: *mut u8,
        layout: Layout,
    }
    impl AlignedBuffer {
        fn new(size: usize, alignment: usize) -> Result<Self> {
            let layout = Layout::from_size_align(size, alignment)?;
            let pointer = unsafe { alloc_zeroed(layout) };
            ensure!(!pointer.is_null(), "无法分配 NTFS 读取缓冲区");
            Ok(Self { pointer, layout })
        }
        fn bytes_mut(&mut self) -> &mut [u8] {
            unsafe { std::slice::from_raw_parts_mut(self.pointer, self.layout.size()) }
        }
    }
    impl Drop for AlignedBuffer {
        fn drop(&mut self) {
            unsafe {
                dealloc(self.pointer, self.layout);
            }
        }
    }

    struct Volume {
        file: File,
        sector: usize,
        cluster: u64,
        record: usize,
        mft_length: u64,
        mft_lcn: u64,
        total_bytes: u64,
    }
    impl Volume {
        fn open(letter: char) -> Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .share_mode(1 | 2 | 4)
                .custom_flags(0x0800_0000)
                .open(format!("\\\\.\\{letter}:"))
                .with_context(|| format!("无法只读打开 {letter}: 原始卷（需要管理员权限）"))?;
            let mut volume = Self {
                file,
                sector: 512,
                cluster: 0,
                record: 0,
                mft_length: 0,
                mft_lcn: 0,
                total_bytes: 0,
            };
            let info = volume
                .control(FSCTL_GET_NTFS_VOLUME_DATA, &[], 128)
                .context("卷不支持 NTFS 元数据查询")?;
            ensure!(
                info.len() >= 104 && read_u16(&info, 100)? == 3 && read_u16(&info, 102)? <= 1,
                "NTFS 版本不是受支持的 3.0/3.1"
            );
            volume.sector = read_u32(&info, 40)? as usize;
            volume.cluster = read_u32(&info, 44)? as u64;
            volume.record = read_u32(&info, 48)? as usize;
            volume.mft_length = read_u64(&info, 56)?;
            volume.mft_lcn = read_u64(&info, 64)?;
            volume.total_bytes = read_u64(&info, 8)?
                .checked_mul(volume.sector as u64)
                .context("NTFS 卷容量溢出")?;
            ensure!(
                volume.sector.is_power_of_two() && (512..=65536).contains(&volume.sector),
                "NTFS 扇区大小不受支持"
            );
            ensure!(
                volume.cluster.is_power_of_two()
                    && volume.cluster >= volume.sector as u64
                    && volume.record.is_power_of_two()
                    && (512..=65536).contains(&volume.record),
                "NTFS 簇或记录大小不受支持"
            );
            ensure!(
                volume.mft_length > 0
                    && volume.mft_length.is_multiple_of(volume.record as u64)
                    && volume.mft_length <= 128 * 1024 * 1024 * 1024,
                "NTFS MFT 长度不受支持"
            );
            Ok(volume)
        }
        fn control(&mut self, code: u32, input: &[u8], capacity: usize) -> Result<Vec<u8>> {
            let mut output = vec![0; capacity];
            let mut returned = 0;
            let ok = unsafe {
                DeviceIoControl(
                    self.file.as_raw_handle(),
                    code,
                    if input.is_empty() {
                        std::ptr::null()
                    } else {
                        input.as_ptr() as _
                    },
                    input.len() as u32,
                    output.as_mut_ptr() as _,
                    output.len() as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            ensure!(ok != 0, "{}", std::io::Error::last_os_error());
            ensure!(
                returned as usize <= output.len(),
                "NTFS 控制操作返回长度无效"
            );
            output.truncate(returned as usize);
            Ok(output)
        }
        fn read_at(&mut self, offset: u64, size: usize) -> Result<Vec<u8>> {
            ensure!(
                offset
                    .checked_add(size as u64)
                    .is_some_and(|end| end <= self.total_bytes),
                "NTFS 读取超出卷边界"
            );
            let start = offset / self.sector as u64 * self.sector as u64;
            let displacement = (offset - start) as usize;
            let aligned_size = (displacement + size).div_ceil(self.sector) * self.sector;
            let mut buffer = AlignedBuffer::new(aligned_size, self.sector)?;
            self.file.seek(SeekFrom::Start(start))?;
            let read = self
                .file
                .read(buffer.bytes_mut())
                .context("只读 NTFS 卷失败")?;
            ensure!(read == aligned_size, "NTFS 卷读取不完整");
            Ok(buffer.bytes_mut()[displacement..displacement + size].to_vec())
        }
        fn read_stream(&mut self, runs: &[Run], mut offset: u64, size: usize) -> Result<Vec<u8>> {
            let mut result = Vec::with_capacity(size);
            while result.len() < size {
                let run = runs
                    .iter()
                    .find(|run| {
                        offset / self.cluster >= run.vcn
                            && offset / self.cluster - run.vcn < run.clusters
                    })
                    .context("NTFS 元数据流存在未解析的碎片区间")?;
                let logical_start = run
                    .vcn
                    .checked_mul(self.cluster)
                    .context("NTFS 逻辑流地址溢出")?;
                let within = offset
                    .checked_sub(logical_start)
                    .context("NTFS 逻辑流范围无效")?;
                let remaining = run
                    .clusters
                    .checked_mul(self.cluster)
                    .and_then(|length| length.checked_sub(within))
                    .context("NTFS 逻辑流长度溢出")?;
                let length = (size - result.len()).min(remaining as usize);
                let physical = run
                    .lcn
                    .checked_mul(self.cluster)
                    .and_then(|start| start.checked_add(within))
                    .context("NTFS 物理地址溢出")?;
                result.extend(self.read_at(physical, length)?);
                offset += length as u64;
            }
            Ok(result)
        }
        fn read_stream_into(
            &mut self,
            runs: &[Run],
            mut offset: u64,
            output: &mut [u8],
        ) -> Result<()> {
            let mut written = 0;
            while written < output.len() {
                let run = runs
                    .iter()
                    .find(|run| {
                        offset / self.cluster >= run.vcn
                            && offset / self.cluster - run.vcn < run.clusters
                    })
                    .context("NTFS 元数据流存在未解析的碎片区间")?;
                let logical_start = run
                    .vcn
                    .checked_mul(self.cluster)
                    .context("NTFS 逻辑流地址溢出")?;
                let within = offset
                    .checked_sub(logical_start)
                    .context("NTFS 逻辑流范围无效")?;
                let remaining = run
                    .clusters
                    .checked_mul(self.cluster)
                    .and_then(|length| length.checked_sub(within))
                    .context("NTFS 逻辑流长度溢出")?;
                let length = (output.len() - written).min(remaining as usize);
                let physical = run
                    .lcn
                    .checked_mul(self.cluster)
                    .and_then(|start| start.checked_add(within))
                    .context("NTFS 物理地址溢出")?;
                ensure!(
                    physical
                        .checked_add(length as u64)
                        .is_some_and(|end| end <= self.total_bytes),
                    "NTFS 读取超出卷边界"
                );
                let destination = &mut output[written..written + length];
                if physical.is_multiple_of(self.sector as u64)
                    && length.is_multiple_of(self.sector)
                    && (destination.as_ptr() as usize).is_multiple_of(self.sector)
                {
                    self.file.seek(SeekFrom::Start(physical))?;
                    ensure!(
                        self.file.read(destination).context("只读 NTFS MFT 失败")? == length,
                        "NTFS MFT 读取不完整"
                    );
                } else {
                    // 只在跨 extent 的非扇区对齐尾部使用独立 bounce buffer。
                    destination.copy_from_slice(&self.read_at(physical, length)?);
                }
                written += length;
                offset += length as u64;
            }
            Ok(())
        }
        fn checkpoint(&mut self) -> Result<JournalCheckpoint> {
            let info = self
                .control(FSCTL_QUERY_USN_JOURNAL, &[], 128)
                .context("无法读取 USN 检查点；不会创建或修改日志")?;
            ensure!(info.len() >= 32, "USN 检查点长度无效");
            Ok(JournalCheckpoint {
                id: read_u64(&info, 0)?,
                first: read_u64(&info, 8)?,
                next: read_u64(&info, 16)?,
            })
        }
    }

    #[derive(Clone, Copy)]
    struct JournalCheckpoint {
        id: u64,
        first: u64,
        next: u64,
    }
    struct Record {
        reference: u64,
        base: u64,
        flags: u16,
        attributes: Option<u32>,
        modified: Option<u64>,
        size: Option<u64>,
        references: Vec<(u32, u64)>,
        data_runs: Vec<Run>,
    }
    struct Node {
        reference: u64,
        modified: u64,
        size: u64,
        attributes: u32,
        flags: u16,
        presence: u8,
    }
    impl Node {
        fn new(record: &Record) -> Self {
            Self {
                reference: record.reference,
                modified: record.modified.unwrap_or(0),
                size: record.size.unwrap_or(0),
                attributes: record.attributes.unwrap_or(0)
                    | if record.flags & 2 != 0 {
                        ATTR_DIRECTORY
                    } else {
                        0
                    },
                flags: record.flags,
                presence: u8::from(record.modified.is_some())
                    | (u8::from(record.size.is_some()) << 1),
            }
        }
        fn modified(&self) -> Option<u64> {
            (self.presence & 1 != 0).then_some(self.modified)
        }
        fn update(&mut self, modified: Option<u64>, size: Option<u64>) {
            if let Some(value) = modified {
                self.modified = value;
                self.presence |= 1;
            }
            if let Some(value) = size {
                self.size = value;
                self.presence |= 2;
            }
        }
    }
    struct Link {
        file: u64,
        parent: u64,
        start: u32,
        length: u32,
        namespace: u8,
    }
    struct NameSink<'a> {
        arena: &'a mut Vec<u8>,
        links: &'a mut Vec<Link>,
    }

    fn resident_value(attribute: &[u8]) -> Result<&[u8]> {
        let length = read_u32(attribute, 16)? as usize;
        let offset = read_u16(attribute, 20)? as usize;
        ensure!(offset >= 24, "NTFS 驻留属性头无效");
        attribute
            .get(offset..offset + length)
            .context("NTFS 驻留属性越界")
    }

    fn parse_record(
        volume: &mut Volume,
        bytes: &mut [u8],
        number: u64,
        collect_runs: bool,
        sink: Option<NameSink<'_>>,
    ) -> Result<Option<Record>> {
        if bytes.iter().all(|&byte| byte == 0) {
            return Ok(None);
        }
        fixup_record(bytes)?;
        parse_fixed_record(volume, bytes, number, collect_runs, sink)
    }

    // The raw-disk entry point above still performs its original USA repair.
    // IOCTL records use this unchanged body only after their fixed tails and
    // complete base-record subset have been independently checked.
    fn parse_fixed_record(
        volume: &mut Volume,
        bytes: &[u8],
        number: u64,
        collect_runs: bool,
        mut sink: Option<NameSink<'_>>,
    ) -> Result<Option<Record>> {
        let flags = read_u16(bytes, 22)?;
        if flags & 1 == 0 {
            return Ok(None);
        }
        let reference = number | ((read_u16(bytes, 16)? as u64) << 48);
        let used = read_u32(bytes, 24)? as usize;
        let mut offset = read_u16(bytes, 20)? as usize;
        ensure!(
            used <= bytes.len() && offset >= 42 && offset <= used,
            "NTFS 属性区域边界无效"
        );
        let mut result = Record {
            reference,
            base: read_u64(bytes, 32)?,
            flags,
            attributes: None,
            modified: None,
            size: None,
            references: Vec::new(),
            data_runs: Vec::new(),
        };
        let name_begin = sink.as_ref().map_or(0, |sink| sink.links.len());
        let mut ended = false;
        while offset + 4 <= used {
            let kind = read_u32(bytes, offset)?;
            if kind == 0xffff_ffff {
                ended = true;
                break;
            }
            let length = read_u32(bytes, offset + 4)? as usize;
            ensure!(
                length >= 24 && length.is_multiple_of(8) && offset + length <= used,
                "NTFS 属性记录长度无效"
            );
            let attribute = &bytes[offset..offset + length];
            let form = attribute[8];
            ensure!(form <= 1, "NTFS 属性格式不受支持");
            let unnamed = attribute[9] == 0;
            match kind {
                0x10 => {
                    ensure!(form == 0, "NTFS 标准信息不是驻留属性");
                    let value = resident_value(attribute)?;
                    result.modified =
                        Some((read_u64(value, 8)? / 10_000_000).saturating_sub(11_644_473_600));
                    result.attributes = Some(windows_attributes(read_u32(value, 32)?, flags));
                }
                0x20 => {
                    let value = if form == 0 {
                        resident_value(attribute)?.to_vec()
                    } else {
                        ensure!(
                            read_u64(attribute, 16)? == 0 && read_u16(attribute, 12)? == 0,
                            "NTFS 属性列表分片/压缩结构不受支持"
                        );
                        let size = read_u64(attribute, 48)?;
                        ensure!(size <= MAX_METADATA_VALUE, "NTFS 属性列表过大");
                        let run_offset = read_u16(attribute, 32)? as usize;
                        let runs = decode_runs(
                            attribute
                                .get(run_offset..)
                                .context("NTFS 属性列表 runlist 越界")?,
                            0,
                        )?;
                        volume.read_stream(&runs, 0, size as usize)?
                    };
                    result.references.extend(attribute_list_references(&value)?);
                }
                0x30 => {
                    ensure!(form == 0, "NTFS 文件名不是驻留属性");
                    let value = resident_value(attribute)?;
                    let length = *value.get(64).context("NTFS 文件名长度缺失")? as usize;
                    let namespace = *value.get(65).context("NTFS 文件名命名空间缺失")?;
                    ensure!(namespace <= 3 && length > 0, "NTFS 文件名命名空间不受支持");
                    if namespace != 2 {
                        let raw = value
                            .get(66..66 + length * 2)
                            .context("NTFS UTF-16 文件名越界")?;
                        let parent = read_u64(value, 0)?;
                        let start = sink.as_ref().map_or(0, |sink| sink.arena.len());
                        for character in char::decode_utf16(
                            raw.chunks_exact(2)
                                .map(|pair| u16::from_le_bytes([pair[0], pair[1]])),
                        ) {
                            let character = character.context("NTFS 文件名包含无效 UTF-16")?;
                            ensure!(
                                !matches!(character, '\0' | '/' | '\\'),
                                "NTFS 文件名包含无效字符"
                            );
                            if let Some(sink) = &mut sink {
                                let mut encoded = [0; 4];
                                sink.arena.extend_from_slice(
                                    character.encode_utf8(&mut encoded).as_bytes(),
                                );
                            }
                        }
                        if let Some(sink) = &mut sink {
                            ensure!(
                                sink.arena.len() <= u32::MAX as usize,
                                "MFT 名称索引超过容量上限"
                            );
                            let name = &sink.arena[start..];
                            ensure!(
                                (number == 5 && name == b".") || (name != b"." && name != b".."),
                                "NTFS 文件名包含无效相对目录"
                            );
                            let duplicate = sink.links[name_begin..].iter().position(|old| {
                                old.parent == parent
                                    && sink.arena[old.start as usize
                                        ..old.start as usize + old.length as usize]
                                        == *name
                            });
                            if let Some(duplicate) = duplicate {
                                sink.links[name_begin + duplicate].namespace =
                                    sink.links[name_begin + duplicate].namespace.max(namespace);
                                sink.arena.truncate(start);
                            } else if number == 5 && name == b"." {
                                sink.arena.truncate(start);
                            } else {
                                sink.links.push(Link {
                                    file: if result.base == 0 {
                                        reference
                                    } else {
                                        result.base
                                    },
                                    parent,
                                    start: start as u32,
                                    length: (sink.arena.len() - start) as u32,
                                    namespace,
                                });
                            }
                        }
                    }
                }
                0x80 if unnamed => {
                    if form == 0 {
                        result.size = Some(resident_value(attribute)?.len() as u64);
                    } else {
                        ensure!(attribute.len() >= 64, "NTFS 非驻留数据属性头不完整");
                        let lowest = read_u64(attribute, 16)?;
                        let run_offset = read_u16(attribute, 32)? as usize;
                        ensure!(
                            read_u64(attribute, 24)? >= lowest
                                && run_offset >= 64
                                && run_offset < attribute.len(),
                            "NTFS 非驻留数据映射头无效"
                        );
                        if lowest == 0 {
                            result.size = Some(read_u64(attribute, 48)?);
                        }
                        if collect_runs {
                            ensure!(
                                read_u16(attribute, 12)? == 0,
                                "MFT 数据流包含压缩、加密或稀疏属性"
                            );
                            result.data_runs.extend(decode_runs(
                                attribute.get(run_offset..).context("MFT runlist 越界")?,
                                lowest,
                            )?);
                        }
                    }
                }
                _ => {}
            }
            offset += length;
        }
        ensure!(ended, "NTFS 属性列表缺少结束符");
        Ok(Some(result))
    }

    fn bootstrap(volume: &mut Volume) -> Result<Vec<Run>> {
        let mut bytes = volume.read_at(volume.mft_lcn * volume.cluster, volume.record)?;
        let base = parse_record(volume, &mut bytes, 0, true, None)?.context("MFT 主记录未启用")?;
        let mut runs = base.data_runs;
        let mut todo: Vec<u64> = base
            .references
            .iter()
            .filter(|(kind, reference)| *kind == 0x80 && reference & RECORD_MASK != 0)
            .map(|(_, reference)| *reference)
            .collect();
        let mut seen = HashSet::from([base.reference]);
        while !todo.is_empty() {
            let before = seen.len();
            let pending = std::mem::take(&mut todo);
            for reference in pending {
                if seen.contains(&reference) {
                    continue;
                }
                let number = reference & RECORD_MASK;
                let mut bytes =
                    match volume.read_stream(&runs, number * volume.record as u64, volume.record) {
                        Ok(bytes) => bytes,
                        Err(_) => {
                            todo.push(reference);
                            continue;
                        }
                    };
                let record = parse_record(volume, &mut bytes, number, true, None)?
                    .context("MFT 碎片扩展记录未启用")?;
                ensure!(
                    record.reference == reference && record.base == base.reference,
                    "MFT 碎片扩展引用序列不匹配"
                );
                runs.extend(record.data_runs);
                todo.extend(
                    record
                        .references
                        .into_iter()
                        .filter(|(kind, reference)| *kind == 0x80 && !seen.contains(reference))
                        .map(|(_, reference)| reference),
                );
                seen.insert(reference);
            }
            ensure!(
                seen.len() > before || todo.is_empty(),
                "无法解析 MFT 的全部碎片扩展记录"
            );
        }
        runs.sort_unstable_by_key(|run| run.vcn);
        for pair in runs.windows(2) {
            ensure!(
                pair[0].vcn != pair[1].vcn || pair[0] == pair[1],
                "MFT runlist 对同一 VCN 存在冲突映射"
            );
        }
        runs.dedup_by_key(|run| run.vcn);
        let mut covered = 0;
        for run in &runs {
            ensure!(
                run.vcn == covered
                    && run
                        .lcn
                        .checked_add(run.clusters)
                        .and_then(|end| end.checked_mul(volume.cluster))
                        .is_some_and(|end| end <= volume.total_bytes),
                "MFT runlist 存在空洞、重叠或越界"
            );
            covered = covered
                .checked_add(run.clusters)
                .context("MFT runlist 容量溢出")?;
        }
        ensure!(
            covered
                .checked_mul(volume.cluster)
                .is_some_and(|bytes| bytes >= volume.mft_length),
            "MFT runlist 未覆盖完整有效数据"
        );
        Ok(runs)
    }

    struct DirectoryName {
        parent: u64,
        start: u32,
        length: u32,
        namespace: u8,
    }
    impl DirectoryName {
        fn name<'a>(&self, arena: &'a [u8]) -> &'a str {
            std::str::from_utf8(
                &arena[self.start as usize..self.start as usize + self.length as usize],
            )
            .expect("已验证的 NTFS 目录名")
        }
    }

    fn directory_id(
        reference: u64,
        root: u64,
        names: &HashMap<u64, DirectoryName>,
        arena: &[u8],
        cache: &mut HashMap<u64, u32>,
        directories: &mut Vec<String>,
    ) -> Result<u32> {
        if reference == root {
            return Ok(0);
        }
        if let Some(&id) = cache.get(&reference) {
            return Ok(id);
        }
        let mut chain = Vec::new();
        let mut current = reference;
        let mut seen = HashSet::new();
        while current != root && !cache.contains_key(&current) {
            ensure!(
                chain.len() < 1024 && seen.insert(current),
                "NTFS 父目录链循环或超过深度限制"
            );
            let item = names
                .get(&current)
                .context("NTFS 文件名引用的父目录缺失或序列已变化")?;
            chain.push(current);
            current = item.parent;
        }
        let mut id = if current == root {
            0
        } else {
            *cache.get(&current).context("NTFS 目录缓存缺失")?
        };
        for reference in chain.into_iter().rev() {
            let name = names
                .get(&reference)
                .context("NTFS 目录名称缺失")?
                .name(arena);
            let parent = &directories[id as usize];
            let mut path = String::with_capacity(parent.len() + name.len() + 1);
            path.push_str(parent);
            if !path.ends_with('\\') {
                path.push('\\');
            }
            path.push_str(name);
            ensure!(path.len() <= 1024 * 1024, "NTFS 目录路径超过容量上限");
            ensure!(
                directories.len() < u32::MAX as usize,
                "NTFS 目录数量超过容量上限"
            );
            id = directories.len() as u32;
            directories.push(path);
            cache.insert(reference, id);
        }
        Ok(id)
    }

    // Journal records only need paths for refresh_paths. Their temporary FRN
    // cache must not allocate IDs in Index::directories: existing entries keep
    // their MFT parent IDs, and duplicate paths would shadow those IDs in the
    // incremental directory lookup.
    struct JournalPathResolver {
        root: u64,
        cache: HashMap<u64, u32>,
        directories: Vec<String>,
    }

    impl JournalPathResolver {
        fn new(root: u64, volume_root: &str) -> Self {
            Self {
                root,
                cache: HashMap::new(),
                directories: vec![volume_root.to_owned()],
            }
        }

        fn resolve(
            &mut self,
            parent: u64,
            names: &HashMap<u64, DirectoryName>,
            arena: &[u8],
            name: &str,
        ) -> Result<PathBuf> {
            let parent_id = directory_id(
                parent,
                self.root,
                names,
                arena,
                &mut self.cache,
                &mut self.directories,
            )?;
            Ok(Path::new(&self.directories[parent_id as usize]).join(name))
        }

        fn clear(&mut self) {
            self.cache.clear();
        }
    }

    fn public_file_reference(reference: u64) -> bool {
        let segment = reference & RECORD_MASK;
        segment >= 16 || segment == 5
    }

    fn public_namespace_parent(
        reference: u64,
        root: u64,
        names: &HashMap<u64, DirectoryName>,
    ) -> Result<bool> {
        let mut current = reference;
        let mut seen = HashSet::new();
        while current != root {
            if !public_file_reference(current) {
                return Ok(false);
            }
            ensure!(
                seen.len() < 1024 && seen.insert(current),
                "NTFS 父目录链循环或超过深度限制"
            );
            current = names
                .get(&current)
                .context("USN 父目录缺失，不能判断公开命名空间")?
                .parent;
        }
        Ok(true)
    }

    fn within(candidate: &str, root: &str) -> bool {
        candidate == root
            || candidate
                .strip_prefix(root)
                .is_some_and(|tail| tail.starts_with('\\'))
    }
    fn path_key(value: &str) -> String {
        engine::path_key(value.trim_start_matches("\\\\?\\"))
    }

    pub(super) fn scan_volume(
        letter: char,
        options: &ScanOptions,
        cancel: &AtomicBool,
        progress: &dyn Fn(ScanProgress),
    ) -> Result<(Index, u64, u64, Vec<StageMarker>)> {
        let started = Instant::now();
        let mut stages = vec![marker("volume-open", started, &[])];
        let mut volume = Volume::open(letter)?;
        let checkpoint = volume.checkpoint()?;
        let runs = bootstrap(&mut volume)?;
        stages.push(marker(
            "mft-bootstrap-complete",
            started,
            &[("extent_count", runs.len())],
        ));
        let record_count = volume.mft_length / volume.record as u64;
        ensure!(
            record_count <= 100_000_000,
            "MFT 记录数超过当前安全容量上限"
        );
        let mut record_map = Vec::new();
        record_map
            .try_reserve_exact(record_count as usize)
            .context("无法分配 MFT 引用表")?;
        record_map.resize(record_count as usize, u32::MAX);
        let mut nodes = Vec::new();
        let mut links = Vec::new();
        let mut arena = Vec::new();
        let mut extensions = Vec::new();
        let mut required = HashSet::new();
        let mut seen_extensions = HashSet::new();
        let mut offset = 0;
        let mut scan_buffer = AlignedBuffer::new(CHUNK, volume.sector)?;
        let mut last_progress = Instant::now();
        while offset < volume.mft_length {
            ensure!(!cancel.load(Ordering::Relaxed), "索引已取消");
            let length = CHUNK.min((volume.mft_length - offset) as usize);
            volume.read_stream_into(&runs, offset, &mut scan_buffer.bytes_mut()[..length])?;
            let record_size = volume.record;
            for (part, bytes) in scan_buffer.bytes_mut()[..length]
                .chunks_exact_mut(record_size)
                .enumerate()
            {
                let number = offset / record_size as u64 + part as u64;
                let parsed = parse_record(
                    &mut volume,
                    bytes,
                    number,
                    false,
                    Some(NameSink {
                        arena: &mut arena,
                        links: &mut links,
                    }),
                )
                .with_context(|| format!("MFT 记录 {number} 解析失败"))?;
                let Some(record) = parsed else {
                    continue;
                };
                required.extend(
                    record
                        .references
                        .iter()
                        .filter(|(_, reference)| *reference & RECORD_MASK != number)
                        .map(|(_, reference)| *reference),
                );
                if record.base == 0 {
                    ensure!(nodes.len() < u32::MAX as usize, "MFT 节点数量超过容量上限");
                    record_map[number as usize] = nodes.len() as u32;
                    nodes.push(Node::new(&record));
                } else {
                    seen_extensions.insert(record.reference);
                    extensions.push((record.base, record.modified, record.size));
                }
            }
            offset += length as u64;
            if last_progress.elapsed().as_millis() >= 250 {
                progress(ScanProgress {
                    files: nodes.len() as u64,
                    folders: 0,
                    errors: 0,
                    current: format!(
                        "{letter}: 正在只读解析 MFT：{:.0}%",
                        offset as f64 / volume.mft_length as f64 * 100.0
                    ),
                });
                last_progress = Instant::now();
            }
        }
        stages.push(marker(
            "mft-scan-complete",
            started,
            &[
                ("nodes_len", nodes.len()),
                ("nodes_capacity", nodes.capacity()),
                ("node_stride", std::mem::size_of::<Node>()),
                ("links_len", links.len()),
                ("links_capacity", links.capacity()),
                ("link_stride", std::mem::size_of::<Link>()),
                ("names_len", arena.len()),
                ("names_capacity", arena.capacity()),
                ("record_map_capacity", record_map.capacity()),
            ],
        ));
        drop(scan_buffer);
        for (reference, modified, size) in extensions {
            let id = *record_map
                .get((reference & RECORD_MASK) as usize)
                .context("MFT 扩展引用超出扫描范围")?;
            ensure!(
                id != u32::MAX && nodes[id as usize].reference == reference,
                "MFT 扩展所属记录的引用序列不匹配"
            );
            nodes[id as usize].update(modified, size);
        }
        for reference in required {
            if seen_extensions.contains(&reference) {
                continue;
            }
            let id = *record_map
                .get((reference & RECORD_MASK) as usize)
                .context("MFT 属性列表引用超出扫描范围")?;
            ensure!(
                id != u32::MAX && nodes[id as usize].reference == reference,
                "MFT 属性列表所需的扩展记录缺失或序列不匹配"
            );
        }
        let root_id = *record_map.get(5).context("MFT 缺少卷根目录记录")?;
        ensure!(root_id != u32::MAX, "MFT 卷根目录未启用");
        let root = nodes[root_id as usize].reference;
        let prefix = format!("{letter}:\\");
        let mut directory_names: HashMap<u64, DirectoryName> = HashMap::new();
        for link in &links {
            let id = *record_map
                .get((link.file & RECORD_MASK) as usize)
                .context("MFT 文件名引用越界")?;
            ensure!(
                id != u32::MAX && nodes[id as usize].reference == link.file,
                "MFT 文件名所属记录缺失或序列不匹配"
            );
            if nodes[id as usize].flags & 2 == 0 || link.file == root {
                continue;
            }
            let name = std::str::from_utf8(
                &arena[link.start as usize..link.start as usize + link.length as usize],
            )?;
            if let Some(old) = directory_names.get(&link.file) {
                ensure!(
                    old.parent == link.parent && old.name(&arena).eq_ignore_ascii_case(name),
                    "NTFS 目录存在不支持的多父目录链接"
                );
            }
            let rank = |namespace| match namespace {
                3 => 3,
                1 => 2,
                _ => 1,
            };
            if directory_names
                .get(&link.file)
                .is_none_or(|old| rank(old.namespace) < rank(link.namespace))
            {
                directory_names.insert(
                    link.file,
                    DirectoryName {
                        parent: link.parent,
                        start: link.start,
                        length: link.length,
                        namespace: link.namespace,
                    },
                );
            }
        }
        let excluded: Vec<String> = options
            .excluded
            .iter()
            .map(|path| std::path::absolute(path).map(|path| path_key(&path.to_string_lossy())))
            .collect::<std::io::Result<_>>()?;
        stages.push(marker(
            "directory-names-ready",
            started,
            &[
                ("directory_names_len", directory_names.len()),
                ("directory_names_capacity", directory_names.capacity()),
            ],
        ));
        let mut cache = HashMap::new();
        let mut directories = vec![prefix.clone()];
        #[derive(Clone, Copy)]
        struct ParentState {
            id: u32,
            check_files: bool,
        }
        let mut parent_ids: HashMap<u64, ParentState> = HashMap::new();
        let mut entries = Vec::with_capacity(links.len());
        let mut stats = IndexStats::default();
        for link in links {
            ensure!(!cancel.load(Ordering::Relaxed), "索引已取消");
            // NTFS reserves segments 0..15 for filesystem internals; segment
            // five is the ordinary volume root. Keep raw nodes for ancestry
            // verification, but do not publish reserved files as user paths.
            if !public_file_reference(link.file) {
                continue;
            }
            let node = &nodes[record_map[(link.file & RECORD_MASK) as usize] as usize];
            if !options.include_hidden && node.attributes & ATTR_HIDDEN != 0 {
                continue;
            }
            let state = if let Some(&state) = parent_ids.get(&link.parent) {
                state
            } else {
                let directory = directory_id(
                    link.parent,
                    root,
                    &directory_names,
                    &arena,
                    &mut cache,
                    &mut directories,
                )?;
                let parent_path = &directories[directory as usize];
                let parent_key = if excluded.is_empty() {
                    String::new()
                } else {
                    path_key(parent_path)
                };
                let mut skip = excluded
                    .iter()
                    .any(|excluded| within(&parent_key, excluded));
                // 每个父目录只检查一次祖先，而不是对其中每个文件重新拼路径/追溯。
                let mut ancestor = link.parent;
                for _ in 0..1024 {
                    if ancestor == root || skip {
                        break;
                    }
                    if !public_file_reference(ancestor) {
                        skip = true;
                        break;
                    }
                    let id = *record_map
                        .get((ancestor & RECORD_MASK) as usize)
                        .context("MFT 父目录引用越界")?;
                    ensure!(
                        id != u32::MAX && nodes[id as usize].reference == ancestor,
                        "MFT 父目录引用序列不匹配"
                    );
                    if nodes[id as usize].attributes & ATTR_REPARSE_POINT != 0
                        || (!options.include_hidden
                            && nodes[id as usize].attributes & ATTR_HIDDEN != 0)
                    {
                        skip = true;
                        break;
                    }
                    ancestor = directory_names
                        .get(&ancestor)
                        .context("MFT 父目录名称缺失")?
                        .parent;
                }
                let id = if skip { u32::MAX } else { directory };
                let state = ParentState {
                    id,
                    check_files: !skip
                        && excluded
                            .iter()
                            .any(|excluded| within(excluded, &parent_key)),
                };
                parent_ids.insert(link.parent, state);
                state
            };
            if state.id == u32::MAX {
                continue;
            }
            if state.check_files {
                let name = std::str::from_utf8(
                    &arena[link.start as usize..link.start as usize + link.length as usize],
                )?;
                let full = Path::new(&directories[state.id as usize]).join(name);
                if excluded
                    .iter()
                    .any(|excluded| within(&path_key(&full.to_string_lossy()), excluded))
                {
                    continue;
                }
            }
            let modified = node
                .modified()
                .context("MFT 文件缺少真实标准信息时间，不能以零值替代")?;
            let size = if node.flags & 2 != 0 {
                stats.folders += 1;
                0
            } else {
                stats.files += 1;
                node.size
            };
            entries.push(Entry {
                name_start: link.start,
                name_len: link.length,
                parent: state.id,
                attributes: node.attributes,
                size,
                modified,
            });
        }
        stages.push(marker(
            "entries-finalized",
            started,
            &[
                ("nodes_capacity", nodes.capacity()),
                ("node_stride", std::mem::size_of::<Node>()),
                ("entries_len", entries.len()),
                ("entries_capacity", entries.capacity()),
                ("directories_len", directories.len()),
                ("directory_id_capacity", cache.capacity()),
                ("parent_state_capacity", parent_ids.capacity()),
            ],
        ));
        drop(nodes);
        drop(record_map);
        drop(cache);
        drop(parent_ids);
        stats.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let mut index = Index::from_components(entries, arena, directories, stats)?;
        stages.push(index_marker(
            "intermediates-dropped-and-sorted",
            started,
            &index,
        ));
        let end = volume.checkpoint()?;
        ensure!(
            end.id == checkpoint.id && checkpoint.next >= end.first,
            "MFT 扫描期间 USN 日志已重置或覆盖，不能确保一致性"
        );
        let replayed = replay_journal(
            &mut volume,
            checkpoint,
            end.next,
            root,
            &mut directory_names,
            &mut index,
            options,
            cancel,
        )?;
        stages.push(index_marker("usn-replay-complete", started, &index));
        index.stats.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok((index, record_count, replayed, stages))
    }

    #[allow(clippy::too_many_arguments)]
    fn replay_journal(
        volume: &mut Volume,
        start: JournalCheckpoint,
        end: u64,
        root: u64,
        names: &mut HashMap<u64, DirectoryName>,
        index: &mut Index,
        options: &ScanOptions,
        cancel: &AtomicBool,
    ) -> Result<u64> {
        let mut position = start.next;
        let mut resolver = JournalPathResolver::new(root, &index.directories[0]);
        let mut paths = HashSet::new();
        let mut records = 0;
        while position < end {
            ensure!(!cancel.load(Ordering::Relaxed), "索引已取消");
            let mut request = Vec::with_capacity(40);
            request.extend_from_slice(&position.to_le_bytes());
            request.extend_from_slice(&u32::MAX.to_le_bytes());
            request.extend_from_slice(&0u32.to_le_bytes());
            request.extend_from_slice(&0u64.to_le_bytes());
            request.extend_from_slice(&0u64.to_le_bytes());
            request.extend_from_slice(&start.id.to_le_bytes());
            let bytes = volume
                .control(FSCTL_READ_USN_JOURNAL, &request, 1024 * 1024)
                .context("无法回放扫描期间的 USN 变更")?;
            ensure!(bytes.len() >= 8, "USN 回放响应不完整");
            let next = read_u64(&bytes, 0)?;
            ensure!(next > position, "USN 回放未前进");
            let mut offset = 8;
            while offset < bytes.len() {
                let length = read_u32(&bytes, offset)? as usize;
                ensure!(
                    length >= 60 && length.is_multiple_of(8) && offset + length <= bytes.len(),
                    "USN 记录长度无效"
                );
                let record = &bytes[offset..offset + length];
                ensure!(
                    read_u16(record, 4)? == 2,
                    "USN 返回非 V2 记录，需回退兼容索引"
                );
                let usn = read_u64(record, 24)?;
                if usn >= end {
                    break;
                }
                let reference = read_u64(record, 8)?;
                let parent = read_u64(record, 16)?;
                let reason = read_u32(record, 40)?;
                let attributes = read_u32(record, 52)?;
                let name_len = read_u16(record, 56)? as usize;
                let name_offset = read_u16(record, 58)? as usize;
                ensure!(
                    name_len.is_multiple_of(2) && name_offset >= 60,
                    "USN 文件名字段无效"
                );
                let raw_name = record
                    .get(name_offset..name_offset + name_len)
                    .context("USN 文件名越界")?;
                let name = String::from_utf16(
                    &raw_name
                        .chunks_exact(2)
                        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                        .collect::<Vec<_>>(),
                )
                .context("USN 名称编码无效")?;
                ensure!(!name.contains(['\0', '/', '\\']), "USN 名称无效");
                // Use the same structural namespace rule as the initial
                // MFT result. A deferred-deletion child under reserved $Extend
                // is not a normal Win32 path; an Access5 here is not NotFound.
                if public_file_reference(reference) && public_namespace_parent(parent, root, names)?
                {
                    paths.insert(resolver.resolve(parent, names, index.names.as_bytes(), &name)?);
                }
                if attributes & ATTR_DIRECTORY != 0 && reason & (0x0000_0100 | 0x0000_2000) != 0 {
                    let (name_start, name_len) = index.intern_name(&name)?;
                    names.insert(
                        reference,
                        DirectoryName {
                            parent,
                            start: name_start,
                            length: name_len,
                            namespace: 1,
                        },
                    );
                    resolver.clear();
                }
                records += 1;
                ensure!(
                    records <= 1_000_000 && paths.len() <= 100_000,
                    "扫描期间变更过多，需重建一致索引"
                );
                offset += length;
            }
            position = next;
        }
        let paths: Vec<PathBuf> = paths.into_iter().collect();
        if !paths.is_empty() {
            index.refresh_paths(&paths, options)?;
        }
        Ok(records)
    }

    #[cfg(test)]
    mod parser_tests {
        use super::*;
        #[test]
        fn reserved_segments_and_descendants_are_structural_not_name_filters() {
            let root = (9u64 << 48) | 5;
            let internal = (4u64 << 48) | 11;
            let deleted = (3u64 << 48) | 100;
            let ordinary = (2u64 << 48) | 200;
            for segment in 0..16 {
                assert_eq!(public_file_reference((77u64 << 48) | segment), segment == 5);
            }
            assert!(public_file_reference(16));
            let mut names = HashMap::new();
            let name = |parent| DirectoryName {
                parent,
                start: 0,
                length: 0,
                namespace: 1,
            };
            names.insert(internal, name(root));
            names.insert(deleted, name(internal));
            names.insert(ordinary, name(root));
            assert!(public_namespace_parent(root, root, &names).unwrap());
            assert!(public_namespace_parent(ordinary, root, &names).unwrap());
            assert!(!public_namespace_parent(internal, root, &names).unwrap());
            assert!(!public_namespace_parent(deleted, root, &names).unwrap());
            // Unknown sequence/parent remains a real consistency failure.
            assert!(public_namespace_parent((88u64 << 48) | 200, root, &names).is_err());
            names.insert(ordinary, name(ordinary));
            assert!(public_namespace_parent(ordinary, root, &names).is_err());
        }

        fn fixture() -> Vec<u8> {
            let mut bytes = vec![0; 1024];
            bytes[..4].copy_from_slice(b"FILE");
            bytes[4..6].copy_from_slice(&48u16.to_le_bytes());
            bytes[6..8].copy_from_slice(&3u16.to_le_bytes());
            bytes[16..18].copy_from_slice(&7u16.to_le_bytes());
            bytes[20..22].copy_from_slice(&56u16.to_le_bytes());
            bytes[22..24].copy_from_slice(&1u16.to_le_bytes());
            bytes[48..54].copy_from_slice(&[0xaa, 0xbb, 0, 0, 0, 0]);
            let standard = 56;
            bytes[standard..standard + 4].copy_from_slice(&0x10u32.to_le_bytes());
            bytes[standard + 4..standard + 8].copy_from_slice(&72u32.to_le_bytes());
            bytes[standard + 16..standard + 20].copy_from_slice(&48u32.to_le_bytes());
            bytes[standard + 20..standard + 22].copy_from_slice(&24u16.to_le_bytes());
            bytes[standard + 32..standard + 40]
                .copy_from_slice(&((1_700_000_123u64 + 11_644_473_600) * 10_000_000).to_le_bytes());
            bytes[standard + 56..standard + 60].copy_from_slice(&0x8000_0030u32.to_le_bytes());
            let name_offset = standard + 72;
            let name: Vec<u16> = "中文文档.txt".encode_utf16().collect();
            let value_len = 66 + name.len() * 2;
            let attr_len = (24 + value_len).div_ceil(8) * 8;
            bytes[name_offset..name_offset + 4].copy_from_slice(&0x30u32.to_le_bytes());
            bytes[name_offset + 4..name_offset + 8]
                .copy_from_slice(&(attr_len as u32).to_le_bytes());
            bytes[name_offset + 16..name_offset + 20]
                .copy_from_slice(&(value_len as u32).to_le_bytes());
            bytes[name_offset + 20..name_offset + 22].copy_from_slice(&24u16.to_le_bytes());
            bytes[name_offset + 24..name_offset + 32]
                .copy_from_slice(&0x0009_0000_0000_0005u64.to_le_bytes());
            bytes[name_offset + 88] = name.len() as u8;
            bytes[name_offset + 89] = 1;
            for (id, character) in name.iter().enumerate() {
                bytes[name_offset + 90 + id * 2..name_offset + 92 + id * 2]
                    .copy_from_slice(&character.to_le_bytes());
            }
            let data_offset = name_offset + attr_len;
            bytes[data_offset..data_offset + 4].copy_from_slice(&0x80u32.to_le_bytes());
            bytes[data_offset + 4..data_offset + 8].copy_from_slice(&32u32.to_le_bytes());
            bytes[data_offset + 16..data_offset + 20].copy_from_slice(&7u32.to_le_bytes());
            bytes[data_offset + 20..data_offset + 22].copy_from_slice(&24u16.to_le_bytes());
            bytes[data_offset + 24..data_offset + 31].copy_from_slice(b"content");
            bytes[data_offset + 32..data_offset + 36].copy_from_slice(&u32::MAX.to_le_bytes());
            bytes[24..28].copy_from_slice(&((data_offset + 36) as u32).to_le_bytes());
            bytes[510..512].copy_from_slice(&[0xaa, 0xbb]);
            bytes[1022..1024].copy_from_slice(&[0xaa, 0xbb]);
            bytes
        }
        fn volume() -> Volume {
            Volume {
                file: tempfile::tempfile().unwrap(),
                sector: 512,
                cluster: 4096,
                record: 1024,
                mft_length: 1024,
                mft_lcn: 0,
                total_bytes: 1024 * 1024,
            }
        }

        #[test]
        fn resident_record_preserves_unicode_reference_size_and_si_time() {
            let mut arena = Vec::new();
            let mut links = Vec::new();
            let record = parse_record(
                &mut volume(),
                &mut fixture(),
                42,
                false,
                Some(NameSink {
                    arena: &mut arena,
                    links: &mut links,
                }),
            )
            .unwrap()
            .unwrap();
            assert_eq!(record.reference, 0x0007_0000_0000_002a);
            assert_eq!(record.modified, Some(1_700_000_123));
            assert_eq!(record.size, Some(7));
            assert_eq!(record.attributes, Some(0x20));
            assert_eq!(links.len(), 1);
            assert_eq!(std::str::from_utf8(&arena).unwrap(), "中文文档.txt");
            assert_eq!(links[0].parent, 0x0009_0000_0000_0005);
            assert_eq!(std::mem::size_of::<Node>(), 32);
            assert_eq!(Node::new(&record).modified(), record.modified);
        }

        fn fixed_ioctl_fixture() -> Vec<u8> {
            let mut bytes = fixture();
            fixup_record(&mut bytes).unwrap();
            bytes[18..20].copy_from_slice(&1u16.to_le_bytes());
            bytes[28..32].copy_from_slice(&1024u32.to_le_bytes());
            bytes[44..48].copy_from_slice(&42u32.to_le_bytes());
            bytes
        }

        fn ioctl_response(record: &[u8], ordinal: u64) -> Vec<u8> {
            let mut output = Vec::new();
            output.extend_from_slice(&ordinal.to_le_bytes());
            output.extend_from_slice(&(record.len() as u32).to_le_bytes());
            output.extend_from_slice(record);
            output
        }

        fn duplicate_filename(record: &mut [u8], namespace: u8) {
            let first = read_u16(record, 20).unwrap() as usize;
            let name_start = first + read_u32(record, first + 4).unwrap() as usize;
            assert_eq!(read_u32(record, name_start).unwrap(), 0x30);
            let length = read_u32(record, name_start + 4).unwrap() as usize;
            let mut name = record[name_start..name_start + length].to_vec();
            let value = read_u16(&name, 20).unwrap() as usize;
            name[value + 65] = namespace;
            let used = read_u32(record, 24).unwrap() as usize;
            let end = used - 4;
            record[end..end + length].copy_from_slice(&name);
            record[end + length..end + length + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            record[24..28].copy_from_slice(&((used + length) as u32).to_le_bytes());
            let count = read_u16(record, 18).unwrap() + 1;
            record[18..20].copy_from_slice(&count.to_le_bytes());
        }

        #[test]
        fn exact_ioctl_record_uses_standard_data_and_counts_dos_separately() {
            let mut bytes = fixed_ioctl_fixture();
            // FILE_NAME's cached size/time are zero in the fixture. They must
            // not replace the real resident DATA length and STANDARD_INFO time.
            duplicate_filename(&mut bytes, 2);
            let output = ioctl_response(&bytes, 42);
            let metadata = exact_metadata::decode_record(
                &mut volume(),
                &output,
                (7u64 << 48) | 42,
                (9u64 << 48) | 5,
                "中文文档.txt",
                0x1234_5678_90ab_cdef,
            )
            .unwrap();
            assert_eq!(metadata.name, "中文文档.txt");
            assert_eq!(metadata.attributes, 0x20);
            assert_eq!(metadata.size, 7);
            assert_eq!(metadata.modified, 1_700_000_123);
            assert_eq!(metadata.links, 1);
            assert_eq!(metadata.proof.raw_filename_attributes, 2);
            assert_eq!(metadata.proof.logical_links, 1);
            assert_eq!(metadata.proof.file_reference, (7u64 << 48) | 42);

            // One DOS + one Win32 + another, distinct POSIX name means two
            // logical links, not the three FILE_NAME attributes in the header.
            duplicate_filename(&mut bytes, 0);
            let first = read_u16(&bytes, 20).unwrap() as usize;
            let first_name = first + read_u32(&bytes, first + 4).unwrap() as usize;
            let name_length = read_u32(&bytes, first_name + 4).unwrap() as usize;
            let last_name = read_u32(&bytes, 24).unwrap() as usize - 4 - name_length;
            let value = last_name + read_u16(&bytes, last_name + 20).unwrap() as usize;
            let replacement: Vec<_> = "另个链接.txt".encode_utf16().collect();
            assert_eq!(replacement.len(), bytes[value + 64] as usize);
            for (id, unit) in replacement.iter().enumerate() {
                bytes[value + 66 + id * 2..value + 68 + id * 2]
                    .copy_from_slice(&unit.to_le_bytes());
            }
            let metadata = exact_metadata::decode_record(
                &mut volume(),
                &ioctl_response(&bytes, 42),
                (7u64 << 48) | 42,
                (9u64 << 48) | 5,
                "中文文档.txt",
                1,
            )
            .unwrap();
            assert_eq!(metadata.links, 2);
            assert_eq!(metadata.proof.raw_filename_attributes, 3);
        }

        #[test]
        fn exact_ioctl_record_rejects_identity_incomplete_and_unfixed_inputs() {
            let original = fixed_ioctl_fixture();
            let serial = 0x7cec_1a39_ec1a_c3f6u64;
            let mut volume_info = vec![0; 128];
            volume_info[..8].copy_from_slice(&(serial ^ (1u64 << 32)).to_le_bytes());
            assert!(exact_metadata::verify_volume_serial(serial, &volume_info).is_err());
            volume_info[..8].copy_from_slice(&serial.to_le_bytes());
            exact_metadata::verify_volume_serial(serial, &volume_info).unwrap();
            let mut cases = Vec::new();
            let mut wrong_ordinal = ioctl_response(&original, 41);
            cases.push(("nearest earlier", wrong_ordinal.clone()));
            wrong_ordinal[..8].copy_from_slice(&((8u64 << 48) | 42).to_le_bytes());
            cases.push(("returned sequence", wrong_ordinal));
            let mut raw_disk = fixture();
            raw_disk[18..20].copy_from_slice(&1u16.to_le_bytes());
            raw_disk[28..32].copy_from_slice(&1024u32.to_le_bytes());
            cases.push(("unfixed USA", ioctl_response(&raw_disk, 42)));
            for (label, offset, value) in [
                ("header sequence", 16usize, 8u64),
                ("not in use", 22, 0),
                ("directory", 22, 3),
                ("extension", 32, 1),
                ("header record number", 44, 43),
                ("filename count", 18, 2),
                ("bad USA tail", 510, 1),
            ] {
                let mut bytes = original.clone();
                if offset == 32 {
                    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
                } else if offset == 44 {
                    bytes[offset..offset + 4].copy_from_slice(&(value as u32).to_le_bytes());
                } else {
                    bytes[offset..offset + 2].copy_from_slice(&(value as u16).to_le_bytes());
                }
                cases.push((label, ioctl_response(&bytes, 42)));
            }
            let first = read_u16(&original, 20).unwrap() as usize;
            let name = first + read_u32(&original, first + 4).unwrap() as usize;
            let data = name + read_u32(&original, name + 4).unwrap() as usize;
            for (label, offset) in [("named SI", first), ("named FN", name)] {
                let mut bytes = original.clone();
                bytes[offset + 9] = 1;
                cases.push((label, ioctl_response(&bytes, 42)));
            }
            for (label, offset, kind) in [
                ("attribute list", data, 0x20u32),
                ("missing data", data, 0x90),
                ("missing SI", first, 0x90),
            ] {
                let mut bytes = original.clone();
                bytes[offset..offset + 4].copy_from_slice(&kind.to_le_bytes());
                cases.push((label, ioctl_response(&bytes, 42)));
            }
            let mut reparse = original.clone();
            reparse[first + 56..first + 60].copy_from_slice(&0x420u32.to_le_bytes());
            cases.push(("reparse", ioctl_response(&reparse, 42)));
            let mut duplicate = original.clone();
            duplicate_filename(&mut duplicate, 1);
            cases.push(("duplicate nonDOS", ioctl_response(&duplicate, 42)));
            let mut truncated = ioctl_response(&original, 42);
            truncated.pop();
            cases.push(("truncated", truncated));
            for (label, output) in cases {
                assert!(
                    exact_metadata::decode_record(
                        &mut volume(),
                        &output,
                        (7u64 << 48) | 42,
                        (9u64 << 48) | 5,
                        "中文文档.txt",
                        1
                    )
                    .is_err(),
                    "{label}"
                );
            }
            let output = ioctl_response(&original, 42);
            for (parent, name) in [
                ((8u64 << 48) | 5, "中文文档.txt"),
                ((9u64 << 48) | 5, "中文文档.TXT"),
            ] {
                assert!(
                    exact_metadata::decode_record(
                        &mut volume(),
                        &output,
                        (7u64 << 48) | 42,
                        parent,
                        name,
                        1
                    )
                    .is_err()
                );
            }
        }

        #[test]
        fn corrupted_attribute_length_is_rejected_before_access() {
            let mut bytes = fixture();
            bytes[60..64].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(parse_record(&mut volume(), &mut bytes, 42, false, None).is_err());
        }

        #[test]
        fn compact_node_keeps_zero_timestamp_distinct_from_missing_metadata() {
            let mut record = parse_record(&mut volume(), &mut fixture(), 42, false, None)
                .unwrap()
                .unwrap();
            record.modified = None;
            let mut node = Node::new(&record);
            assert_eq!(std::mem::size_of::<Node>(), 32);
            assert_eq!(node.modified(), None);
            node.update(Some(0), Some(0));
            assert_eq!(node.modified(), Some(0));
            assert_eq!(node.size, 0);
        }

        #[test]
        fn shared_directory_ids_preserve_full_reference_and_detect_cycles() {
            let root = 0x0001_0000_0000_0005;
            let parent = 0x0012_0000_0000_0006;
            let child = 0x0013_0000_0000_0007;
            let arena = b"parentchild";
            let mut names = HashMap::from([
                (
                    parent,
                    DirectoryName {
                        parent: root,
                        start: 0,
                        length: 6,
                        namespace: 1,
                    },
                ),
                (
                    child,
                    DirectoryName {
                        parent,
                        start: 6,
                        length: 5,
                        namespace: 1,
                    },
                ),
            ]);
            let mut cache = HashMap::new();
            let mut directories = vec!["D:\\".to_owned()];
            let id =
                directory_id(child, root, &names, arena, &mut cache, &mut directories).unwrap();
            assert_eq!(directories[id as usize], "D:\\parent\\child");
            assert_eq!(
                directory_id(child, root, &names, arena, &mut cache, &mut directories).unwrap(),
                id
            );
            assert_eq!(directories.len(), 3);
            assert!(
                directory_id(
                    child ^ (1 << 48),
                    root,
                    &names,
                    arena,
                    &mut cache,
                    &mut directories
                )
                .is_err()
            );
            names.get_mut(&parent).unwrap().parent = child;
            cache.clear();
            assert!(
                directory_id(child, root, &names, arena, &mut cache, &mut directories).is_err()
            );
        }

        #[test]
        fn journal_paths_preserve_mft_parent_ids_and_directory_metadata_fast_path() {
            use crate::watch::{Change, ChangeKind};

            let fixture = tempfile::tempdir().unwrap();
            let parent_path = fixture.path().join("parent");
            let watched_path = parent_path.join("watched");
            std::fs::create_dir_all(&watched_path).unwrap();
            let sentinel_path = watched_path.join("sentinel.txt");
            std::fs::write(&sentinel_path, b"old").unwrap();
            let root = 0x0001_0000_0000_0005;
            let parent = 0x0012_0000_0000_0200;
            let watched = 0x0013_0000_0000_0201;
            let arena = "parentwatchedsentinel.txt";
            let names = HashMap::from([
                (
                    parent,
                    DirectoryName {
                        parent: root,
                        start: 0,
                        length: 6,
                        namespace: 1,
                    },
                ),
                (
                    watched,
                    DirectoryName {
                        parent,
                        start: 6,
                        length: 7,
                        namespace: 1,
                    },
                ),
            ]);
            let directories = vec![
                fixture.path().to_str().unwrap().to_owned(),
                parent_path.to_str().unwrap().to_owned(),
                watched_path.to_str().unwrap().to_owned(),
            ];
            // The same IDs and arenas as a completed MFT scan, before USN
            // paths have been resolved. There is no spare alias parent ID.
            let mut index = Index::from_parts(
                vec![
                    Entry {
                        name_start: 0,
                        name_len: 6,
                        parent: 0,
                        attributes: ATTR_DIRECTORY,
                        size: 0,
                        modified: 0,
                    },
                    Entry {
                        name_start: 6,
                        name_len: 7,
                        parent: 1,
                        attributes: ATTR_DIRECTORY,
                        size: 0,
                        modified: 0,
                    },
                    Entry {
                        name_start: 13,
                        name_len: 12,
                        parent: 2,
                        attributes: 0,
                        size: 3,
                        modified: 0,
                    },
                ],
                arena.to_owned(),
                directories.clone(),
                IndexStats {
                    files: 1,
                    folders: 2,
                    ..Default::default()
                },
            )
            .unwrap();
            let parents: Vec<_> = index.entries.iter().map(|entry| entry.parent).collect();
            let watched_id = (0..index.entries.len())
                .find(|&id| index.full_path(id) == watched_path)
                .unwrap();
            let sentinel_id = (0..index.entries.len())
                .find(|&id| index.full_path(id) == sentinel_path)
                .unwrap();
            let options = ScanOptions {
                roots: vec![fixture.path().to_owned()],
                excluded: Vec::new(),
                include_hidden: true,
            };

            // These unreported child changes distinguish the directory's
            // metadata-only contract from an accidental full subtree scan.
            let unreported = watched_path.join("unreported.txt");
            std::fs::write(&unreported, b"not reported").unwrap();
            std::fs::write(&sentinel_path, b"new child size").unwrap();
            let mut resolver = JournalPathResolver::new(root, &index.directories[0]);
            for _ in 0..3 {
                resolver.clear();
                // This is the very resolver used by replay_journal, with a
                // non-root parent. The former code appended another parent
                // into index.directories and shadowed entries' original ID.
                let path = resolver
                    .resolve(parent, &names, index.names.as_bytes(), "watched")
                    .unwrap();
                assert_eq!(path, watched_path);
                assert_eq!(index.directories.to_vec(), directories);
                index
                    .refresh_changes(
                        &[Change {
                            path,
                            kind: ChangeKind::Modified,
                        }],
                        &options,
                    )
                    .unwrap();
                assert_eq!(index.entries.len(), 3);
                assert_eq!(index.names, arena);
                assert_eq!(index.directories.to_vec(), directories);
                assert_eq!(
                    index
                        .entries
                        .iter()
                        .map(|entry| entry.parent)
                        .collect::<Vec<_>>(),
                    parents
                );
                assert_eq!(index.full_path(watched_id), watched_path);
                assert_eq!(index.full_path(sentinel_id), sentinel_path);
                assert_eq!(index.entries[sentinel_id].size, 3);
                assert!((0..index.entries.len()).all(|id| index.full_path(id) != unreported));
                assert_eq!(
                    (index.stats.files, index.stats.folders, index.stats.errors),
                    (1, 2, 0)
                );
            }
        }

        #[test]
        fn journal_path_cache_rebuilds_ancestors_with_full_references_and_volume_anchor() {
            let root = 0x0001_0000_0000_0005;
            let parent = 0x0012_0000_0000_0200;
            let child = 0x0013_0000_0000_0201;
            let arena = b"parentchildrenamed";
            let mut names = HashMap::from([
                (
                    parent,
                    DirectoryName {
                        parent: root,
                        start: 0,
                        length: 6,
                        namespace: 1,
                    },
                ),
                (
                    child,
                    DirectoryName {
                        parent,
                        start: 6,
                        length: 5,
                        namespace: 1,
                    },
                ),
            ]);
            let mut first = JournalPathResolver::new(root, "D:\\");
            assert_eq!(
                first.resolve(child, &names, arena, "leaf.txt").unwrap(),
                PathBuf::from("D:\\parent\\child\\leaf.txt")
            );
            for (start, length, expected) in [
                (11, 7, "D:\\renamed\\child\\leaf.txt"),
                (0, 6, "D:\\parent\\child\\leaf.txt"),
                (11, 7, "D:\\renamed\\child\\leaf.txt"),
            ] {
                let ancestor = names.get_mut(&parent).unwrap();
                ancestor.start = start;
                ancestor.length = length;
                // A directory rename in replay_journal clears all FRN paths,
                // including cached descendants of the renamed ancestor.
                first.clear();
                assert_eq!(
                    first.resolve(child, &names, arena, "leaf.txt").unwrap(),
                    PathBuf::from(expected)
                );
            }
            assert_eq!(
                first.resolve(root, &names, arena, "at-root.txt").unwrap(),
                PathBuf::from("D:\\at-root.txt")
            );
            assert!(
                first
                    .resolve(parent ^ (1 << 48), &names, arena, "x")
                    .is_err()
            );
            assert!(
                first
                    .resolve(child ^ (1 << 48), &names, arena, "x")
                    .is_err()
            );
            assert!(first.resolve(root ^ (1 << 48), &names, arena, "x").is_err());
            let mut second = JournalPathResolver::new(root, "E:\\");
            assert_eq!(
                second.resolve(child, &names, arena, "leaf.txt").unwrap(),
                PathBuf::from("E:\\renamed\\child\\leaf.txt")
            );
        }

        #[test]
        fn reusable_aligned_scan_buffer_handles_fragmented_runs_and_short_tails() {
            use std::io::Write;
            let mut volume = volume();
            let data: Vec<u8> = (0..16384).map(|offset| (offset % 251) as u8).collect();
            volume.file.write_all(&data).unwrap();
            let runs = [
                Run {
                    vcn: 0,
                    clusters: 1,
                    lcn: 1,
                },
                Run {
                    vcn: 1,
                    clusters: 1,
                    lcn: 3,
                },
            ];
            let mut buffer = AlignedBuffer::new(8192, 512).unwrap();
            volume
                .read_stream_into(&runs, 0, buffer.bytes_mut())
                .unwrap();
            assert_eq!(&buffer.bytes_mut()[..4096], &data[4096..8192]);
            assert_eq!(&buffer.bytes_mut()[4096..], &data[12288..16384]);
            volume
                .read_stream_into(&runs, 4000, &mut buffer.bytes_mut()[..300])
                .unwrap();
            let expected: Vec<u8> = data[8096..8192]
                .iter()
                .chain(data[12288..12492].iter())
                .copied()
                .collect();
            assert_eq!(&buffer.bytes_mut()[..300], expected);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn runlist_handles_negative_deltas_and_rejects_sparse_or_truncated() {
        assert_eq!(
            decode_runs(&[0x11, 5, 10, 0x11, 2, 0xfd, 0], 0).unwrap(),
            vec![
                Run {
                    vcn: 0,
                    clusters: 5,
                    lcn: 10
                },
                Run {
                    vcn: 5,
                    clusters: 2,
                    lcn: 7
                }
            ]
        );
        assert!(decode_runs(&[0x01, 3, 0], 0).is_err());
        assert!(decode_runs(&[0x11, 3], 0).is_err());
        assert!(decode_runs(&[0x11, 0, 1, 0], 0).is_err());
    }
    #[test]
    fn usa_fixup_checks_every_sector_and_bounds() {
        let mut record = vec![0; 1024];
        record[..4].copy_from_slice(b"FILE");
        record[4..6].copy_from_slice(&48u16.to_le_bytes());
        record[6..8].copy_from_slice(&3u16.to_le_bytes());
        record[48..54].copy_from_slice(&[0xaa, 0xbb, 1, 2, 3, 4]);
        record[510..512].copy_from_slice(&[0xaa, 0xbb]);
        record[1022..1024].copy_from_slice(&[0xaa, 0xbb]);
        let valid = record.clone();
        fixup_record(&mut record).unwrap();
        assert_eq!(&record[510..512], &[1, 2]);
        assert_eq!(&record[1022..1024], &[3, 4]);
        let mut bad = valid;
        bad[1023] ^= 1;
        assert!(fixup_record(&mut bad).is_err());
    }
    #[test]
    fn attribute_list_preserves_full_reference_sequence() {
        let mut data = vec![0; 32];
        data[..4].copy_from_slice(&0x80u32.to_le_bytes());
        data[4..6].copy_from_slice(&32u16.to_le_bytes());
        data[16..24].copy_from_slice(&0x1234_0000_0000_002au64.to_le_bytes());
        assert_eq!(
            attribute_list_references(&data).unwrap(),
            vec![(0x80, 0x1234_0000_0000_002a)]
        );
        data[4..6].copy_from_slice(&25u16.to_le_bytes());
        assert!(attribute_list_references(&data).is_err());
    }
    #[test]
    fn ntfs_internal_attributes_cannot_become_deleted_entries() {
        assert_eq!(windows_attributes(0x8000_0016, 3), 0x16);
        assert_eq!(windows_attributes(0x8000_0016, 1), 0x6);
        assert_eq!(windows_attributes(0x1000_0020, 3), 0x30);
    }
}

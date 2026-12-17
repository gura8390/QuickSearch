//! 独立的目录索引；不调用 Everything 或其后台服务。
use crate::directory_pool::{DirectoryPool, PoolReserve};
use crate::query::{SearchOptions, SortOrder};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const ATTR_DIRECTORY: u16 = 0x10;
pub const ATTR_HIDDEN: u16 = 0x2;
pub const ATTR_REPARSE_POINT: u16 = 0x400;
// Only the in-memory Windows application catalog sets this marker.
pub(crate) const ATTR_APPLICATION_ENTRY: u16 = 0x4000;
pub const ATTR_DELETED: u16 = 0x8000;
const ATTR_RAW_MASK: u16 = 0x3fff;
const MAGIC: &[u8; 8] = b"WWSSIDX1";
// Compact wire format: names/directories are followed by 20-byte Entry rows
// and an explicit large-size side table. Old WWSSIDX1 files remain readable.
const COMPACT_MAGIC: &[u8; 8] = b"WWSSIDX2";
// High bit of the following big-size count marks a canonical (deduplicated)
// name arena. It is not a count bit; older readers never see it because it is
// only written for newly saved V2 files and masked on read.
const BIG_COUNT_NAMES_DEDUPED: u64 = 1 << 63;
// Bump if the complete natural-name order or the encoding changes.
const WAKE_NATURAL_ORDER_MAGIC: &[u8; 8] = b"JNAME003";
const WAKE_PRIORITY_ORDER_MAGIC: &[u8; 8] = b"JPRIO001";
const MAX_WAKE_ORDER_DELTA: usize = 128;
const MAX_DATABASE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_PATH_BYTES: usize = 1024 * 1024;
const INCREMENTAL_LARGE_BYTES: usize = 16 * 1024 * 1024;
const HIBERNATION_NAME_GROWTH_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const BIG_SIZE_SENTINEL: u32 = u32::MAX;
// Name-prefix keys cost 8 bytes per indexed item (~22 MiB at 2.8 million
// entries). Experiment: scan with the existing comparator instead.
// Unit tests keep the optimization enabled so its lifecycle stays covered;
// release builds trade the ~22 MiB table for the slower comparator.
const ENABLE_NAME_PREFIX_KEYS: bool = cfg!(test);

pub(crate) fn entry_size_u32(size: u64) -> u32 {
    if size >= BIG_SIZE_SENTINEL as u64 {
        BIG_SIZE_SENTINEL
    } else {
        size as u32
    }
}

pub(crate) fn entry_time_u32(seconds: u64) -> u32 {
    seconds.min(u32::MAX as u64) as u32
}

/// Packs the Windows attributes that the in-memory index actually consumes,
/// plus the two internal markers, into the 16-bit Entry field. The index
/// never exposes the dropped high bits; they are not interpreted anywhere.
pub(crate) fn entry_attributes(raw: u32) -> u16 {
    (raw as u16 & ATTR_RAW_MASK)
        | if raw & 0x4000_0000 != 0 {
            ATTR_APPLICATION_ENTRY
        } else {
            0
        }
        | if raw & 0x8000_0000 != 0 {
            ATTR_DELETED
        } else {
            0
        }
}

#[cfg(test)]
pub(crate) fn entry_attributes_u32(attributes: u16) -> u32 {
    u32::from(attributes & ATTR_RAW_MASK)
        | if attributes & ATTR_APPLICATION_ENTRY != 0 {
            0x4000_0000
        } else {
            0
        }
        | if attributes & ATTR_DELETED != 0 {
            0x8000_0000
        } else {
            0
        }
}

fn wake_order_magic(sort: SortOrder) -> Result<&'static [u8; 8]> {
    match sort {
        SortOrder::Name => Ok(WAKE_NATURAL_ORDER_MAGIC),
        SortOrder::Preferred => Ok(WAKE_PRIORITY_ORDER_MAGIC),
        _ => anyhow::bail!("休眠排序方式无效"),
    }
}

// Only the opt-in presentation verifier enables this diagnostic. In ordinary
// operation no timestamps, JSON values or path copies are created for it.
static REFRESH_TRACE_PATH: OnceLock<PathBuf> = OnceLock::new();

pub fn enable_refresh_trace(path: &Path) {
    let _ = REFRESH_TRACE_PATH.set(path.to_path_buf());
}

fn refresh_trace_started() -> Option<Instant> {
    REFRESH_TRACE_PATH.get().map(|_| Instant::now())
}

fn refresh_trace(
    operation: &str,
    path: Option<&Path>,
    started: Option<Instant>,
    details: impl FnOnce() -> serde_json::Value,
) {
    let (Some(destination), Some(started)) = (REFRESH_TRACE_PATH.get(), started) else {
        return;
    };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let mut details = details();
    let Some(fields) = details.as_object_mut() else {
        return;
    };
    fields.insert("operation".into(), operation.into());
    fields.insert("elapsed_ms".into(), elapsed_ms.into());
    if let Some(path) = path {
        let text = path.to_string_lossy();
        fields.insert("path_was_lossy".into(), path.to_str().is_none().into());
        fields.insert("path".into(), text.as_ref().into());
    }
    let record = serde_json::json!({
        "kind": "engine_refresh_profile",
        "time_unix_ms": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
        "process_id": std::process::id(),
        "details": details,
    });
    // A failed optional trace must not alter indexing, retries or error totals.
    if let Ok(mut bytes) = serde_json::to_vec(&record) {
        bytes.push(b'\n');
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(destination)
        {
            let _ = file.write_all(&bytes);
        }
    }
}

fn incremental_reserve_additional(
    len: usize,
    capacity: usize,
    additional: usize,
    stride: usize,
    large_step_bytes: usize,
) -> Result<usize> {
    let required = len.checked_add(additional).context("增量索引容量溢出")?;
    if required <= capacity {
        return Ok(0);
    }
    let step = if capacity.saturating_mul(stride) >= INCREMENTAL_LARGE_BYTES {
        (large_step_bytes / stride).max(1)
    } else {
        (capacity / 8).max((1024 / stride).max(1))
    };
    let target = required.max(capacity.checked_add(step).context("增量索引容量溢出")?);
    Ok(target - len)
}

fn reserve_incremental_vec<T>(
    values: &mut Vec<T>,
    additional: usize,
    large_step_bytes: usize,
) -> Result<()> {
    let reserve = incremental_reserve_additional(
        values.len(),
        values.capacity(),
        additional,
        std::mem::size_of::<T>(),
        large_step_bytes,
    )?;
    if reserve != 0 {
        let started = refresh_trace_started();
        let before_capacity = values.capacity();
        let before_pointer = values.as_ptr();
        values
            .try_reserve_exact(reserve)
            .context("内存不足，无法更新文件索引")?;
        refresh_trace("buffer_growth", None, started, || {
            serde_json::json!({
                "element_type": std::any::type_name::<T>(),
                "element_bytes": std::mem::size_of::<T>(),
                "length": values.len(),
                "capacity_before": before_capacity,
                "capacity_after": values.capacity(),
                "pointer_changed": before_pointer != values.as_ptr(),
            })
        });
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Entry {
    pub name_start: u32,
    pub parent: u32,
    // Sizes below u32::MAX are stored inline. Larger files use the sentinel
    // u32::MAX and the Index::big_sizes side table, preserving the file wire
    // format without keeping an 8-byte size for every entry in memory.
    pub size: u32,
    // Unix seconds; the previous u64 representation only ever carried
    // seconds and this covers dates through 2106.
    pub modified: u32,
    pub name_len: u16,
    pub attributes: u16,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.attributes & ATTR_DIRECTORY != 0
    }
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct IndexStats {
    pub files: u64,
    pub folders: u64,
    pub errors: u64,
    pub elapsed_ms: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct IndexDiagnostic {
    pub phase: String,
    pub path: PathBuf,
    pub os_error: Option<i32>,
    pub message: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ChangeImpact {
    /// Indexed rows changed only in these parent directories. Empty means no row changes.
    Parents(Vec<u32>),
    /// Internal collection mode. Any indirect scan downgrades it to Parents.
    #[doc(hidden)]
    Direct(Vec<u32>),
    /// The batch may affect arbitrary results, for example after a root rescan.
    Unknown,
}

/// Short-lived bounded views used to compare visible query matches around a change batch.
#[derive(Debug)]
pub struct RefreshSnapshots {
    pub before: Index,
    pub after: Index,
    pub before_ids: Vec<u32>,
    pub after_ids: Vec<u32>,
}

impl ChangeImpact {
    fn mark_parent(&mut self, parent: u32) {
        if let Self::Parents(parents) | Self::Direct(parents) = self
            && parents.last() != Some(&parent)
        {
            parents.push(parent);
        }
    }

    fn indirect(&mut self) {
        if let Self::Direct(parents) = self {
            *self = Self::Parents(std::mem::take(parents));
        }
    }
}

#[derive(Debug)]
pub struct Index {
    pub(crate) entries: Vec<Entry>,
    // Sorted by id. Only the few files at or above 4 GiB are present.
    pub(crate) big_sizes: Vec<(u32, u64)>,
    // UTF-8 is guaranteed by the type; entry offsets and lengths remain byte based.
    pub(crate) names: String,
    pub(crate) directories: DirectoryPool,
    names_deduped: bool,
    pub stats: IndexStats,
    incremental: IncrementalState,
    diagnostics: Vec<IndexDiagnostic>,
    name_order: Mutex<NameOrderCache>,
    // None inside the initialized cell disables this optional optimization
    // after a failed allocation/invalid internal record. Queries stay usable.
    name_prefixes: OnceLock<Option<Vec<u64>>>,
    name_grams: OnceLock<Option<crate::name_gram::NameGram>>,
}

#[derive(Clone, Default, Debug, Serialize)]
pub struct NameOrderStats {
    pub builds: u64,
    pub merges: u64,
    pub build_ms: f64,
    pub merge_ms: f64,
    pub published_results: u64,
    pub publish_ms: f64,
    pub base_len: usize,
    pub dirty_len: usize,
    pub base_capacity_bytes: usize,
    pub dirty_capacity_bytes: usize,
    pub bitmap_capacity_bytes: usize,
    pub typed_prefix_capacity_bytes: usize,
    pub buffer_capacity_bytes: usize,
    // Separate from buffer_capacity_bytes: estimated_bytes counts this
    // optional comparison-key allocation independently, exactly once.
    pub prefix_len: usize,
    pub prefix_capacity_bytes: usize,
    pub gram_len: usize,
    pub gram_capacity_bytes: usize,
}

#[derive(Clone, Debug)]
pub struct NameOrderSnapshot {
    sort: SortOrder,
    pub base: Arc<Vec<u32>>,
    pub dirty_ids: Arc<Vec<u32>>,
    pub dirty_words: Arc<Vec<u64>>,
    pub stats: NameOrderStats,
}

impl NameOrderSnapshot {
    pub fn is_dirty(&self, id: u32) -> bool {
        self.dirty_words
            .get(id as usize / 64)
            .is_some_and(|word| word & (1u64 << (id % 64)) != 0)
    }
}

#[derive(Default, Debug)]
struct NameOrderCache {
    sort: Option<SortOrder>,
    verified_wake_order: bool,
    base: Arc<Vec<u32>>,
    dirty_ids: Arc<Vec<u32>>,
    dirty_words: Arc<Vec<u64>>,
    typed_prefix: Option<Arc<crate::query::TypedNamePrefix>>,
    stats: NameOrderStats,
}

impl NameOrderCache {
    fn stats(&self) -> NameOrderStats {
        let mut stats = self.stats.clone();
        stats.base_len = self.base.len();
        stats.dirty_len = self.dirty_ids.len();
        stats.base_capacity_bytes = self.base.capacity() * 4;
        stats.dirty_capacity_bytes = self.dirty_ids.capacity() * 4;
        stats.bitmap_capacity_bytes = self.dirty_words.capacity() * 8;
        stats.typed_prefix_capacity_bytes = self
            .typed_prefix
            .as_ref()
            .map_or(0, |prefix| prefix.capacity_bytes());
        stats.buffer_capacity_bytes = stats.base_capacity_bytes
            + stats.dirty_capacity_bytes
            + stats.bitmap_capacity_bytes
            + stats.typed_prefix_capacity_bytes;
        stats
    }

    fn mark_dirty(&mut self, id: usize) {
        self.typed_prefix = None;
        if self.sort.is_none() {
            return;
        }
        let words = Arc::make_mut(&mut self.dirty_words);
        if id / 64 >= words.len() {
            words.resize(id / 64 + 1, 0);
        }
        let mask = 1u64 << (id % 64);
        if words[id / 64] & mask == 0 {
            words[id / 64] |= mask;
            Arc::make_mut(&mut self.dirty_ids).push(id as u32);
        }
    }
}

#[derive(Default, Debug)]
struct IncrementalState {
    sorted_len: usize,
    // 目录路径仍只保存一份。哈希碰撞时检查原串并回退查找，不能误配。
    directory_lookup: Option<crate::directory_lookup::DirectoryLookup>,
    delta_lookup: HashMap<(u32, u64), Vec<usize>>,
    original_names: HashMap<usize, (u32, u16)>,
    deleted_count: usize,
    // Bytes in the name pool after its last exact interning pass. Appends are
    // bounded across hibernations, so sparse changes need no full-table pass.
    interned_name_bytes: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct ScanOptions {
    pub roots: Vec<PathBuf>,
    pub excluded: Vec<PathBuf>,
    pub include_hidden: bool,
}

#[derive(Clone, Debug)]
pub struct ScanProgress {
    pub files: u64,
    pub folders: u64,
    pub errors: u64,
    pub current: String,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            excluded: Vec::new(),
            include_hidden: true,
        }
    }
}

/// 过滤当前不存在的索引根（如已拔出的移动硬盘、已卸载的盘符）。
/// 其余根照常建立索引和监测；盘符重新出现后范围随之变化并触发重建。
/// 全部根都不存在时原样返回，由建立索引流程报告明确错误。
pub fn present_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let present: Vec<PathBuf> = roots
        .iter()
        .filter(|root| root_present(root))
        .cloned()
        .collect();
    if present.is_empty() {
        roots.to_vec()
    } else {
        present
    }
}

fn root_present(root: &Path) -> bool {
    match fs::metadata(root) {
        Ok(_) => true,
        // 2/3：文件或路径不存在；15：找不到驱动器；21：设备未就绪；
        // 53/67：网络路径或共享名不存在。权限不足等其他错误保留该根，照常记录失败。
        Err(error) => !(error.kind() == std::io::ErrorKind::NotFound
            || matches!(error.raw_os_error(), Some(2 | 3 | 15 | 21 | 53 | 67))),
    }
}

impl Index {
    pub fn empty() -> Self {
        Self {
            entries: Vec::new(),
            big_sizes: Vec::new(),
            names: String::new(),
            directories: DirectoryPool::new(),
            names_deduped: true,
            stats: IndexStats::default(),
            incremental: IncrementalState::default(),
            diagnostics: Vec::new(),
            name_order: Mutex::new(NameOrderCache::default()),
            name_prefixes: OnceLock::new(),
            name_grams: OnceLock::new(),
        }
    }

    pub(crate) fn from_components(
        entries: Vec<Entry>,
        big_sizes: Vec<(u32, u64)>,
        names: Vec<u8>,
        directories: Vec<String>,
        stats: IndexStats,
    ) -> Result<Self> {
        Self::from_parts_inner(
            entries,
            big_sizes,
            String::from_utf8(names).context("索引名称编码损坏")?,
            directories,
            stats,
            false,
        )
    }

    pub fn from_parts(
        entries: Vec<Entry>,
        names: String,
        directories: Vec<String>,
        stats: IndexStats,
    ) -> Result<Self> {
        Self::from_parts_inner(entries, Vec::new(), names, directories, stats, false)
    }

    /// Build a small, in-memory searchable view of Windows launch entries.
    /// The display name may contain punctuation unavailable in a file name.
    pub fn from_application_entries(
        rows: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self> {
        let mut names = String::new();
        let mut entries = Vec::new();
        let mut targets = Vec::new();
        for (name, target) in rows {
            entries.push(Entry {
                name_start: u32::try_from(names.len())?,
                name_len: u16::try_from(name.len())?,
                parent: u32::try_from(targets.len())?,
                attributes: ATTR_APPLICATION_ENTRY,
                size: 0,
                modified: 0,
            });
            names.push_str(&name);
            targets.push(target);
        }
        let stats = IndexStats {
            files: entries.len() as u64,
            ..Default::default()
        };
        Self::from_parts_inner(entries, Vec::new(), names, targets, stats, true)
    }

    fn from_parts_inner(
        entries: Vec<Entry>,
        big_sizes: Vec<(u32, u64)>,
        names: String,
        directories: Vec<String>,
        stats: IndexStats,
        allow_display_names: bool,
    ) -> Result<Self> {
        ensure!(
            entries.len() <= u32::MAX as usize
                && names.len() <= u32::MAX as usize
                && directories.len() <= u32::MAX as usize,
            "索引容量字段无效"
        );
        ensure!(
            stats.elapsed_ms.is_finite() && stats.elapsed_ms >= 0.0,
            "索引统计字段无效"
        );
        ensure!(
            directories.iter().all(|path| !path.is_empty()
                && path.len() <= MAX_PATH_BYTES
                && !path.contains('\0')),
            "索引目录无效"
        );
        let (mut files, mut folders) = (0u64, 0u64);
        for entry in &entries {
            let start = entry.name_start as usize;
            let end = start
                .checked_add(entry.name_len as usize)
                .context("索引文件名边界溢出")?;
            let name = names.get(start..end).context("索引文件名边界损坏")?;
            ensure!(
                (entry.parent as usize) < directories.len()
                    && !name.is_empty()
                    && name != "."
                    && name != ".."
                    && if allow_display_names {
                        !name.contains('\0')
                    } else {
                        memchr::memchr3(0, b'/', b'\\', name.as_bytes()).is_none()
                    },
                "索引记录无效"
            );
            if entry.attributes & ATTR_DELETED == 0 {
                if entry.is_dir() {
                    folders += 1;
                } else {
                    files += 1;
                }
            }
        }
        ensure!(
            files == stats.files && folders == stats.folders,
            "索引类型统计不符"
        );
        let mut index = Self {
            entries,
            big_sizes,
            names,
            directories: DirectoryPool::from_strings(directories)?,
            names_deduped: false,
            stats,
            incremental: IncrementalState::default(),
            diagnostics: Vec::new(),
            name_order: Mutex::new(NameOrderCache::default()),
            name_prefixes: OnceLock::new(),
            name_grams: OnceLock::new(),
        };
        index.sort_for_incremental();
        Ok(index)
    }

    pub(crate) fn merge(&mut self, other: Self) -> Result<()> {
        ensure!(
            self.names
                .len()
                .checked_add(other.names.len())
                .is_some_and(|length| length <= u32::MAX as usize),
            "合并后的名称索引超过容量上限"
        );
        ensure!(
            self.directories
                .len()
                .checked_add(other.directories.len())
                .is_some_and(|length| length <= u32::MAX as usize),
            "合并后的目录索引超过容量上限"
        );
        ensure!(
            self.entries
                .len()
                .checked_add(other.entries.len())
                .is_some_and(|length| length <= u32::MAX as usize),
            "合并后的条目数量超过容量上限"
        );
        let Self {
            entries,
            big_sizes,
            names,
            directories,
            names_deduped: _,
            stats,
            incremental,
            diagnostics,
            name_order,
            name_prefixes,
            name_grams,
        } = other;
        drop(incremental);
        drop(name_order);
        drop(name_prefixes);
        drop(name_grams);
        self.name_prefixes.take();
        self.name_grams.take();
        self.clear_typed_name_prefix();
        self.incremental = IncrementalState::default();
        let names_offset = self.names.len() as u32;
        let parent_offset = self.directories.len() as u32;
        let entry_offset = self.entries.len() as u32;
        self.names
            .try_reserve_exact(names.len())
            .context("无法预留合并名称缓冲")?;
        self.names.push_str(&names);
        self.names_deduped = false;
        drop(names);
        self.directories.extend(&directories)?;
        self.entries
            .try_reserve_exact(entries.len())
            .context("无法预留合并条目缓冲")?;
        self.entries.extend(entries.into_iter().map(|mut entry| {
            entry.name_start += names_offset;
            entry.parent += parent_offset;
            entry
        }));
        self.big_sizes
            .extend(big_sizes.into_iter().map(|(id, size)| (id + entry_offset, size)));
        self.stats.files += stats.files;
        self.stats.folders += stats.folders;
        self.stats.errors += stats.errors;
        self.stats.elapsed_ms += stats.elapsed_ms;
        for diagnostic in diagnostics {
            if self.diagnostics.len() < 32 {
                self.diagnostics.push(diagnostic);
            }
        }
        self.sort_for_incremental();
        self.incremental.directory_lookup = None;
        Ok(())
    }

    pub fn diagnostics(&self) -> &[IndexDiagnostic] {
        &self.diagnostics
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }
    /// Full file size for an entry, including values kept in the overflow
    /// table. Callers that only need the common inline value may read
    /// `Entry::size`, but must treat `BIG_SIZE_SENTINEL` as "look it up".
    pub fn entry_size(&self, id: usize) -> u64 {
        let Some(entry) = self.entries.get(id) else {
            return 0;
        };
        if entry.size != BIG_SIZE_SENTINEL {
            return u64::from(entry.size);
        }
        self.big_sizes
            .binary_search_by_key(&(id as u32), |&(key, _)| key)
            .ok()
            .map_or(u64::from(BIG_SIZE_SENTINEL), |position| {
                self.big_sizes[position].1
            })
    }

    pub(crate) fn set_entry_size(&mut self, id: usize, size: u64) {
        let Some(entry) = self.entries.get_mut(id) else {
            return;
        };
        entry.size = entry_size_u32(size);
        let key = id as u32;
        match self.big_sizes.binary_search_by_key(&key, |&(key, _)| key) {
            Ok(position) if entry.size == BIG_SIZE_SENTINEL => {
                self.big_sizes[position].1 = size;
            }
            Ok(position) => {
                self.big_sizes.remove(position);
            }
            Err(position) if entry.size == BIG_SIZE_SENTINEL => {
                self.big_sizes.insert(position, (key, size));
            }
            Err(_) => {}
        }
    }

    pub fn names(&self) -> &str {
        &self.names
    }
    pub fn directories(&self) -> &DirectoryPool {
        &self.directories
    }

    pub fn name_order_stats(&self) -> NameOrderStats {
        let mut stats = self
            .name_order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stats();
        self.populate_prefix_stats(&mut stats);
        stats
    }

    fn populate_prefix_stats(&self, stats: &mut NameOrderStats) {
        if let Some(Some(keys)) = self.name_prefixes.get() {
            stats.prefix_len = keys.len();
            stats.prefix_capacity_bytes = keys.capacity() * 8;
        }
        if let Some(Some(grams)) = self.name_grams.get() {
            stats.gram_len = grams.len();
            stats.gram_capacity_bytes = grams.capacity_bytes();
        }
    }

    pub(crate) fn has_complete_order(&self, sort: SortOrder) -> bool {
        self.name_order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .sort
            == Some(sort)
    }

    fn complete_cached_name_order(
        &self,
        sort: SortOrder,
        verified_only: bool,
    ) -> Option<Arc<Vec<u32>>> {
        let cache = self.name_order.lock().ok()?;
        (cache.sort == Some(sort)
            && (!verified_only || cache.verified_wake_order)
            && cache.dirty_ids.is_empty()
            && cache.base.len() == (self.stats.files + self.stats.folders) as usize)
            .then(|| Arc::clone(&cache.base))
    }

    pub(crate) fn reconcile_verified_wake_order(
        &self,
        sort: SortOrder,
    ) -> Result<Option<Arc<Vec<u32>>>> {
        let mut cache = self
            .name_order
            .lock()
            .map_err(|_| anyhow::anyhow!("名称顺序缓存不可用"))?;
        if cache.sort != Some(sort)
            || !cache.verified_wake_order
            || cache.dirty_ids.len() > MAX_WAKE_ORDER_DELTA
        {
            return Ok(None);
        }
        let live = (self.stats.files + self.stats.folders) as usize;
        if cache.dirty_ids.is_empty() {
            return Ok((cache.base.len() == live).then(|| Arc::clone(&cache.base)));
        }

        let started = Instant::now();
        let trace = refresh_trace_started();
        let dirty_count = cache.dirty_ids.len();
        let compare =
            |left, right| crate::query::compare_ordered_name_ids(self, None, left, right, sort);
        let mut delta: Vec<_> = cache
            .dirty_ids
            .iter()
            .copied()
            .filter(|id| {
                self.entries
                    .get(*id as usize)
                    .is_some_and(|entry| entry.attributes & ATTR_DELETED == 0)
            })
            .collect();
        delta.sort_unstable_by(|left, right| compare(*left, *right));

        let base = &cache.base;
        let clean = |id: u32| {
            cache
                .dirty_words
                .get(id as usize / 64)
                .is_none_or(|word| word & (1u64 << (id % 64)) == 0)
        };
        let mut ids = Vec::new();
        if ids.try_reserve_exact(live).is_err() {
            return Ok(None);
        }
        let mut copied = 0;
        for id in delta {
            // Dirty IDs may have changed their sort key, so never compare them
            // when searching the old order. Clean IDs retain their ordering.
            let (mut low, mut high) = (copied, base.len());
            while low < high {
                let middle = low + (high - low) / 2;
                let probe = (middle..high)
                    .find(|&i| clean(base[i]))
                    .or_else(|| (low..middle).rev().find(|&i| clean(base[i])));
                let Some(probe) = probe else { break };
                if compare(base[probe], id).is_lt() {
                    low = probe + 1;
                } else {
                    high = probe;
                }
            }
            ids.extend(base[copied..low].iter().copied().filter(|&id| clean(id)));
            ids.push(id);
            copied = low;
        }
        ids.extend(base[copied..].iter().copied().filter(|&id| clean(id)));
        if ids.len() != live {
            return Ok(None);
        }
        let ids = Arc::new(ids);
        cache.base = Arc::clone(&ids);
        cache.dirty_ids = Arc::default();
        cache.dirty_words = Arc::new(vec![0; self.entries.len().div_ceil(64)]);
        cache.stats.published_results += 1;
        cache.stats.publish_ms += started.elapsed().as_secs_f64() * 1000.0;
        refresh_trace(
            "wake_name_order_delta",
            None,
            trace,
            || serde_json::json!({"dirty_ids":dirty_count,"entries":live}),
        );
        Ok(Some(ids))
    }

    pub(crate) fn write_wake_order(
        &self,
        path: &Path,
        db_checksum: u64,
        sort: SortOrder,
    ) -> Result<bool> {
        // Preparation can reorder entry IDs and clear a previously warm
        // cache. Hibernation only saves an order that can still be reused.
        let started = refresh_trace_started();
        let order_stats = self.name_order_stats();
        let built = self.has_complete_order(sort);
        if !built || order_stats.dirty_len > MAX_WAKE_ORDER_DELTA {
            refresh_trace(
                "wake_name_order_skip",
                None,
                started,
                || serde_json::json!({"built":built,"dirty_ids":order_stats.dirty_len}),
            );
            return Ok(false);
        }
        let reused = self
            .complete_cached_name_order(sort, false)
            .or_else(|| self.reconcile_verified_wake_order(sort).ok().flatten());
        let reused_clean = reused.is_some();
        let ids = match reused {
            Some(ids) => ids,
            None => {
                crate::query::search(
                    self,
                    "",
                    &SearchOptions {
                        sort,
                        ..Default::default()
                    },
                    usize::MAX,
                )?
                .ids
            }
        };
        let build_ms = self.name_order_stats().build_ms - order_stats.build_ms;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temporary = path.with_extension(format!("{}.{unique}.tmp", std::process::id()));
        let write_started = Instant::now();
        let result = (|| -> Result<()> {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            let mut writer = HashedWriter::new(BufWriter::with_capacity(64 * 1024, file));
            writer.write_all(wake_order_magic(sort)?)?;
            writer.write_all(&db_checksum.to_le_bytes())?;
            writer.write_all(&(ids.len() as u64).to_le_bytes())?;
            let mut wire = [0u8; 64 * 1024];
            for batch in ids.chunks(wire.len() / 4) {
                for (bytes, id) in wire.chunks_exact_mut(4).zip(batch) {
                    bytes.copy_from_slice(&id.to_le_bytes());
                }
                writer.write_all(&wire[..batch.len() * 4])?;
            }
            let checksum = writer.checksum;
            writer.inner.write_all(&checksum.to_le_bytes())?;
            writer.inner.flush()?;
            writer.inner.get_ref().sync_all()?;
            drop(writer);
            atomic_replace(&temporary, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        refresh_trace("wake_name_order_write", None, started, || {
            serde_json::json!({"reused_clean":reused_clean,"entries":ids.len(),
                "bytes":32+ids.len()*4,"cache_build_ms":build_ms,
                "write_ms":write_started.elapsed().as_secs_f64()*1000.0,"ok":result.is_ok(),"sort":sort})
        });
        result.map(|()| true)
    }

    fn attach_wake_order(
        &mut self,
        path: &Path,
        db_checksum: u64,
        sort: SortOrder,
    ) -> Result<usize> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1).custom_flags(0x0020_0000);
        }
        let file = options.open(path)?;
        let metadata = file.metadata()?;
        let live = (self.stats.files + self.stats.folders) as usize;
        ensure!(
            metadata.is_file()
                && !metadata.file_type().is_symlink()
                && metadata.len() == 32 + 4 * live as u64,
            "休眠排序文件无效或长度不符"
        );
        let mut reader = HashedReader::new(BufReader::with_capacity(64 * 1024, file));
        let mut magic = [0; 8];
        reader.read_exact(&mut magic)?;
        ensure!(
            &magic == wake_order_magic(sort)?
                && reader.u64()? == db_checksum
                && reader.u64()? == live as u64,
            "休眠排序版本或数据库校验值不符"
        );
        let mut ids = Vec::new();
        ids.try_reserve_exact(live)?;
        let has_deleted = live != self.entries.len();
        let mut seen = vec![0u64; self.entries.len().div_ceil(64)];
        let mut wire = [0u8; 64 * 1024];
        while ids.len() < live {
            let count = (live - ids.len()).min(wire.len() / 4);
            reader.read_exact(&mut wire[..count * 4])?;
            for chunk in wire[..count * 4].chunks_exact(4) {
                let id = u32::from_le_bytes(chunk.try_into()?);
                let pos = id as usize;
                ensure!(
                    pos < self.entries.len()
                        && (!has_deleted || self.entries[pos].attributes & ATTR_DELETED == 0),
                    "休眠排序包含无效或已删除编号"
                );
                let bit = 1u64 << (pos % 64);
                ensure!(seen[pos / 64] & bit == 0, "休眠排序包含重复编号");
                seen[pos / 64] |= bit;
                ids.push(id);
            }
        }
        let mut trailer = [0; 8];
        reader.inner.read_exact(&mut trailer)?;
        ensure!(
            reader.checksum == u64::from_le_bytes(trailer),
            "休眠排序校验失败"
        );
        // The checksum binds the exact ID order to the validated snapshot.
        // Mutations after load continue through the existing dirty-ID ledger.
        seen.fill(0);
        let cache = self.name_order.get_mut().unwrap_or_else(|e| e.into_inner());
        cache.base = Arc::new(ids);
        cache.dirty_words = Arc::new(seen);
        cache.sort = Some(sort);
        cache.verified_wake_order = true;
        Ok(live)
    }

    pub(crate) fn typed_name_prefix(&self) -> Option<Arc<crate::query::TypedNamePrefix>> {
        self.name_order.lock().ok()?.typed_prefix.clone()
    }

    pub(crate) fn publish_typed_name_prefix(&self, prefix: Arc<crate::query::TypedNamePrefix>) {
        if let Ok(mut cache) = self.name_order.lock()
            && cache
                .typed_prefix
                .as_ref()
                .is_none_or(|old| old.limit < prefix.limit)
        {
            cache.typed_prefix = Some(prefix);
        }
    }

    fn clear_typed_name_prefix(&mut self) {
        self.name_order
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .typed_prefix = None;
    }

    pub(crate) fn existing_name_gram(&self) -> Option<&crate::name_gram::NameGram> {
        self.name_grams.get()?.as_ref()
    }

    pub(crate) fn name_gram_snapshot(&self) -> Option<&crate::name_gram::NameGram> {
        if self.entries.len() < crate::parallel::MIN_PARALLEL_ENTRIES {
            return None;
        }
        self.name_grams
            .get_or_init(|| {
                crate::name_gram::NameGram::build(self.entries.len(), |id| {
                    let entry = &self.entries[id];
                    // Invalid entries must remain candidates, so checked_candidate
                    // still emits the same boundary error as the reference path.
                    if entry.parent as usize >= self.directories.len() {
                        return None;
                    }
                    let start = entry.name_start as usize;
                    let end = start.checked_add(entry.name_len as usize)?;
                    self.names.get(start..end)
                })
            })
            .as_ref()
    }

    fn append_name_gram(&mut self, name: &str, parent: u32) {
        let expected = self.entries.len();
        let name = ((parent as usize) < self.directories.len()).then_some(name);
        if let Some(slot) = self.name_grams.get_mut()
            && let Some(grams) = slot
            && (grams.len().checked_add(1) != Some(expected) || !grams.append(name))
        {
            *slot = None;
        }
    }

    pub(crate) fn existing_name_prefix_keys(&self) -> Option<&[u64]> {
        self.name_prefixes.get()?.as_deref()
    }

    pub(crate) fn name_prefix_keys(&self) -> Option<&[u64]> {
        use rayon::prelude::*;
        if !ENABLE_NAME_PREFIX_KEYS {
            return None;
        }
        if self.entries.len() < crate::parallel::MIN_PARALLEL_ENTRIES {
            return None;
        }
        self.name_prefixes
            .get_or_init(|| {
                let mut keys = Vec::new();
                let slack = if self.entries.len() >= INCREMENTAL_LARGE_BYTES / 8 {
                    128 * 1024 / 8
                } else {
                    0
                };
                keys.try_reserve_exact(self.entries.len().checked_add(slack)?)
                    .ok()?;
                keys.resize(self.entries.len(), 0);
                let fill = |(id, key): (usize, &mut u64)| -> std::result::Result<(), ()> {
                    let entry = &self.entries[id];
                    let start = entry.name_start as usize;
                    let end = start.checked_add(entry.name_len as usize).ok_or(())?;
                    let name = self.names.get(start..end).ok_or(())?;
                    *key = crate::query::name_prefix_key(name, entry.attributes);
                    Ok(())
                };
                if let Some(pool) = crate::parallel::pool(self.entries.len()) {
                    pool.install(|| keys.par_iter_mut().enumerate().try_for_each(fill))
                        .ok()?;
                } else {
                    keys.iter_mut().enumerate().try_for_each(fill).ok()?;
                }
                Some(keys)
            })
            .as_deref()
    }

    fn append_name_prefix(&mut self, name: &str, attributes: u16) {
        if let Some(cache) = self.name_prefixes.get_mut()
            && let Some(keys) = cache
        {
            // Small tables are exact-sized; large tables have finite initial
            // slack. Keep later growth bounded when that slack is exhausted.
            let reserve_failed = keys.len() == keys.capacity()
                && keys
                    .try_reserve_exact((keys.capacity() / 8).clamp(128, 256 * 1024 / 8))
                    .is_err();
            if reserve_failed {
                *cache = None;
            } else {
                keys.push(crate::query::name_prefix_key(name, attributes));
            }
        }
    }

    fn build_complete_order(&self, sort: SortOrder, keys: Option<&[u64]>) -> Result<Vec<u32>> {
        let live_ids = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.attributes & ATTR_DELETED == 0)
            .map(|(id, _)| id as u32);
        let compare = |left: &u32, right: &u32| {
            crate::query::compare_name_ids_keyed(self, keys, *left, *right)
        };
        let mut ids = Vec::new();
        if sort == SortOrder::Preferred {
            // Group by type before sorting. Comparisons inside a group then
            // use the same natural order as the ungrouped Name mode.
            let group = |id: u32| crate::query::result_sort_group(self, id as usize);
            let mut counts = [0usize; 4];
            for id in live_ids.clone() {
                counts[group(id)] += 1;
            }
            let live = counts.iter().sum();
            ids.try_reserve_exact(live)
                .context("无法预留优先级顺序缓存")?;
            ids.resize(live, 0);
            let mut next = [0, counts[0], counts[0] + counts[1], live - counts[3]];
            for id in live_ids {
                let slot = &mut next[group(id)];
                ids[*slot] = id;
                *slot += 1;
            }
            let mut remaining = ids.as_mut_slice();
            for count in counts {
                let (group_ids, rest) = remaining.split_at_mut(count);
                crate::parallel::sort_unstable_by(group_ids, compare);
                remaining = rest;
            }
        } else {
            ids.try_reserve_exact(live_ids.clone().count())
                .context("无法预留名称顺序缓存")?;
            ids.extend(live_ids);
            crate::parallel::sort_unstable_by(&mut ids, compare);
        }
        Ok(ids)
    }

    #[cfg(test)]
    pub(crate) fn name_order_snapshot(&self) -> Result<NameOrderSnapshot> {
        self.complete_order_snapshot(SortOrder::Name)
    }

    pub(crate) fn complete_order_snapshot(&self, sort: SortOrder) -> Result<NameOrderSnapshot> {
        ensure!(
            matches!(sort, SortOrder::Name | SortOrder::Preferred),
            "完整排序方式无效"
        );
        let keys = if self.has_complete_order(sort) {
            self.existing_name_prefix_keys()
        } else {
            self.name_prefix_keys()
        };
        let mut cache = self
            .name_order
            .lock()
            .map_err(|_| anyhow::anyhow!("名称顺序缓存不可用"))?;
        let compare =
            |left, right| crate::query::compare_ordered_name_ids(self, keys, left, right, sort);
        if cache.sort != Some(sort) {
            let clock = Instant::now();
            cache.sort = None;
            cache.verified_wake_order = false;
            cache.base = Arc::default();
            cache.dirty_ids = Arc::default();
            cache.dirty_words = Arc::default();
            cache.base = Arc::new(self.build_complete_order(sort, keys)?);
            cache.dirty_words = Arc::new(vec![0; self.entries.len().div_ceil(64)]);
            cache.sort = Some(sort);
            cache.stats.builds += 1;
            cache.stats.build_ms += clock.elapsed().as_secs_f64() * 1000.0;
        } else if cache.dirty_ids.len() > (cache.base.len() / 20).max(4096) {
            let clock = Instant::now();
            let mut delta: Vec<_> = cache
                .dirty_ids
                .iter()
                .copied()
                .filter(|id| self.entries[*id as usize].attributes & ATTR_DELETED == 0)
                .collect();
            crate::parallel::sort_unstable_by(&mut delta, |left, right| compare(*left, *right));
            let clean = cache.base.iter().copied().filter(|id| {
                self.entries[*id as usize].attributes & ATTR_DELETED == 0
                    && cache
                        .dirty_words
                        .get(*id as usize / 64)
                        .is_none_or(|word| word & (1u64 << (*id % 64)) == 0)
            });
            // Count without another ID buffer. This read-only pass is inside
            // merge_ms, and avoids keeping a 2x-sized base after root rescans.
            let merged_len = clean
                .clone()
                .count()
                .checked_add(delta.len())
                .context("名称顺序缓存容量溢出")?;
            let mut clean = clean.peekable();
            let mut delta = delta.into_iter().peekable();
            let mut merged = Vec::new();
            merged
                .try_reserve_exact(merged_len)
                .context("无法合并名称顺序缓存")?;
            while let (Some(&left), Some(&right)) = (clean.peek(), delta.peek()) {
                if compare(left, right).is_le() {
                    merged.push(clean.next().unwrap());
                } else {
                    merged.push(delta.next().unwrap());
                }
            }
            merged.extend(clean);
            merged.extend(delta);
            cache.base = Arc::new(merged);
            cache.dirty_ids = Arc::new(Vec::new());
            cache.dirty_words = Arc::new(vec![0; self.entries.len().div_ceil(64)]);
            cache.stats.merges += 1;
            cache.stats.merge_ms += clock.elapsed().as_secs_f64() * 1000.0;
        }
        let mut stats = cache.stats();
        self.populate_prefix_stats(&mut stats);
        Ok(NameOrderSnapshot {
            sort,
            base: Arc::clone(&cache.base),
            dirty_ids: Arc::clone(&cache.dirty_ids),
            dirty_words: Arc::clone(&cache.dirty_words),
            stats,
        })
    }

    /// Publish an already validated complete order without copying IDs.
    /// The caller holds &Index for the entire scan/merge, so entries cannot
    /// change. A concurrent cache publication is detected via all three Arcs.
    /// Allocation failure keeps both the result and old cache fully usable.
    pub(crate) fn publish_complete_name_order(
        &self,
        ids: &Arc<Vec<u32>>,
        expected: &NameOrderSnapshot,
    ) -> Result<bool> {
        let started = Instant::now();
        let mut cache = self
            .name_order
            .lock()
            .map_err(|_| anyhow::anyhow!("名称顺序缓存不可用"))?;
        if cache.sort != Some(expected.sort)
            || ids.len() != (self.stats.files + self.stats.folders) as usize
            || !Arc::ptr_eq(&cache.base, &expected.base)
            || !Arc::ptr_eq(&cache.dirty_ids, &expected.dirty_ids)
            || !Arc::ptr_eq(&cache.dirty_words, &expected.dirty_words)
        {
            return Ok(false);
        }
        let mut words = Vec::new();
        words
            .try_reserve_exact(self.entries.len().div_ceil(64))
            .context("内存不足，无法发布完整名称结果缓存")?;
        words.resize(self.entries.len().div_ceil(64), 0);
        cache.base = Arc::clone(ids);
        cache.dirty_ids = Arc::new(Vec::new());
        cache.dirty_words = Arc::new(words);
        cache.stats.published_results += 1;
        cache.stats.publish_ms += started.elapsed().as_secs_f64() * 1000.0;
        Ok(true)
    }

    fn mark_parent_name_order_dirty(&mut self, parent: u32) {
        let range = self.parent_range(parent);
        let cache = self
            .name_order
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.typed_prefix = None;
        if cache.sort.is_none() {
            return;
        }
        for id in range {
            cache.mark_dirty(id);
        }
        for id in self.incremental.sorted_len..self.entries.len() {
            if self.entries[id].parent == parent {
                cache.mark_dirty(id);
            }
        }
    }

    fn record_error(&mut self, phase: &str, path: &Path, error: &std::io::Error) {
        self.stats.errors += 1;
        if self.diagnostics.len() < 32 {
            self.diagnostics.push(IndexDiagnostic {
                phase: phase.to_owned(),
                path: path.to_owned(),
                os_error: error.raw_os_error(),
                message: error.to_string(),
            });
        }
    }

    pub(crate) fn intern_name(&mut self, name: &str) -> Result<(u32, u32)> {
        let end = self
            .names
            .len()
            .checked_add(name.len())
            .context("名称索引长度溢出")?;
        ensure!(end <= u32::MAX as usize, "名称索引超过容量上限");
        self.reserve_incremental_names(name.len())?;
        let start = self.names.len() as u32;
        self.names.push_str(name);
        Ok((start, name.len() as u32))
    }

    pub fn name(&self, id: usize) -> &str {
        let item = &self.entries[id];
        // 构建/加载入口检查字节边界；String 保证池本身始终有效 UTF-8。
        &self.names[item.name_start as usize..item.name_start as usize + item.name_len as usize]
    }

    pub fn parent_path(&self, id: usize) -> &str {
        &self.directories[self.entries[id].parent as usize]
    }

    pub fn directory_path(&self, parent: u32) -> Option<&str> {
        self.directories.get(parent as usize)
    }

    pub fn full_path(&self, id: usize) -> PathBuf {
        Path::new(self.parent_path(id)).join(self.name(id))
    }

    pub fn estimated_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<Entry>()
            + self.names.capacity()
            + self.directories.stats().buffer_capacity_bytes
            + self.name_order_stats().buffer_capacity_bytes
            + self
                .name_prefixes
                .get()
                .and_then(Option::as_ref)
                .map_or(0, |keys| keys.capacity() * 8)
            + self
                .name_grams
                .get()
                .and_then(Option::as_ref)
                .map_or(0, crate::name_gram::NameGram::capacity_bytes)
    }

    fn incremental_growth(&self) -> bool {
        self.incremental.sorted_len != 0 || self.incremental.directory_lookup.is_some()
    }

    fn reserve_incremental_names(&mut self, additional: usize) -> Result<()> {
        if self.incremental_growth() {
            let reserve = incremental_reserve_additional(
                self.names.len(),
                self.names.capacity(),
                additional,
                1,
                2 * 1024 * 1024,
            )?;
            if reserve != 0 {
                let started = refresh_trace_started();
                let before_capacity = self.names.capacity();
                let before_pointer = self.names.as_ptr();
                self.names
                    .try_reserve_exact(reserve)
                    .context("内存不足，无法更新名称索引")?;
                refresh_trace("name_buffer_growth", None, started, || {
                    serde_json::json!({
                        "length": self.names.len(),
                        "capacity_before": before_capacity,
                        "capacity_after": self.names.capacity(),
                        "pointer_changed": before_pointer != self.names.as_ptr(),
                    })
                });
            }
        }
        Ok(())
    }

    fn push(
        &mut self,
        name: &str,
        parent: u32,
        attributes: u16,
        size: u64,
        modified: u64,
    ) -> Result<()> {
        let end = self
            .names
            .len()
            .checked_add(name.len())
            .context("文件名索引长度溢出")?;
        ensure!(
            end <= u32::MAX as usize && self.entries.len() < u32::MAX as usize,
            "索引超过当前版本的容量上限"
        );
        if self.incremental_growth() {
            reserve_incremental_vec(&mut self.entries, 1, 4 * 1024 * 1024)?;
            self.reserve_incremental_names(name.len())?;
        }
        let id = self.entries.len();
        self.entries.push(Entry {
            name_start: self.names.len() as u32,
            name_len: u16::try_from(name.len()).context("文件名超过容量上限")?,
            parent,
            attributes,
            size: entry_size_u32(size),
            modified: entry_time_u32(modified),
        });
        self.set_entry_size(id, size);
        self.names.push_str(name);
        self.names_deduped = false;
        self.append_name_prefix(name, attributes);
        self.append_name_gram(name, parent);
        self.name_order
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .mark_dirty(self.entries.len() - 1);
        if attributes & ATTR_DIRECTORY != 0 {
            self.stats.folders += 1;
        } else {
            self.stats.files += 1;
        }
        Ok(())
    }

    fn add_directory(&mut self, path: String, impact: &mut ChangeImpact) -> Result<u32> {
        if let Some(id) = self.directory_id(&path) {
            if &self.directories[id as usize] != path.as_str() {
                // An existing directory ID now represents different text. The
                // old path may have matched a query even if the new path does not.
                *impact = ChangeImpact::Unknown;
                let previous = self.directories[id as usize].to_owned();
                self.directories.replace(id as usize, &path)?;
                self.mark_parent_name_order_dirty(id);
                if let Some(lookup) = &self.incremental.directory_lookup {
                    lookup.replace(id, &previous, &self.directories)?;
                }
            }
            return Ok(id);
        }
        ensure!(
            self.directories.len() < u32::MAX as usize,
            "目录数量超过当前版本的容量上限"
        );
        ensure!(path.len() <= MAX_PATH_BYTES, "目录路径过长");
        let id = self.directories.len() as u32;
        self.directories.push(&path)?;
        if let Some(lookup) = &mut self.incremental.directory_lookup {
            lookup.insert(id, &self.directories)?;
        }
        Ok(id)
    }

    fn directory_id(&self, path: &str) -> Option<u32> {
        let lookup = self.incremental.directory_lookup.as_ref()?;
        lookup.find(path, &self.directories)
    }

    fn prepare_directory_lookup(&mut self) -> Result<()> {
        let trace_started = refresh_trace_started();
        let built = self.incremental.directory_lookup.is_none();
        if self.incremental.directory_lookup.is_none() {
            self.incremental.directory_lookup =
                Some(crate::directory_lookup::DirectoryLookup::from_directories(
                    &self.directories,
                    key_hash,
                    path_equal,
                )?);
        }
        refresh_trace("prepare_directory_lookup", None, trace_started, || {
            serde_json::json!({
                "built": built,
                "directories": self.directories.len(),
                "lookup_stats": self.incremental.directory_lookup.as_ref().map(|lookup| lookup.stats()),
            })
        });
        Ok(())
    }

    fn sort_for_incremental(&mut self) {
        self.name_prefixes.take();
        self.name_grams.take();
        let cache = self
            .name_order
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let stats = std::mem::take(&mut cache.stats);
        *cache = NameOrderCache {
            stats,
            ..Default::default()
        };
        let arena = self.names.as_bytes();
        if !self.big_sizes.is_empty() {
            // Only a few entries are larger than 4 GiB. Sort the entries in
            // place and move those few full-size records by their identity,
            // instead of draining every entry into a temporary (Entry, size)
            // vector. That temporary vector dominated the load peak.
            let mut full_sizes = HashMap::with_capacity(self.big_sizes.len());
            let mut identifiable = true;
            for &(id, size) in &self.big_sizes {
                let Some(entry) = self.entries.get(id as usize) else {
                    identifiable = false;
                    break;
                };
                let key = (
                    entry.name_start,
                    entry.name_len,
                    entry.parent,
                    entry.modified,
                    entry.attributes,
                );
                if full_sizes.insert(key, size).is_some() {
                    identifiable = false;
                    break;
                }
            }
            if identifiable {
                self.entries.sort_unstable_by(|left, right| {
                    left.parent.cmp(&right.parent).then_with(|| {
                        let left_name = &arena[left.name_start as usize
                            ..left.name_start as usize + left.name_len as usize];
                        let right_name = &arena[right.name_start as usize
                            ..right.name_start as usize + right.name_len as usize];
                        left_name.cmp(right_name)
                    })
                });
                let mut big_sizes = Vec::with_capacity(self.big_sizes.len());
                for (id, entry) in self.entries.iter().enumerate() {
                    if entry.size != BIG_SIZE_SENTINEL {
                        continue;
                    }
                    let key = (
                        entry.name_start,
                        entry.name_len,
                        entry.parent,
                        entry.modified,
                        entry.attributes,
                    );
                    let size = full_sizes
                        .remove(&key)
                        .expect("大文件条目标识在排序后必须仍存在");
                    big_sizes.push((id as u32, size));
                }
                debug_assert!(full_sizes.is_empty());
                self.big_sizes = big_sizes;
                self.incremental.sorted_len = self.entries.len();
                self.incremental.deleted_count = self
                    .entries
                    .iter()
                    .filter(|entry| entry.attributes & ATTR_DELETED != 0)
                    .count();
                self.incremental.original_names.clear();
                self.incremental.delta_lookup.clear();
                return;
            }
            // Entry ids are stable result identities, but sorting reorders the
            // array. Preserve the full sizes of >4 GiB entries while their
            // compact rows move to new positions.
            let mut ordered: Vec<(Entry, Option<u64>)> = self
                .entries
                .drain(..)
                .enumerate()
                .map(|(id, entry)| {
                    let size = (entry.size == BIG_SIZE_SENTINEL).then(|| {
                        self.big_sizes
                            .binary_search_by_key(&(id as u32), |&(key, _)| key)
                            .ok()
                            .map_or(u64::from(BIG_SIZE_SENTINEL), |position| {
                                self.big_sizes[position].1
                            })
                    });
                    (entry, size)
                })
                .collect();
            ordered.sort_unstable_by(|(left, _), (right, _)| {
                left.parent.cmp(&right.parent).then_with(|| {
                    let left_name = &arena
                        [left.name_start as usize..left.name_start as usize + left.name_len as usize];
                    let right_name = &arena[right.name_start as usize
                        ..right.name_start as usize + right.name_len as usize];
                    left_name.cmp(right_name)
                })
            });
            self.entries = ordered.iter().map(|(entry, _)| *entry).collect();
            self.big_sizes = ordered
                .iter()
                .enumerate()
                .filter_map(|(id, (_, size))| size.map(|size| (id as u32, size)))
                .collect();
            self.incremental.sorted_len = self.entries.len();
            self.incremental.deleted_count = self
                .entries
                .iter()
                .filter(|entry| entry.attributes & ATTR_DELETED != 0)
                .count();
            self.incremental.original_names.clear();
            self.incremental.delta_lookup.clear();
            return;
        }
        self.entries.sort_unstable_by(|left, right| {
            left.parent.cmp(&right.parent).then_with(|| {
                let left_name = &arena
                    [left.name_start as usize..left.name_start as usize + left.name_len as usize];
                let right_name = &arena[right.name_start as usize
                    ..right.name_start as usize + right.name_len as usize];
                left_name.cmp(right_name)
            })
        });
        self.incremental.sorted_len = self.entries.len();
        self.incremental.delta_lookup.clear();
        self.incremental.original_names.clear();
        self.incremental.deleted_count = self
            .entries
            .iter()
            .filter(|item| item.attributes & ATTR_DELETED != 0)
            .count();
    }

    pub(crate) fn sorted_entry_count(&self) -> usize {
        self.incremental.sorted_len
    }

    pub(crate) fn parent_range(&self, parent: u32) -> std::ops::Range<usize> {
        let entries = &self.entries[..self.incremental.sorted_len];
        entries.partition_point(|entry| entry.parent < parent)
            ..entries.partition_point(|entry| entry.parent <= parent)
    }

    fn find_entry(&self, parent: u32, name: &str) -> Option<usize> {
        if let Some(ids) = self.incremental.delta_lookup.get(&(parent, key_hash(name)))
            && let Some(&id) = ids.iter().rev().find(|&&id| {
                self.entries[id].attributes & ATTR_DELETED == 0 && path_equal(self.name(id), name)
            })
        {
            return Some(id);
        }
        let range = self.parent_range(parent);
        let entries_base = self.entries.as_ptr() as usize;
        if let Ok(offset) = self.entries[range.clone()].binary_search_by(|entry| {
            let id = (entry as *const Entry as usize - entries_base) / std::mem::size_of::<Entry>();
            let (start, length) = self
                .incremental
                .original_names
                .get(&id)
                .copied()
                .unwrap_or((entry.name_start, entry.name_len));
            let value = &self.names.as_bytes()[start as usize..start as usize + length as usize];
            value.cmp(name.as_bytes())
        }) {
            let id = range.start + offset;
            if self.entries[id].attributes & ATTR_DELETED == 0 && path_equal(self.name(id), name) {
                return Some(id);
            }
        }
        // Windows 大小写改名时原名可能不完全相同；只搜索受影响父目录。
        #[cfg(windows)]
        return range.into_iter().find(|&id| {
            self.entries[id].attributes & ATTR_DELETED == 0 && path_equal(self.name(id), name)
        });
        #[cfg(not(windows))]
        None
    }

    fn invalidate_entry(&mut self, id: usize) {
        let item = &mut self.entries[id];
        if item.attributes & ATTR_DELETED == 0 {
            if item.is_dir() {
                self.stats.folders -= 1;
            } else {
                self.stats.files -= 1;
            }
            item.attributes |= ATTR_DELETED;
            self.incremental.deleted_count += 1;
            let cache = self.name_order.get_mut().unwrap_or_else(|e| e.into_inner());
            cache.typed_prefix = None;
            // The ordinary scan checks liveness independently. The verified
            // wake merge needs the tombstone in its small sorted-ID overlay.
            if cache.verified_wake_order {
                cache.mark_dirty(id);
            }
        }
    }

    fn invalidate_subtree(&mut self, path: &str, impact: &mut ChangeImpact) {
        impact.indirect();
        let trace_started = refresh_trace_started();
        let deleted_before = self.incremental.deleted_count;
        #[cfg(windows)]
        let key: Vec<_> = ordinal_path_units(path).collect();
        #[cfg(windows)]
        let is_affected = |directory: &str| within_ordinal_path(directory, &key);
        #[cfg(not(windows))]
        let key = path.trim_end_matches(['/', '\\']);
        #[cfg(not(windows))]
        let is_affected = |directory: &str| within(directory.trim_end_matches(['/', '\\']), key);
        let affected: HashSet<u32> = self
            .directories
            .iter()
            .enumerate()
            .filter_map(|(id, directory)| is_affected(directory).then_some(id as u32))
            .collect();
        let directory_scan_ms =
            trace_started.map(|started| started.elapsed().as_secs_f64() * 1000.0);
        for &parent in &affected {
            let before = self.incremental.deleted_count;
            for id in self.parent_range(parent) {
                self.invalidate_entry(id);
            }
            if self.incremental.deleted_count != before {
                impact.mark_parent(parent);
            }
        }
        for id in self.incremental.sorted_len..self.entries.len() {
            let entry = self.entries[id];
            if entry.attributes & ATTR_DELETED == 0 && affected.contains(&entry.parent) {
                self.invalidate_entry(id);
                impact.mark_parent(entry.parent);
            }
        }
        refresh_trace(
            "invalidate_subtree",
            Some(Path::new(path)),
            trace_started,
            || {
                serde_json::json!({
                    "directories_scanned": self.directories.len(),
                    "directory_scan_ms": directory_scan_ms,
                    "affected_directories": affected.len(),
                    "invalidated_entries": self.incremental.deleted_count - deleted_before,
                    "entries": self.entries.len(),
                    "delta_entries": self.entries.len() - self.incremental.sorted_len,
                })
            },
        );
    }

    fn append_delta(
        &mut self,
        name: &str,
        parent: u32,
        attributes: u16,
        size: u64,
        modified: u64,
    ) -> Result<()> {
        let id = self.entries.len();
        self.push(name, parent, attributes, size, modified)?;
        self.incremental
            .delta_lookup
            .entry((parent, key_hash(name)))
            .or_default()
            .push(id);
        Ok(())
    }

    fn update_entry_name(&mut self, id: usize, name: &str) -> Result<()> {
        if self.name(id) == name {
            return Ok(());
        }
        let end = self
            .names
            .len()
            .checked_add(name.len())
            .context("文件名索引长度溢出")?;
        ensure!(end <= u32::MAX as usize, "文件名索引超过当前版本的容量上限");
        self.reserve_incremental_names(name.len())?;
        let entry = &mut self.entries[id];
        if id < self.incremental.sorted_len {
            self.incremental
                .original_names
                .entry(id)
                .or_insert((entry.name_start, entry.name_len));
        }
        entry.name_start = self.names.len() as u32;
        entry.name_len = u16::try_from(name.len()).context("文件名超过容量上限")?;
        self.names.push_str(name);
        self.names_deduped = false;
        if let Some(Some(keys)) = self.name_prefixes.get_mut() {
            keys[id] = crate::query::name_prefix_key(name, entry.attributes);
        }
        if let Some(slot) = self.name_grams.get_mut()
            && let Some(grams) = slot
            && !grams.update(
                id,
                ((entry.parent as usize) < self.directories.len()).then_some(name),
            )
        {
            *slot = None;
        }
        let ids = self
            .incremental
            .delta_lookup
            .entry((entry.parent, key_hash(name)))
            .or_default();
        if !ids.contains(&id) {
            ids.push(id);
        }
        self.mark_entry_name_order_dirty(id);
        Ok(())
    }

    fn mark_entry_name_order_dirty(&mut self, id: usize) {
        self.name_order
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .mark_dirty(id);
    }

    /// 处理通知中的文件和目录。已有文件原位更新，新文件只追加小型增量表。
    /// 目录变化只重扫该子树；不会因单个文件事件重建整个索引。
    pub fn refresh_paths(&mut self, paths: &[PathBuf], options: &ScanOptions) -> Result<()> {
        prepare_path_keys()?;
        self.refresh_paths_inner(
            paths,
            options,
            true,
            &mut ChangeImpact::Unknown,
            &AtomicBool::new(false),
        )
    }

    /// Typed kernel notifications. A known directory's ordinary metadata event
    /// does not imply that any child name changed. Explicit refresh_paths keeps
    /// its conservative subtree-rescan contract for callers and overflow.
    pub fn refresh_changes(
        &mut self,
        changes: &[crate::watch::Change],
        options: &ScanOptions,
    ) -> Result<()> {
        self.refresh_changes_cancelable(changes, options, &AtomicBool::new(false))
    }

    /// Cancellation can leave an in-memory subtree incomplete. The caller
    /// must discard that snapshot rather than persist or publish it.
    pub fn refresh_changes_cancelable(
        &mut self,
        changes: &[crate::watch::Change],
        options: &ScanOptions,
        cancel: &AtomicBool,
    ) -> Result<()> {
        self.refresh_changes_inner(changes, options, &mut ChangeImpact::Unknown, cancel)
    }

    pub fn refresh_changes_with_impact(
        &mut self,
        changes: &[crate::watch::Change],
        options: &ScanOptions,
    ) -> Result<ChangeImpact> {
        let errors_before = self.stats.errors;
        let mut impact = ChangeImpact::Parents(Vec::new());
        self.refresh_changes_inner(changes, options, &mut impact, &AtomicBool::new(false))?;
        if self.stats.errors != errors_before {
            return Ok(ChangeImpact::Unknown);
        }
        if let ChangeImpact::Parents(parents) = &mut impact {
            parents.sort_unstable();
            parents.dedup();
        }
        Ok(impact)
    }

    /// Capture only notified rows. Indirect subtree and hard-link updates
    /// downgrade collection and retain the conservative parent-scope path.
    pub fn refresh_changes_with_snapshots(
        &mut self,
        changes: &[crate::watch::Change],
        options: &ScanOptions,
    ) -> Result<(ChangeImpact, Option<RefreshSnapshots>)> {
        self.refresh_changes_with_snapshots_cancelable(changes, options, &AtomicBool::new(false))
    }

    /// As with refresh_changes_cancelable, a cancelled result must not be saved.
    pub fn refresh_changes_with_snapshots_cancelable(
        &mut self,
        changes: &[crate::watch::Change],
        options: &ScanOptions,
        cancel: &AtomicBool,
    ) -> Result<(ChangeImpact, Option<RefreshSnapshots>)> {
        check_cancel(cancel)?;
        self.prepare_directory_lookup()?;
        let before = self.direct_change_snapshot(changes)?;
        let errors_before = self.stats.errors;
        let mut impact = ChangeImpact::Direct(Vec::new());
        self.refresh_changes_inner(changes, options, &mut impact, cancel)?;
        if self.stats.errors != errors_before {
            return Ok((ChangeImpact::Unknown, None));
        }
        let snapshots = if matches!(&impact, ChangeImpact::Direct(_)) {
            match before {
                Some((before, before_ids)) => {
                    self.direct_change_snapshot(changes)?
                        .map(|(after, after_ids)| RefreshSnapshots {
                            before,
                            after,
                            before_ids,
                            after_ids,
                        })
                }
                None => None,
            }
        } else {
            None
        };
        let impact = match impact {
            ChangeImpact::Direct(mut parents) | ChangeImpact::Parents(mut parents) => {
                parents.sort_unstable();
                parents.dedup();
                ChangeImpact::Parents(parents)
            }
            ChangeImpact::Unknown => ChangeImpact::Unknown,
        };
        Ok((impact, snapshots))
    }

    fn direct_change_snapshot(
        &self,
        changes: &[crate::watch::Change],
    ) -> Result<Option<(Self, Vec<u32>)>> {
        const ROW_LIMIT: usize = 4096;
        const BYTE_LIMIT: usize = 1024 * 1024;
        if changes.len() > ROW_LIMIT
            || changes
                .iter()
                .any(|change| change.kind == crate::watch::ChangeKind::Rescan)
        {
            return Ok(None);
        }
        let mut ids = Vec::with_capacity(changes.len());
        for change in changes {
            let path = PathBuf::from(absolute_display_path(&change.path)?);
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                return Ok(None);
            };
            if let Some(id) = path
                .parent()
                .and_then(Path::to_str)
                .and_then(|path| self.directory_id(path))
                .and_then(|parent| self.find_entry(parent, name))
            {
                ids.push(id);
            }
        }
        ids.sort_unstable();
        ids.dedup();
        // from_parts applies this same order. Keep original IDs aligned with
        // its compact rows so replacement IDs invalidate displayed results.
        ids.sort_unstable_by(|&left, &right| {
            self.entries[left]
                .parent
                .cmp(&self.entries[right].parent)
                .then_with(|| self.name(left).as_bytes().cmp(self.name(right).as_bytes()))
        });
        let original_ids = ids.iter().map(|&id| id as u32).collect();
        let mut parents: Vec<_> = ids.iter().map(|&id| self.entries[id].parent).collect();
        parents.sort_unstable();
        parents.dedup();
        let directory_bytes: usize = parents
            .iter()
            .map(|&parent| self.directories[parent as usize].len())
            .sum();
        let name_bytes: usize = ids
            .iter()
            .map(|&id| self.entries[id].name_len as usize)
            .sum();
        if directory_bytes.saturating_add(name_bytes) > BYTE_LIMIT {
            return Ok(None);
        }
        let directories = parents
            .iter()
            .map(|&parent| self.directories[parent as usize].to_owned())
            .collect();
        let mut names = String::with_capacity(name_bytes);
        let mut entries = Vec::with_capacity(ids.len());
        let mut stats = IndexStats::default();
        for id in ids {
            let mut entry = self.entries[id];
            entry.parent = parents.binary_search(&entry.parent).unwrap() as u32;
            entry.name_start = names.len() as u32;
            names.push_str(self.name(id));
            if entry.is_dir() {
                stats.folders += 1;
            } else {
                stats.files += 1;
            }
            entries.push(entry);
        }
        Self::from_parts(entries, names, directories, stats)
            .map(|index| Some((index, original_ids)))
    }

    fn refresh_changes_inner(
        &mut self,
        changes: &[crate::watch::Change],
        options: &ScanOptions,
        impact: &mut ChangeImpact,
        cancel: &AtomicBool,
    ) -> Result<()> {
        use crate::watch::ChangeKind;
        check_cancel(cancel)?;
        let setup_started = refresh_trace_started();
        prepare_path_keys()?;
        self.prepare_directory_lookup()?;
        let roots: Vec<_> = options
            .roots
            .iter()
            .map(|path| absolute_display_path(path).map(|value| path_key(&value)))
            .collect::<Result<_>>()?;
        let excluded: Vec<_> = options
            .excluded
            .iter()
            .map(|path| absolute_display_path(path).map(|value| path_key(&value)))
            .collect::<Result<_>>()?;
        refresh_trace("refresh_changes_setup", None, setup_started, || {
            serde_json::json!({
                "changes": changes.len(),
                "roots": roots.len(),
                "excluded": excluded.len(),
            })
        });
        let mut conservative = Vec::new();
        for change in changes {
            check_cancel(cancel)?;
            if change.kind != ChangeKind::Modified {
                if change.kind == ChangeKind::Rescan {
                    *impact = ChangeImpact::Unknown;
                }
                conservative.push(change.path.clone());
                continue;
            }
            let trace_started = refresh_trace_started();
            let display = absolute_display_path(&change.path)?;
            let key = path_key(&display);
            if !roots.iter().any(|root| within(&key, root))
                || excluded.iter().any(|path| within(&key, path))
            {
                refresh_trace(
                    "modified_path",
                    Some(&change.path),
                    trace_started,
                    || serde_json::json!({"route": "outside_scope"}),
                );
                continue;
            }
            let path = PathBuf::from(&display);
            let lookup_started = refresh_trace_started();
            let known = path
                .parent()
                .and_then(|parent| parent.to_str())
                .and_then(|parent| self.directory_id(parent))
                .and_then(|parent| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .and_then(|name| self.find_entry(parent, name))
                });
            let lookup_ms = lookup_started.map(|started| started.elapsed().as_secs_f64() * 1000.0);
            let mut metadata_only = false;
            if let Some(id) = known.filter(|id| self.entries[*id].is_dir()) {
                let previous = self.entries[id];
                let metadata_started = refresh_trace_started();
                let metadata = metadata_fields_actual_name(&path);
                let metadata_ms =
                    metadata_started.map(|started| started.elapsed().as_secs_f64() * 1000.0);
                let mut reason = "metadata_error";
                if let Ok((actual_name, attributes, size, modified, _)) = &metadata {
                    let attributes = entry_attributes(*attributes);
                    let semantic_flags = ATTR_DIRECTORY | ATTR_HIDDEN | ATTR_REPARSE_POINT;
                    reason = if attributes & ATTR_DIRECTORY == 0 {
                        "directory_type_changed"
                    } else if (previous.attributes ^ attributes) & semantic_flags != 0 {
                        "semantic_attributes_changed"
                    } else if !options.include_hidden && attributes & ATTR_HIDDEN != 0 {
                        "hidden_excluded"
                    } else if actual_name != self.name(id) {
                        "actual_name_changed"
                    } else {
                        let modified = entry_time_u32(*modified);
                        if (previous.attributes, self.entry_size(id), previous.modified)
                            != (attributes, *size, modified)
                        {
                            impact.mark_parent(previous.parent);
                        }
                        self.entries[id].attributes = attributes;
                        self.set_entry_size(id, *size);
                        self.entries[id].modified = modified;
                        if previous.modified != modified {
                            self.mark_entry_name_order_dirty(id);
                        }
                        metadata_only = true;
                        "metadata_only"
                    };
                }
                refresh_trace("modified_path", Some(&path), trace_started, || {
                    serde_json::json!({
                        "known": true,
                        "id": id,
                        "name": self.name(id),
                        "known_directory": true,
                        "actual_name": metadata.as_ref().ok().map(|value| value.0.as_str()),
                        "previous_attributes": previous.attributes,
                        "actual_attributes": metadata.as_ref().ok().map(|value| value.1),
                        "metadata_os_error": metadata.as_ref().err().and_then(std::io::Error::raw_os_error),
                        "lookup_ms": lookup_ms,
                        "metadata_ms": metadata_ms,
                        "route": reason,
                        "metadata_only": metadata_only,
                    })
                });
            } else {
                refresh_trace("modified_path", Some(&path), trace_started, || {
                    serde_json::json!({
                        "known": known.is_some(),
                        "id": known,
                        "name": known.map(|id| self.name(id)),
                        "known_directory": false,
                        "lookup_ms": lookup_ms,
                        "metadata_only": false,
                        "route": if known.is_some() { "known_file" } else { "unknown_entry" },
                    })
                });
            }
            if !metadata_only {
                conservative.push(path);
            }
        }
        // A metadata-only parent never covers/suppresses a child's notification.
        // Only the conservative scanner's own accepted-subtree logic may do so.
        if conservative.is_empty() {
            Ok(())
        } else {
            self.refresh_paths_inner(&conservative, options, true, impact, cancel)
        }
    }

    fn refresh_paths_inner(
        &mut self,
        paths: &[PathBuf],
        options: &ScanOptions,
        expand_hard_links: bool,
        impact: &mut ChangeImpact,
        cancel: &AtomicBool,
    ) -> Result<()> {
        check_cancel(cancel)?;
        let setup_started = refresh_trace_started();
        self.prepare_directory_lookup()?;
        let roots: Vec<String> = options
            .roots
            .iter()
            .map(|path| absolute_display_path(path).map(|path| path_key(&path)))
            .collect::<Result<_>>()?;
        let excluded: Vec<String> = options
            .excluded
            .iter()
            .map(|path| absolute_display_path(path).map(|path| path_key(&path)))
            .collect::<Result<_>>()?;
        let mut candidates: Vec<(String, String)> = paths
            .iter()
            .map(|path| absolute_display_path(path).map(|display| (path_key(&display), display)))
            .collect::<Result<_>>()?;
        candidates.sort_unstable_by(|left, right| {
            left.0
                .len()
                .cmp(&right.0.len())
                .then_with(|| left.0.cmp(&right.0))
        });
        refresh_trace("refresh_paths_setup", None, setup_started, || {
            serde_json::json!({
                "paths": paths.len(),
                "candidates": candidates.len(),
                "roots": roots.len(),
                "excluded": excluded.len(),
                "expand_hard_links": expand_hard_links,
            })
        });
        let mut accepted: Vec<String> = Vec::new();
        let mut aliases = Vec::new();
        for (key, display) in candidates {
            check_cancel(cancel)?;
            if !roots.iter().any(|root| within(&key, root))
                || excluded.iter().any(|excluded| within(&key, excluded))
                || accepted.iter().any(|ancestor| within(&key, ancestor))
            {
                continue;
            }
            let is_root = roots.iter().any(|root| root == &key);
            accepted.push(key);
            let path = PathBuf::from(display);
            let trace_started = refresh_trace_started();
            let before = trace_started.map(|_| {
                (
                    self.entries.len(),
                    self.directories.len(),
                    self.stats.files,
                    self.stats.folders,
                    self.stats.errors,
                )
            });
            let mut subtree_scan_started = None;
            let mut subtree_scan_before = None;
            let mut scanned_directories = 0usize;
            let mut entry_lookup_ms = None;
            let mut old_id = None;
            // The closure only supplies a common diagnostic epilogue for the
            // original early-continue/error paths. It does not retry or stage
            // any indexing work, and errors still leave this call immediately.
            let refreshed = (|| -> Result<()> {
                if is_root {
                    *impact = ChangeImpact::Unknown;
                    self.invalidate_subtree(&display_path(&path)?, impact);
                    match metadata_fields(&path) {
                        Ok((attributes, _, _))
                            if {
                                let attributes = entry_attributes(attributes);
                                attributes & ATTR_DIRECTORY != 0
                                    && attributes & ATTR_REPARSE_POINT == 0
                            } =>
                        {
                            subtree_scan_started = refresh_trace_started();
                            subtree_scan_before =
                                trace_started.map(|_| (self.entries.len(), self.directories.len()));
                            let mut stack = vec![self.add_directory(display_path(&path)?, impact)?];
                            while let Some(parent) = stack.pop() {
                                check_cancel(cancel)?;
                                self.scan_delta_directory(
                                    parent,
                                    &excluded,
                                    options.include_hidden,
                                    cancel,
                                    &mut stack,
                                    impact,
                                )?;
                                if trace_started.is_some() {
                                    scanned_directories += 1;
                                }
                            }
                        }
                        Err(error) if is_missing_file(&error) => {}
                        Err(error) => self.record_error("incremental-root-metadata", &path, &error),
                        _ => self.record_error(
                            "incremental-root-type",
                            &path,
                            &std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                "索引根目录类型已改变",
                            ),
                        ),
                    }
                    return Ok(());
                }
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    return Ok(());
                };
                let Some(parent_path) = path.parent() else {
                    return Ok(());
                };
                let lookup_started = refresh_trace_started();
                let parent_display = display_path(parent_path)?;
                let parent = self.directory_id(&parent_display);
                let old = parent.and_then(|parent| self.find_entry(parent, name));
                old_id = old;
                entry_lookup_ms =
                    lookup_started.map(|started| started.elapsed().as_secs_f64() * 1000.0);
                match metadata_fields_actual_name(&path) {
                    Ok((actual_name, attributes, size, modified, link_count)) => {
                        let attributes = entry_attributes(attributes);
                        let path = path.with_file_name(&actual_name);
                        let name = actual_name.as_str();
                        if expand_hard_links && attributes & ATTR_DIRECTORY == 0 && link_count > 1 {
                            match hard_link_paths(&path) {
                                Ok(paths) => aliases.extend(paths),
                                Err(error) if is_missing_file(&error) => {
                                    *impact = ChangeImpact::Unknown;
                                }
                                Err(error) => self.record_error(
                                    "incremental-hard-link-enumeration",
                                    &path,
                                    &error,
                                ),
                            }
                        }
                        if !options.include_hidden && attributes & ATTR_HIDDEN != 0 {
                            if let Some(id) = old {
                                self.remove_changed_entry(id, &path, impact)?;
                            }
                            return Ok(());
                        }
                        if let Some(id) = old
                            && !self.entries[id].is_dir()
                            && attributes & ATTR_DIRECTORY == 0
                            && self.name(id) == name
                        {
                            let modified = entry_time_u32(modified);
                            let date_changed = self.entries[id].modified != modified;
                            if (
                                self.entries[id].attributes,
                                self.entry_size(id),
                                self.entries[id].modified,
                            ) != (attributes, size, modified)
                            {
                                impact.mark_parent(self.entries[id].parent);
                                self.entries[id].attributes = attributes;
                                self.set_entry_size(id, size);
                                self.entries[id].modified = modified;
                            }
                            if date_changed {
                                self.mark_entry_name_order_dirty(id);
                            }
                            return Ok(());
                        }
                        if let Some(id) = old {
                            let previous = self.entries[id];
                            if previous.is_dir() {
                                self.remove_changed_entry(id, &path, impact)?;
                            } else {
                                impact.mark_parent(previous.parent);
                                self.invalidate_entry(id);
                            }
                        }
                        let parent = if let Some(parent) = parent {
                            parent
                        } else {
                            self.add_directory(parent_display, impact)?
                        };
                        if let Some(id) = old {
                            let previous = self.entries[id];
                            self.update_entry_name(id, name)?;
                            self.entries[id].attributes = attributes;
                            self.set_entry_size(id, size);
                            self.entries[id].modified = entry_time_u32(modified);
                            if (previous.attributes ^ attributes) & ATTR_DIRECTORY != 0
                                && let Some(Some(keys)) = self.name_prefixes.get_mut()
                            {
                                keys[id] = crate::query::name_prefix_key(name, attributes);
                            }
                            self.mark_entry_name_order_dirty(id);
                            self.incremental.deleted_count -= 1;
                            if attributes & ATTR_DIRECTORY != 0 {
                                self.stats.folders += 1;
                            } else {
                                self.stats.files += 1;
                            }
                        } else {
                            self.append_delta(name, parent, attributes, size, modified)?;
                            impact.mark_parent(parent);
                        }
                        if attributes & ATTR_DIRECTORY != 0 && attributes & ATTR_REPARSE_POINT == 0
                        {
                            subtree_scan_started = refresh_trace_started();
                            subtree_scan_before =
                                trace_started.map(|_| (self.entries.len(), self.directories.len()));
                            let mut stack = vec![self.add_directory(display_path(&path)?, impact)?];
                            while let Some(parent) = stack.pop() {
                                check_cancel(cancel)?;
                                self.scan_delta_directory(
                                    parent,
                                    &excluded,
                                    options.include_hidden,
                                    cancel,
                                    &mut stack,
                                    impact,
                                )?;
                                if trace_started.is_some() {
                                    scanned_directories += 1;
                                }
                            }
                        }
                    }
                    Err(error)
                        if is_missing_file(&error)
                            || crate::metadata_broker::is_reserved_namespace(&error) =>
                    {
                        // Only an authenticated helper's real reserved-ancestor FRN
                        // proof excludes this namespace; Access5 alone never does.
                        if let Some(id) = old {
                            self.remove_changed_entry(id, &path, impact)?;
                        }
                    }
                    Err(error) => self.record_error("incremental-file-metadata", &path, &error),
                }
                Ok(())
            })();
            refresh_trace("accepted_path", Some(&path), trace_started, || {
                serde_json::json!({
                    "is_root": is_root,
                    "expand_hard_links": expand_hard_links,
                    "old_id": old_id,
                    "entry_lookup_ms": entry_lookup_ms,
                    "entries_before": before.map(|value| value.0),
                    "entries_after": self.entries.len(),
                    "directories_before": before.map(|value| value.1),
                    "directories_after": self.directories.len(),
                    "files_before": before.map(|value| value.2),
                    "files_after": self.stats.files,
                    "folders_before": before.map(|value| value.3),
                    "folders_after": self.stats.folders,
                    "errors_before": before.map(|value| value.4),
                    "errors_after": self.stats.errors,
                    "subtree_scan_ms": subtree_scan_started
                        .map(|started| started.elapsed().as_secs_f64() * 1000.0),
                    "scanned_directories": scanned_directories,
                    "scan_entries_before": subtree_scan_before.map(|value| value.0),
                    "scan_entries_after": subtree_scan_before.map(|_| self.entries.len()),
                    "scan_directories_before": subtree_scan_before.map(|value| value.1),
                    "scan_directories_after": subtree_scan_before.map(|_| self.directories.len()),
                    "ok": refreshed.is_ok(),
                    "error": refreshed.as_ref().err().map(ToString::to_string),
                })
            });
            refreshed?;
        }
        if !aliases.is_empty() {
            aliases.retain(|path| {
                absolute_display_path(path).is_ok_and(|display| {
                    !accepted
                        .iter()
                        .any(|handled| within(&path_key(&display), handled))
                })
            });
            if !aliases.is_empty() {
                impact.indirect();
                self.refresh_paths_inner(&aliases, options, false, impact, cancel)?;
            }
        }
        Ok(())
    }

    fn remove_changed_entry(
        &mut self,
        id: usize,
        path: &Path,
        impact: &mut ChangeImpact,
    ) -> Result<()> {
        let previous = self.entries[id];
        if previous.is_dir() {
            self.invalidate_subtree(&display_path(path)?, impact);
        }
        self.invalidate_entry(id);
        impact.mark_parent(previous.parent);
        Ok(())
    }

    fn scan_delta_directory(
        &mut self,
        parent: u32,
        excluded: &[String],
        include_hidden: bool,
        cancel: &AtomicBool,
        stack: &mut Vec<u32>,
        impact: &mut ChangeImpact,
    ) -> Result<()> {
        impact.indirect();
        let first_new = self.entries.len();
        scan_directory(
            self,
            parent,
            excluded,
            include_hidden,
            cancel,
            stack,
            impact,
        )?;
        if self.entries.len() != first_new {
            impact.mark_parent(parent);
        }
        for id in first_new..self.entries.len() {
            self.incremental
                .delta_lookup
                .entry((self.entries[id].parent, key_hash(self.name(id))))
                .or_default()
                .push(id);
        }
        Ok(())
    }

    /// 只允许在替换整个界面结果代次时显式调用；运行期增量不能改变既有条目的 ID。
    pub fn compact(&mut self) {
        self.name_prefixes.take();
        self.name_grams.take();
        let old_big_sizes = std::mem::take(&mut self.big_sizes);
        let mut names = String::with_capacity(
            self.names
                .len()
                .saturating_sub(self.incremental.deleted_count * 8),
        );
        let mut entries = Vec::with_capacity((self.stats.files + self.stats.folders) as usize);
        let mut big_sizes = Vec::new();
        for (old_id, mut entry) in self
            .entries
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, entry)| entry.attributes & ATTR_DELETED == 0)
        {
            let start = entry.name_start as usize;
            entry.name_start = names.len() as u32;
            names.push_str(&self.names[start..start + entry.name_len as usize]);
            if entry.size == BIG_SIZE_SENTINEL {
                let size = old_big_sizes
                    .binary_search_by_key(&(old_id as u32), |&(key, _)| key)
                    .ok()
                    .map_or(u64::from(BIG_SIZE_SENTINEL), |position| {
                        old_big_sizes[position].1
                    });
                big_sizes.push((entries.len() as u32, size));
            }
            entries.push(entry);
        }
        self.entries = entries;
        self.big_sizes = big_sizes;
        self.names = names;
        self.names_deduped = false;
        self.incremental.interned_name_bytes = None;
        self.sort_for_incremental();
    }

    /// Call after readers and writers have stopped for hibernation. A prepared
    /// snapshot can restore the same wire data without repeating canonicalization.
    pub fn prepare_hibernation(&mut self) -> Result<u64> {
        let started = refresh_trace_started();
        let sorted = self.incremental.sorted_len != self.entries.len()
            || !self.incremental.original_names.is_empty();
        if sorted {
            self.sort_for_incremental();
        }
        let interned = self.incremental.interned_name_bytes.is_none_or(|base| {
            self.names.len().saturating_sub(base) > HIBERNATION_NAME_GROWTH_BYTES
        });
        if interned {
            let spare = if self.names.len() >= INCREMENTAL_LARGE_BYTES {
                128 * 1024
            } else {
                0
            };
            self.intern_names(spare)?;
        }
        refresh_trace(
            "snapshot_prepare_hibernation",
            None,
            started,
            || serde_json::json!({"sorted":sorted,"interned":interned,"names_bytes":self.names.len()}),
        );
        Ok(self
            .incremental
            .interned_name_bytes
            .context("休眠名称池未完成准备")? as u64)
    }

    pub(crate) fn intern_names(&mut self, spare: usize) -> Result<()> {
        if let Some(names) =
            crate::name_pool::deduplicate_names_with_spare(&mut self.entries, &self.names, spare)?
        {
            self.names = names;
        }
        self.names_deduped = true;
        self.incremental.interned_name_bytes = Some(self.names.len());
        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.save_with_checksum(path).map(|_| ())
    }

    pub fn save_with_checksum(&self, path: &Path) -> Result<u64> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).context("无法创建索引目录")?;
        }
        let filename = path
            .file_name()
            .and_then(|p| p.to_str())
            .context("索引文件名无效")?;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temporary =
            path.with_file_name(format!(".{filename}.{}.{}.tmp", std::process::id(), unique));
        let result = (|| -> Result<u64> {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .context("无法创建临时索引文件")?;
            let mut out = HashedWriter::new(BufWriter::with_capacity(1024 * 1024, file));
            out.write_all(COMPACT_MAGIC)?;
            for value in [
                self.entries.len() as u64,
                self.names.len() as u64,
                self.directories.len() as u64,
                self.stats.files,
                self.stats.folders,
                self.stats.errors,
                self.stats.elapsed_ms.to_bits(),
            ] {
                out.write_all(&value.to_le_bytes())?;
            }
            let big_count = self.big_sizes.len() as u64
                | if self.names_deduped {
                    BIG_COUNT_NAMES_DEDUPED
                } else {
                    0
                };
            out.write_all(&big_count.to_le_bytes())?;
            for &(id, size) in &self.big_sizes {
                out.write_all(&id.to_le_bytes())?;
                out.write_all(&size.to_le_bytes())?;
            }
            out.write_all(self.names.as_bytes())?;
            self.directories.write_to(&mut out)?;
            let mut actual_files = 0u64;
            let mut actual_folders = 0u64;
            for item in &self.entries {
                if item.attributes & ATTR_DELETED == 0 {
                    if item.is_dir() {
                        actual_folders += 1;
                    } else {
                        actual_files += 1;
                    }
                }
                for value in [item.name_start, item.parent, item.size, item.modified] {
                    out.write_all(&value.to_le_bytes())?;
                }
                out.write_all(&item.name_len.to_le_bytes())?;
                out.write_all(&item.attributes.to_le_bytes())?;
            }
            ensure!(
                actual_files == self.stats.files && actual_folders == self.stats.folders,
                "索引文件类型统计不符，已保留原索引"
            );
            let checksum = out.checksum;
            out.inner.write_all(&checksum.to_le_bytes())?;
            out.inner.flush()?;
            out.inner.get_ref().sync_all().context("无法同步索引文件")?;
            drop(out);
            atomic_replace(&temporary, path).context("无法替换索引文件")?;
            Ok(checksum)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result.with_context(|| format!("保存索引失败：{}", path.display()))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut file =
            File::open(path).with_context(|| format!("无法打开索引：{}", path.display()))?;
        Self::load_file(&mut file, None, None, None)
    }

    /// The optional verifier must be an independent read-only handle to the
    /// same pinned file, validated against the handoff fingerprint by resume.
    pub(crate) fn load_hibernation(
        file: &mut File,
        interned_name_bytes: Option<u64>,
        verifier: Option<File>,
        order: Option<(&Path, SortOrder)>,
    ) -> Result<Self> {
        let Some(verifier) = verifier else {
            return Self::load_file(file, interned_name_bytes, None, order);
        };
        std::thread::scope(|scope| {
            let checksum = std::thread::Builder::new()
                .name("校验休眠快照".into())
                .spawn_scoped(scope, || read_wire_checksum(verifier))
                .ok();
            Self::load_file(file, interned_name_bytes, checksum, order)
        })
    }

    fn load_file(
        file: &mut File,
        interned_name_bytes: Option<u64>,
        checksum_worker: Option<std::thread::ScopedJoinHandle<'_, Result<u64>>>,
        order: Option<(&Path, SortOrder)>,
    ) -> Result<Self> {
        let read_started = refresh_trace_started();
        let length = file.metadata()?.len();
        ensure!(
            (72..=MAX_DATABASE_BYTES).contains(&length),
            "索引文件长度无效"
        );
        let mut input = HashedReader::new(BufReader::with_capacity(1024 * 1024, file));
        let parallel_checksum = checksum_worker.is_some();
        input.hash_inline = !parallel_checksum;
        let mut magic = [0; 8];
        input.read_exact(&mut magic)?;
        let legacy = &magic == MAGIC;
        ensure!(
            legacy || &magic == COMPACT_MAGIC,
            "索引格式或版本不受支持"
        );
        let count = input.u64()?;
        let names_len = input.u64()?;
        let directory_count = input.u64()?;
        let files = input.u64()?;
        let folders = input.u64()?;
        let errors = input.u64()?;
        let elapsed_ms = f64::from_bits(input.u64()?);
        ensure!(
            count <= u32::MAX as u64
                && names_len <= u32::MAX as u64
                && directory_count <= u32::MAX as u64,
            "索引容量字段无效"
        );
        let mut big_sizes: Vec<(u32, u64)> = Vec::new();
        let mut names_deduped = false;
        let big_count = if legacy {
            0
        } else {
            let raw_big_count = input.u64()?;
            names_deduped = raw_big_count & BIG_COUNT_NAMES_DEDUPED != 0;
            let big_count = raw_big_count & !BIG_COUNT_NAMES_DEDUPED;
            ensure!(big_count <= count, "索引大文件表长度无效");
            big_sizes
                .try_reserve_exact(big_count as usize)
                .context("内存不足，无法读取索引大文件表")?;
            let mut previous = None;
            for _ in 0..big_count {
                let mut id_bytes = [0u8; 4];
                input.read_exact(&mut id_bytes)?;
                let id = u32::from_le_bytes(id_bytes);
                let size = input.u64()?;
                ensure!(
                    previous.is_none_or(|previous| id > previous)
                        && u64::from(id) < count
                        && size >= u64::from(BIG_SIZE_SENTINEL),
                    "索引大文件表条目无效"
                );
                previous = Some(id);
                big_sizes.push((id, size));
            }
            big_count
        };
        let minimum = count
            .checked_mul(if legacy { 32 } else { 20 })
            .and_then(|x| x.checked_add(names_len))
            .and_then(|x| x.checked_add(directory_count.checked_mul(4)?))
            .and_then(|x| x.checked_add(72))
            .and_then(|x| {
                if legacy {
                    Some(x)
                } else {
                    big_count
                        .checked_mul(12)
                        .and_then(|bytes| x.checked_add(8).and_then(|x| x.checked_add(bytes)))
                }
            })
            .context("索引容量溢出")?;
        ensure!(
            minimum <= length && directory_count <= count.saturating_add(4096),
            "索引长度与记录数量不符"
        );
        ensure!(
            files
                .checked_add(folders)
                .is_some_and(|active| active <= count)
                && elapsed_ms.is_finite()
                && elapsed_ms >= 0.0,
            "索引统计字段无效"
        );
        let prepared_names = interned_name_bytes
            .filter(|&base| {
                base <= names_len && names_len - base <= HIBERNATION_NAME_GROWTH_BYTES as u64
            })
            .map(|base| base as usize);
        let mut prepared_order = prepared_names.is_some();
        let names_dirs_started = refresh_trace_started();
        let mut names = Vec::new();
        let name_slack = if names_len >= INCREMENTAL_LARGE_BYTES as u64 {
            128 * 1024
        } else {
            0
        };
        names
            .try_reserve_exact(names_len as usize + name_slack)
            .context("内存不足，无法加载名称索引")?;
        names.resize(names_len as usize, 0);
        input.read_exact(&mut names)?;
        let names = String::from_utf8(names).context("索引文件名编码损坏")?;
        let arena = names.as_str();
        // If the entire arena lacks these ASCII bytes, every referenced name
        // slice does too. Legacy snapshots can have arbitrary unreferenced
        // bytes, so a hit here still uses the original per-entry validation.
        let clean_name_arena = memchr::memchr3(0, b'/', b'\\', arena.as_bytes()).is_none();
        let directories = DirectoryPool::read_from(
            &mut input,
            directory_count as usize,
            (length - minimum) as usize,
            PoolReserve {
                text_bytes: if length - minimum >= INCREMENTAL_LARGE_BYTES as u64 {
                    64 * 1024
                } else {
                    0
                },
                directories: if directory_count >= 65_536 { 4096 } else { 0 },
            },
        )?;
        refresh_trace(
            "snapshot_name_directory_decode",
            None,
            names_dirs_started,
            || serde_json::json!({"names_bytes":names_len,"directories":directory_count,"clean_name_arena":clean_name_arena}),
        );
        // Reserve normal incremental slack on the very first allocation,
        // avoiding an old+new 105 MiB copy for the first appended live file.
        // This finite slack is not a lifetime bound on future growth.
        let mut entries: Vec<Entry> = Vec::new();
        entries
            .try_reserve_exact(
                count as usize
                    + if count >= (INCREMENTAL_LARGE_BYTES / 32) as u64 {
                        8_192
                    } else {
                        0
                    },
            )
            .context("内存不足，无法加载文件索引")?;
        let mut actual_files = 0;
        let mut actual_folders = 0;
        let mut accept_entry = |item: Entry, size64: Option<u64>| {
            let start = item.name_start as usize;
            let end = start
                .checked_add(item.name_len as usize)
                .context("文件名边界溢出")?;
            ensure!(
                item.parent < directories.len() as u32
                    && item.name_len > 0
                    && end <= names.len()
                    && arena.is_char_boundary(start)
                    && arena.is_char_boundary(end),
                "索引记录越界"
            );
            let name = &arena[start..end];
            ensure!(
                name != "."
                    && name != ".."
                    && (clean_name_arena
                        || memchr::memchr3(0, b'/', b'\\', name.as_bytes()).is_none()),
                "索引名称无效"
            );
            if prepared_order && let Some(previous) = entries.last() {
                let previous_start = previous.name_start as usize;
                prepared_order = previous.parent < item.parent
                    || (previous.parent == item.parent
                        && &arena[previous_start..previous_start + previous.name_len as usize]
                            <= name);
            }
            if item.attributes & ATTR_DELETED == 0 {
                if item.is_dir() {
                    actual_folders += 1;
                } else {
                    actual_files += 1;
                }
            }
            if item.size == BIG_SIZE_SENTINEL
                && let Some(size64) = size64
            {
                big_sizes.push((entries.len() as u32, size64));
            }
            entries.push(item);
            Ok(())
        };
        // Replay usually needs this table immediately. Directory paths have
        // already been checked and are independent of the remaining wire data.
        let directory_lookup = std::thread::scope(|scope| {
            let worker = (prepared_names.is_some() && directories.len() >= 65_536)
                .then(|| {
                    std::thread::Builder::new()
                        .name("恢复目录查找表".into())
                        .spawn_scoped(scope, || {
                            let started = refresh_trace_started();
                            let result = prepare_path_keys().and_then(|()| {
                                crate::directory_lookup::DirectoryLookup::from_directories(
                                    &directories,
                                    key_hash,
                                    path_equal,
                                )
                            });
                            refresh_trace("snapshot_directory_lookup", None, started, || {
                                serde_json::json!({"directories":directories.len(),"succeeded":result.is_ok()})
                            });
                            result
                        })
                        .ok()
                })
                .flatten();
            let entries_started = refresh_trace_started();
            let checked = if legacy {
                read_wire_entries(&mut input, count as usize, |item, size| {
                    accept_entry(item, Some(size))
                })
            } else {
                read_wire_entries_compact(&mut input, count as usize, |item| {
                    accept_entry(item, None)
                })
            };
            refresh_trace(
                "snapshot_entry_decode",
                None,
                entries_started,
                || serde_json::json!({"entries":count,"succeeded":checked.is_ok()}),
            );
            let lookup = worker
                .and_then(|thread| thread.join().ok())
                .and_then(Result::ok);
            checked.map(|()| lookup)
        })?;
        ensure!(
            big_sizes.iter().all(|&(id, _)| entries
                .get(id as usize)
                .is_some_and(|entry| entry.size == BIG_SIZE_SENTINEL)),
            "索引大文件表与条目不符"
        );
        let sentinel_count = entries
            .iter()
            .filter(|entry| entry.size == BIG_SIZE_SENTINEL)
            .count() as u64;
        ensure!(
            sentinel_count == big_sizes.len() as u64,
            "索引大文件表未覆盖全部大文件"
        );
        let checksum = match checksum_worker {
            Some(worker) => worker
                .join()
                .map_err(|_| anyhow::anyhow!("休眠快照校验线程异常退出"))??,
            None => input.checksum,
        };
        let mut expected = [0; 8];
        input.inner.read_exact(&mut expected)?;
        ensure!(
            checksum == u64::from_le_bytes(expected),
            "索引校验失败，文件可能损坏"
        );
        let mut trailing = [0];
        ensure!(
            input.inner.read(&mut trailing)? == 0,
            "索引文件包含多余内容"
        );
        ensure!(
            actual_files == files && actual_folders == folders,
            "索引文件类型统计不符"
        );
        refresh_trace(
            "snapshot_read_validate",
            None,
            read_started,
            || serde_json::json!({"wire_bytes":length,"entries":count,"prepared_order":prepared_order,"parallel_checksum":parallel_checksum}),
        );
        let mut index = Self {
            entries,
            big_sizes,
            names,
            directories,
            names_deduped,
            stats: IndexStats {
                files,
                folders,
                errors,
                elapsed_ms,
            },
            incremental: IncrementalState {
                directory_lookup,
                ..Default::default()
            },
            diagnostics: Vec::new(),
            name_order: Mutex::new(NameOrderCache::default()),
            name_prefixes: OnceLock::new(),
            name_grams: OnceLock::new(),
        };
        if let Some(prepared_names) = prepared_names.filter(|_| prepared_order) {
            index.incremental.sorted_len = index.entries.len();
            index.incremental.deleted_count = (count - files - folders) as usize;
            index.incremental.interned_name_bytes = Some(prepared_names);
            if let Some((path, sort)) = order {
                let started = refresh_trace_started();
                let result = index.attach_wake_order(path, checksum, sort);
                refresh_trace("wake_name_order_read", None, started, || {
                    serde_json::json!({"entries":result.as_ref().ok(),"ok":result.is_ok(),"sort":sort,
                        "error":result.as_ref().err().map(ToString::to_string)})
                });
            }
        } else {
            let sort_started = refresh_trace_started();
            index.sort_for_incremental();
            refresh_trace(
                "snapshot_parent_sort",
                None,
                sort_started,
                || serde_json::json!({"entries":count}),
            );
            // NTFS reconstruction has finished. Allocation failure keeps every
            // entry and name offset intact and leaves the snapshot usable.
            let intern_started = refresh_trace_started();
            let interned = if index.names_deduped {
                // New compact snapshots record that their name arena is
                // already canonical, avoiding a second full dedup pass.
                index.incremental.interned_name_bytes = Some(index.names.len());
                true
            } else {
                index.intern_names(name_slack).is_ok()
            };
            refresh_trace(
                "snapshot_name_intern",
                None,
                intern_started,
                || serde_json::json!({"succeeded":interned,"names_bytes":index.names.len()}),
            );
        }
        Ok(index)
    }
}

/// 根目录自身不记为结果；返回其后代文件及文件夹。目录重解析点可检索，但不跟随。
pub fn build(
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &dyn Fn(ScanProgress),
) -> Result<Index> {
    let started = Instant::now();
    ensure!(!options.roots.is_empty(), "请先选择至少一个索引目录");
    check_cancel(cancel)?;
    prepare_path_keys()?;
    let mut index = Index::empty();
    let excluded: Vec<String> = options
        .excluded
        .iter()
        .map(|p| absolute_display_path(p).map(|s| path_key(&s)))
        .collect::<Result<_>>()?;
    let mut roots = Vec::new();
    for root in &options.roots {
        check_cancel(cancel)?;
        match fs::canonicalize(root) {
            Ok(path) if path.is_dir() => {
                let display = display_path(&path)?;
                if !excluded.iter().any(|e| within(&path_key(&display), e)) {
                    roots.push(display);
                }
            }
            Err(error) => index.record_error("root-open", root, &error),
            _ => index.record_error(
                "root-type",
                root,
                &std::io::Error::new(std::io::ErrorKind::NotADirectory, "索引根路径不是目录"),
            ),
        }
    }
    ensure!(!roots.is_empty(), "索引目录不存在、不可读取或全部被排除");
    roots.sort_by_key(String::len);
    let mut accepted: Vec<String> = Vec::new();
    let mut stack = Vec::new();
    for root in roots {
        let key = path_key(&root);
        if accepted.iter().any(|parent| within(&key, parent)) {
            continue;
        }
        accepted.push(key);
        stack.push(index.add_directory(root, &mut ChangeImpact::Unknown)?);
    }
    let mut last_progress = Instant::now() - Duration::from_secs(1);
    while let Some(parent) = stack.pop() {
        check_cancel(cancel)?;
        if last_progress.elapsed() >= Duration::from_millis(250) {
            report_progress(&index, parent, progress);
            last_progress = Instant::now();
        }
        scan_directory(
            &mut index,
            parent,
            &excluded,
            options.include_hidden,
            cancel,
            &mut stack,
            &mut ChangeImpact::Unknown,
        )?;
    }
    index.stats.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    index.entries.shrink_to_fit();
    index.names.shrink_to_fit();
    index.directories.shrink_to_fit();
    index.sort_for_incremental();
    // Keep the steady-state arena smaller after a fresh directory walk.
    // Failure only keeps the previous arena; it never invalidates the index.
    let _ = index.intern_names(0);
    progress(ScanProgress {
        files: index.stats.files,
        folders: index.stats.folders,
        errors: index.stats.errors,
        current: String::new(),
    });
    Ok(index)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "索引已取消");
    Ok(())
}

fn is_missing_file(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(303)
}

fn report_progress(index: &Index, parent: u32, progress: &dyn Fn(ScanProgress)) {
    progress(ScanProgress {
        files: index.stats.files,
        folders: index.stats.folders,
        errors: index.stats.errors,
        current: index.directories[parent as usize].to_owned(),
    });
}

fn display_path(path: &Path) -> Result<String> {
    let path = path.to_str().context("目录包含无法表示为 Unicode 的名称")?;
    if let Some(unc) = path.strip_prefix("\\\\?\\UNC\\") {
        Ok(format!("\\\\{unc}"))
    } else {
        Ok(path.strip_prefix("\\\\?\\").unwrap_or(path).to_owned())
    }
}

fn absolute_display_path(path: &Path) -> Result<String> {
    display_path(&std::path::absolute(path).context("无法解析目录路径")?)
}

#[cfg(windows)]
static PATH_CASE_TABLE: std::sync::OnceLock<std::result::Result<Box<[u16]>, String>> =
    std::sync::OnceLock::new();

/// Prepare the same single-UTF-16-unit, non-linguistic case mapping used by
/// Windows ordinal file-name identity. Query matching keeps its own semantics.
pub(crate) fn prepare_path_keys() -> Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::{LCMAP_UPPERCASE, LCMapStringEx};
        let table = PATH_CASE_TABLE.get_or_init(|| {
            let source: Vec<u16> = (0..=u16::MAX).collect();
            let mut table = source.clone();
            let invariant = [0u16];
            // Whole-string NLS casing also folds supplementary scalar pairs,
            // whereas CompareStringOrdinal maps UTF-16 units. Preserve every
            // surrogate unit, including both halves of valid supplementary names.
            for range in [0..0xd800usize, 0xe000..0x10000usize] {
                let length = range.len() as i32;
                let written = unsafe {
                    LCMapStringEx(
                        invariant.as_ptr(),
                        LCMAP_UPPERCASE,
                        source[range.clone()].as_ptr(),
                        length,
                        table[range].as_mut_ptr(),
                        length,
                        std::ptr::null(),
                        std::ptr::null(),
                        0,
                    )
                };
                if written != length {
                    return Err(format!(
                        "无法初始化 Windows 文件名大小写规则：{}",
                        std::io::Error::last_os_error()
                    ));
                }
            }
            if table.iter().enumerate().any(|(source, &mapped)| {
                !(0xd800..0xe000).contains(&source) && (0xd800..0xe000).contains(&(mapped as usize))
            }) {
                return Err("Windows 文件名大小写规则包含无效代理项".to_owned());
            }
            Ok(table.into_boxed_slice())
        });
        table
            .as_ref()
            .map(|_| ())
            .map_err(|message| anyhow::anyhow!(message.clone()))
    }
    #[cfg(not(windows))]
    Ok(())
}

#[cfg(windows)]
fn ordinal_path_units(value: &str) -> impl Iterator<Item = u16> + '_ {
    let table = PATH_CASE_TABLE
        .get()
        .expect("build/refresh 初始化 Windows 路径规则")
        .as_ref()
        .expect("Windows 路径规则初始化已成功");
    value
        .trim_end_matches(['/', '\\'])
        .encode_utf16()
        .map(|unit| {
            table[if unit == b'/' as u16 {
                b'\\' as usize
            } else {
                unit as usize
            }]
        })
}

pub(crate) fn path_key(path: &str) -> String {
    #[cfg(windows)]
    {
        // Initialization validates that BMP mappings never introduce surrogates;
        // existing surrogate pairs stay unchanged, so valid input stays valid.
        String::from_utf16(&ordinal_path_units(path).collect::<Vec<_>>())
            .expect("Windows 路径大小写映射保留有效 UTF-16")
    }
    #[cfg(not(windows))]
    path.trim_end_matches(['/', '\\']).to_owned()
}

fn within(candidate: &str, parent: &str) -> bool {
    candidate == parent
        || candidate
            .strip_prefix(parent)
            .is_some_and(|tail| tail.starts_with(['/', '\\']))
}

#[cfg(windows)]
fn within_ordinal_path(candidate: &str, parent_key: &[u16]) -> bool {
    // The same normalized UTF-16 units used by path_key, read only to the
    // first mismatch or the next separator. No full path allocation is needed.
    let mut units = ordinal_path_units(candidate);
    parent_key.iter().all(|&unit| units.next() == Some(unit))
        && units.next().is_none_or(|unit| unit == u16::from(b'\\'))
}

fn should_skip(path: &Path, excluded: &[String]) -> bool {
    if excluded.is_empty() {
        return false;
    }
    let key = path_key(&path.to_string_lossy());
    excluded
        .iter()
        .any(|excluded_path| within(&key, excluded_path))
}

fn key_hash(value: &str) -> u64 {
    let mut checksum = FNV_OFFSET;
    #[cfg(windows)]
    for unit in ordinal_path_units(value) {
        hash_bytes(&mut checksum, &unit.to_le_bytes());
    }
    #[cfg(not(windows))]
    hash_bytes(&mut checksum, value.trim_end_matches('/').as_bytes());
    checksum
}

fn path_equal(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    #[cfg(windows)]
    {
        ordinal_path_units(left).eq(ordinal_path_units(right))
    }
    #[cfg(not(windows))]
    {
        left.trim_end_matches('/') == right.trim_end_matches('/')
    }
}

fn metadata_fields(path: &Path) -> std::io::Result<(u32, u64, u64)> {
    metadata_fields_with_links(path)
        .map(|(attributes, size, modified, _)| (attributes, size, modified))
}

fn metadata_fields_with_links(path: &Path) -> std::io::Result<(u32, u64, u64, u32)> {
    let result = metadata_fields_with_links_local(path);
    #[cfg(windows)]
    if result.as_ref().is_err_and(broker_retryable)
        && let Some(remote) = crate::metadata_broker::metadata(path)
    {
        return remote.map(|value| (value.attributes, value.size, value.modified, value.links));
    }
    result
}

fn broker_retryable(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32))
}

fn metadata_fields_with_links_local(path: &Path) -> std::io::Result<(u32, u64, u64, u32)> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        // 读取真实文件信息，避免硬链接目录项缓存返回旧的大小/时间；不跟随重解析点。
        let file = OpenOptions::new()
            .access_mode(0x80)
            .share_mode(1 | 2 | 4)
            .custom_flags(0x0200_0000 | 0x0020_0000)
            .open(path)?;
        let mut information = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let attributes = information.dwFileAttributes & !0x8000_0000;
        let size = ((information.nFileSizeHigh as u64) << 32) | information.nFileSizeLow as u64;
        let modified = ((information.ftLastWriteTime.dwHighDateTime as u64) << 32)
            | information.ftLastWriteTime.dwLowDateTime as u64;
        Ok((
            attributes,
            if attributes & u32::from(ATTR_DIRECTORY) != 0 {
                0
            } else {
                size
            },
            (modified / 10_000_000).saturating_sub(11_644_473_600),
            information.nNumberOfLinks,
        ))
    }
    #[cfg(not(windows))]
    {
        let metadata = fs::symlink_metadata(path)?;
        let attributes = (if metadata.is_dir() { ATTR_DIRECTORY } else { 0 })
            | (if metadata.file_type().is_symlink() {
                ATTR_REPARSE_POINT
            } else {
                0
            })
            | (if path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('.'))
            {
                ATTR_HIDDEN
            } else {
                0
            });
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_secs());
        Ok((
            attributes,
            if metadata.is_dir() { 0 } else { metadata.len() },
            modified,
            1,
        ))
    }
}

fn metadata_fields_actual_name(path: &Path) -> std::io::Result<(String, u32, u64, u64, u32)> {
    let local_started = refresh_trace_started();
    let result = metadata_fields_actual_name_local(path);
    refresh_trace(
        "metadata_actual_name_local",
        Some(path),
        local_started,
        || {
            serde_json::json!({
                "ok": result.is_ok(),
                "actual_name": result.as_ref().ok().map(|value| value.0.as_str()),
                "attributes": result.as_ref().ok().map(|value| value.1),
                "size": result.as_ref().ok().map(|value| value.2),
                "modified": result.as_ref().ok().map(|value| value.3),
                "links": result.as_ref().ok().map(|value| value.4),
                "os_error": result.as_ref().err().and_then(std::io::Error::raw_os_error),
                "error": result.as_ref().err().map(ToString::to_string),
            })
        },
    );
    #[cfg(windows)]
    if result.as_ref().is_err_and(broker_retryable) {
        let broker_started = refresh_trace_started();
        let remote = crate::metadata_broker::metadata(path);
        refresh_trace(
            "metadata_actual_name_broker",
            Some(path),
            broker_started,
            || {
                let value = remote.as_ref().and_then(|result| result.as_ref().ok());
                let error = remote.as_ref().and_then(|result| result.as_ref().err());
                serde_json::json!({
                    "available": remote.is_some(),
                    "ok": remote.as_ref().map(|result| result.is_ok()),
                    "actual_name": value.map(|value| value.name.as_str()),
                    "attributes": value.map(|value| value.attributes),
                    "size": value.map(|value| value.size),
                    "modified": value.map(|value| value.modified),
                    "links": value.map(|value| value.links),
                    "os_error": error.and_then(std::io::Error::raw_os_error),
                    "error": error.map(ToString::to_string),
                })
            },
        );
        if let Some(remote) = remote {
            return remote.map(|value| {
                (
                    value.name,
                    value.attributes,
                    value.size,
                    value.modified,
                    value.links,
                )
            });
        }
    }
    result
}

pub(crate) fn metadata_fields_actual_name_local(
    path: &Path,
) -> std::io::Result<(String, u32, u64, u64, u32)> {
    let (attributes, size, modified, link_count) = metadata_fields_with_links_local(path)?;
    // Volume roots have no file-name component and cannot be passed to a
    // FindFirstFile name lookup. Their handle metadata remains authoritative.
    if path.parent().is_none() {
        return Ok((String::new(), attributes, size, modified, link_count));
    }
    #[cfg(windows)]
    let name = {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{
            FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, WIN32_FIND_DATAW,
        };
        let wide = long_wide(path);
        let mut data = WIN32_FIND_DATAW::default();
        let handle = unsafe {
            FindFirstFileExW(
                wide.as_ptr(),
                FindExInfoBasic,
                &mut data as *mut _ as *mut _,
                FindExSearchNameMatch,
                std::ptr::null(),
                0,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        unsafe {
            FindClose(handle);
        }
        let length = data
            .cFileName
            .iter()
            .position(|&character| character == 0)
            .unwrap_or(data.cFileName.len());
        String::from_utf16(&data.cFileName[..length]).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "文件名包含无效 Unicode")
        })?
    };
    #[cfg(not(windows))]
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "文件名包含无效 Unicode")
        })?
        .to_owned();
    Ok((name, attributes, size, modified, link_count))
}

fn hard_link_paths(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    let result = hard_link_paths_local(path);
    #[cfg(windows)]
    if result.as_ref().is_err_and(broker_retryable)
        && let Some(remote) = crate::metadata_broker::hard_links(path)
    {
        return remote;
    }
    result
}

#[cfg(windows)]
pub(crate) fn hard_link_paths_local(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    use windows_sys::Win32::Foundation::{
        ERROR_HANDLE_EOF, ERROR_MORE_DATA, GetLastError, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FindClose, FindFirstFileNameW, FindNextFileNameW, GetVolumePathNameW,
    };
    struct Enumeration(windows_sys::Win32::Foundation::HANDLE);
    impl Drop for Enumeration {
        fn drop(&mut self) {
            unsafe {
                FindClose(self.0);
            }
        }
    }
    let wide = long_wide(path);
    let mut volume = vec![0u16; 32768];
    if unsafe { GetVolumePathNameW(wide.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let volume_length = volume
        .iter()
        .position(|&character| character == 0)
        .unwrap_or(volume.len());
    let volume = String::from_utf16(&volume[..volume_length])
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "卷路径编码无效"))?;
    let mut buffer = vec![0u16; 512];
    let handle = loop {
        let mut length = buffer.len() as u32;
        let handle =
            unsafe { FindFirstFileNameW(wide.as_ptr(), 0, &mut length, buffer.as_mut_ptr()) };
        if handle != INVALID_HANDLE_VALUE {
            break Enumeration(handle);
        }
        let error = unsafe { GetLastError() };
        if error == ERROR_MORE_DATA && length as usize > buffer.len() && length <= 1024 * 1024 {
            buffer.resize(length as usize, 0);
        } else {
            return Err(std::io::Error::from_raw_os_error(error as i32));
        }
    };
    let mut paths = Vec::new();
    loop {
        let length = buffer
            .iter()
            .position(|&character| character == 0)
            .unwrap_or(buffer.len());
        let name = String::from_utf16(&buffer[..length]).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "硬链接名称编码无效")
        })?;
        let relative = Path::new(name.trim_start_matches('\\'));
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "硬链接返回无效卷相对路径",
            ));
        }
        paths.push(Path::new(&volume).join(relative));
        if paths.len() > 65536 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "硬链接数量超过索引容量限制",
            ));
        }
        loop {
            let mut length = buffer.len() as u32;
            if unsafe { FindNextFileNameW(handle.0, &mut length, buffer.as_mut_ptr()) } != 0 {
                break;
            }
            let error = unsafe { GetLastError() };
            if error == ERROR_HANDLE_EOF {
                return Ok(paths);
            }
            if error == ERROR_MORE_DATA && length as usize > buffer.len() && length <= 1024 * 1024 {
                buffer.resize(length as usize, 0);
            } else {
                return Err(std::io::Error::from_raw_os_error(error as i32));
            }
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn hard_link_paths_local(_path: &Path) -> std::io::Result<Vec<PathBuf>> {
    Ok(Vec::new())
}

#[cfg(windows)]
pub(crate) fn long_wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let raw: Vec<u16> = path.as_os_str().encode_wide().collect();
    let mut result: Vec<u16> = if raw.starts_with(&[92, 92, 63, 92]) {
        raw
    } else if raw.starts_with(&[92, 92]) {
        "\\\\?\\UNC\\"
            .encode_utf16()
            .chain(raw.into_iter().skip(2))
            .collect()
    } else {
        "\\\\?\\".encode_utf16().chain(raw).collect()
    };
    result.push(0);
    result
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn accept_directory_entry(
    index: &mut Index,
    parent: u32,
    directory: &Path,
    excluded: &[String],
    include_hidden: bool,
    name: &str,
    attributes: u32,
    size: u64,
    modified: u64,
    stack: &mut Vec<u32>,
    impact: &mut ChangeImpact,
) -> Result<()> {
    let attributes = entry_attributes(attributes);
    ensure!(
        !name.is_empty()
            && name != "."
            && name != ".."
            && memchr::memchr3(0, b'/', b'\\', name.as_bytes()).is_none(),
        "目录枚举返回无效名称"
    );
    if !include_hidden && attributes & ATTR_HIDDEN != 0 {
        return Ok(());
    }
    let path = directory.join(name);
    if !should_skip(&path, excluded) {
        index.push(name, parent, attributes, size, modified)?;
        if attributes & ATTR_DIRECTORY != 0 && attributes & ATTR_REPARSE_POINT == 0 {
            stack.push(index.add_directory(display_path(&path)?, impact)?);
        }
    }
    Ok(())
}

#[cfg(windows)]
fn scan_directory(
    index: &mut Index,
    parent: u32,
    excluded: &[String],
    include_hidden: bool,
    cancel: &AtomicBool,
    stack: &mut Vec<u32>,
    impact: &mut ChangeImpact,
) -> Result<()> {
    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, GetLastError, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic, FindExSearchNameMatch,
        FindFirstFileExW, FindNextFileW, WIN32_FIND_DATAW,
    };
    struct FindHandle(windows_sys::Win32::Foundation::HANDLE);
    impl Drop for FindHandle {
        fn drop(&mut self) {
            unsafe {
                FindClose(self.0);
            }
        }
    }
    let directory = PathBuf::from(&index.directories[parent as usize]);
    let wildcard = long_wide(&directory.join("*"));
    let mut data = WIN32_FIND_DATAW::default();
    let mut handle = unsafe {
        FindFirstFileExW(
            wildcard.as_ptr(),
            FindExInfoBasic,
            &mut data as *mut _ as *mut _,
            FindExSearchNameMatch,
            std::ptr::null(),
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    if handle == INVALID_HANDLE_VALUE && unsafe { GetLastError() } == 87 {
        handle = unsafe {
            FindFirstFileExW(
                wildcard.as_ptr(),
                FindExInfoBasic,
                &mut data as *mut _ as *mut _,
                FindExSearchNameMatch,
                std::ptr::null(),
                0,
            )
        };
    }
    if handle == INVALID_HANDLE_VALUE {
        let code = unsafe { GetLastError() };
        let error = std::io::Error::from_raw_os_error(code as i32);
        if broker_retryable(&error) {
            let mut visitor = |entry: &crate::metadata_broker::Metadata| -> Result<()> {
                check_cancel(cancel)?;
                accept_directory_entry(
                    index,
                    parent,
                    &directory,
                    excluded,
                    include_hidden,
                    &entry.name,
                    entry.attributes,
                    entry.size,
                    entry.modified,
                    stack,
                    impact,
                )
            };
            if let Some(remote) = crate::metadata_broker::enumerate(&directory, &mut visitor) {
                match remote {
                    Ok(()) => return Ok(()),
                    Err(remote_error) => {
                        if let Some(error) = remote_error.downcast_ref::<std::io::Error>() {
                            if !is_missing_file(error)
                                && !crate::metadata_broker::is_reserved_namespace(error)
                            {
                                index.record_error("folder-enumeration-broker", &directory, error);
                            }
                            return Ok(());
                        }
                        return Err(remote_error);
                    }
                }
            }
        }
        if code != ERROR_FILE_NOT_FOUND && !is_missing_file(&error) {
            index.record_error("folder-enumeration-open", &directory, &error);
        }
        return Ok(());
    }
    let handle = FindHandle(handle);
    let mut step = 0usize;
    loop {
        if step & 255 == 0 {
            check_cancel(cancel)?;
        }
        step += 1;
        let length = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        match String::from_utf16(&data.cFileName[..length]) {
            Ok(name)
                if name != "."
                    && name != ".."
                    && (include_hidden
                        || data.dwFileAttributes & u32::from(ATTR_HIDDEN) == 0) =>
            {
                let ticks = ((data.ftLastWriteTime.dwHighDateTime as u64) << 32)
                    | data.ftLastWriteTime.dwLowDateTime as u64;
                let modified = (ticks / 10_000_000).saturating_sub(11_644_473_600);
                let size = if data.dwFileAttributes & u32::from(ATTR_DIRECTORY) != 0 {
                    0
                } else {
                    ((data.nFileSizeHigh as u64) << 32) | data.nFileSizeLow as u64
                };
                accept_directory_entry(
                    index,
                    parent,
                    &directory,
                    excluded,
                    include_hidden,
                    &name,
                    data.dwFileAttributes,
                    size,
                    modified,
                    stack,
                    impact,
                )?;
            }
            Err(error) => index.record_error(
                "folder-name-decode",
                &directory,
                &std::io::Error::new(std::io::ErrorKind::InvalidData, error),
            ),
            _ => {}
        }
        if unsafe { FindNextFileW(handle.0, &mut data) } == 0 {
            let code = unsafe { GetLastError() };
            let error = std::io::Error::from_raw_os_error(code as i32);
            if code != ERROR_NO_MORE_FILES && !is_missing_file(&error) {
                index.record_error("folder-enumeration-next", &directory, &error);
            }
            break;
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn scan_directory(
    index: &mut Index,
    parent: u32,
    excluded: &[String],
    include_hidden: bool,
    cancel: &AtomicBool,
    stack: &mut Vec<u32>,
    impact: &mut ChangeImpact,
) -> Result<()> {
    let directory = PathBuf::from(&index.directories[parent as usize]);
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(_) => {
            index.stats.errors += 1;
            return Ok(());
        }
    };
    for item in entries {
        check_cancel(cancel)?;
        let item = match item {
            Ok(item) => item,
            Err(_) => {
                index.stats.errors += 1;
                continue;
            }
        };
        let path = item.path();
        if should_skip(&path, excluded) {
            continue;
        }
        let Some(name) = item.file_name().to_str().map(str::to_owned) else {
            index.stats.errors += 1;
            continue;
        };
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                index.stats.errors += 1;
                continue;
            }
        };
        let is_dir = metadata.is_dir();
        let attributes = (if is_dir { ATTR_DIRECTORY } else { 0 })
            | (if metadata.file_type().is_symlink() {
                ATTR_REPARSE_POINT
            } else {
                0
            });
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_secs());
        index.push(
            &name,
            parent,
            attributes,
            if is_dir { 0 } else { metadata.len() },
            modified,
        )?;
        if is_dir {
            stack.push(index.add_directory(display_path(&path)?, impact)?);
        }
    }
    Ok(())
}

#[cfg(windows)]
fn atomic_replace(source: &Path, destination: &Path) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let source = long_wide(&std::path::absolute(source)?);
    let destination = long_wide(&std::path::absolute(destination)?);
    ensure!(
        unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } != 0,
        "{}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

#[cfg(not(windows))]
fn atomic_replace(source: &Path, destination: &Path) -> Result<()> {
    fs::rename(source, destination)?;
    Ok(())
}

const FNV_OFFSET: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;
fn hash_bytes(checksum: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *checksum = (*checksum ^ byte as u64).wrapping_mul(FNV_PRIME);
    }
}

fn read_wire_checksum(mut file: File) -> Result<u64> {
    const BUFFER_BYTES: usize = 1024 * 1024;
    let started = refresh_trace_started();
    let length = file.metadata()?.len();
    ensure!(
        (72..=MAX_DATABASE_BYTES).contains(&length),
        "索引文件长度无效"
    );
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(BUFFER_BYTES)
        .context("无法准备休眠快照校验缓冲")?;
    bytes.resize(BUFFER_BYTES, 0);
    let mut remaining = length - 8;
    let mut checksum = FNV_OFFSET;
    while remaining != 0 {
        let count = remaining.min(BUFFER_BYTES as u64) as usize;
        file.read_exact(&mut bytes[..count])?;
        hash_bytes(&mut checksum, &bytes[..count]);
        remaining -= count as u64;
    }
    refresh_trace(
        "snapshot_checksum_worker",
        None,
        started,
        || serde_json::json!({"wire_bytes":length}),
    );
    Ok(checksum)
}
struct HashedWriter<W> {
    inner: W,
    checksum: u64,
}
impl<W: Write> HashedWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            checksum: FNV_OFFSET,
        }
    }
}
impl<W: Write> Write for HashedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let count = self.inner.write(bytes)?;
        hash_bytes(&mut self.checksum, &bytes[..count]);
        Ok(count)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}
struct HashedReader<R> {
    inner: R,
    checksum: u64,
    hash_inline: bool,
}
impl<R: Read> HashedReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            checksum: FNV_OFFSET,
            hash_inline: true,
        }
    }
    #[cfg(test)]
    fn u32(&mut self) -> std::io::Result<u32> {
        let mut bytes = [0; 4];
        self.read_exact(&mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }
    fn u64(&mut self) -> std::io::Result<u64> {
        let mut bytes = [0; 8];
        self.read_exact(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }
}
impl<R: Read> Read for HashedReader<R> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let count = self.inner.read(bytes)?;
        if self.hash_inline {
            hash_bytes(&mut self.checksum, &bytes[..count]);
        }
        Ok(count)
    }
}

// Bounded wire buffering only: no alignment/native-layout assumption and no
// N-record copy. The caller validates the whole stream via inline or concurrent FNV.
fn read_wire_entries<R: Read>(
    input: &mut HashedReader<R>,
    count: usize,
    mut accept: impl FnMut(Entry, u64) -> Result<()>,
) -> Result<()> {
    const WIRE_BYTES: usize = 32;
    const BATCH_RECORDS: usize = 2048;
    let batch_records = count.min(BATCH_RECORDS);
    let capacity = batch_records
        .checked_mul(WIRE_BYTES)
        .context("索引记录缓冲长度溢出")?;
    let mut wire = Vec::new();
    wire.try_reserve_exact(capacity)
        .context("内存不足，无法准备索引记录读取缓冲")?;
    wire.resize(capacity, 0u8);
    let mut remaining = count;
    while remaining != 0 {
        let records = remaining.min(BATCH_RECORDS);
        // records <= batch_records <= 2048, so this is within the reserved
        // initialized buffer and is always a whole number of wire records.
        let bytes = records * WIRE_BYTES;
        input
            .read_exact(&mut wire[..bytes])
            .context("索引记录块读取失败")?;
        for record in wire[..bytes].chunks_exact(WIRE_BYTES) {
            let size = u64::from_le_bytes(record[16..24].try_into().expect("固定8字节字段"));
            let modified =
                u64::from_le_bytes(record[24..32].try_into().expect("固定8字节字段"));
            let item = Entry {
                name_start: u32::from_le_bytes(record[0..4].try_into().expect("固定4字节字段")),
                name_len: u16::try_from(u32::from_le_bytes(
                    record[4..8].try_into().expect("固定4字节字段"),
                ))
                .context("索引文件名长度超过容量上限")?,
                parent: u32::from_le_bytes(record[8..12].try_into().expect("固定4字节字段")),
                attributes: entry_attributes(u32::from_le_bytes(
                    record[12..16].try_into().expect("固定4字节字段"),
                )),
                size: entry_size_u32(size),
                modified: entry_time_u32(modified),
            };
            accept(item, size)?;
        }
        remaining -= records;
    }
    Ok(())
}

// Compact WWSSIDX2 rows are exactly the in-memory Entry layout: four u32
// values followed by name_len and attributes as u16. Large sizes use the
// u32::MAX sentinel and are supplied by the side table after all rows.
fn read_wire_entries_compact<R: Read>(
    input: &mut HashedReader<R>,
    count: usize,
    mut accept: impl FnMut(Entry) -> Result<()>,
) -> Result<()> {
    const WIRE_BYTES: usize = 20;
    const BATCH_RECORDS: usize = 4096;
    let batch_records = count.min(BATCH_RECORDS);
    let capacity = batch_records
        .checked_mul(WIRE_BYTES)
        .context("索引记录缓冲长度溢出")?;
    let mut wire = Vec::new();
    wire.try_reserve_exact(capacity)
        .context("内存不足，无法准备索引记录读取缓冲")?;
    wire.resize(capacity, 0u8);
    let mut remaining = count;
    while remaining != 0 {
        let records = remaining.min(BATCH_RECORDS);
        let bytes = records * WIRE_BYTES;
        input
            .read_exact(&mut wire[..bytes])
            .context("索引记录块读取失败")?;
        for record in wire[..bytes].chunks_exact(WIRE_BYTES) {
            let item = Entry {
                name_start: u32::from_le_bytes(record[0..4].try_into().expect("固定4字节字段")),
                parent: u32::from_le_bytes(record[4..8].try_into().expect("固定4字节字段")),
                size: u32::from_le_bytes(record[8..12].try_into().expect("固定4字节字段")),
                modified: u32::from_le_bytes(record[12..16].try_into().expect("固定4字节字段")),
                name_len: u16::from_le_bytes(record[16..18].try_into().expect("固定2字节字段")),
                attributes: u16::from_le_bytes(record[18..20].try_into().expect("固定2字节字段")),
            };
            accept(item)?;
        }
        remaining -= records;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_roots_are_skipped_but_not_all() {
        let dir = tempfile::tempdir().unwrap();
        let present = dir.path().to_path_buf();
        let missing = dir.path().join("已拔出的盘");
        assert_eq!(
            present_roots(&[present.clone(), missing.clone()]),
            vec![present.clone()]
        );
        // 全部缺失时原样交给建立索引流程报告错误。
        assert_eq!(
            present_roots(std::slice::from_ref(&missing)),
            vec![missing.clone()]
        );
        let options = ScanOptions {
            roots: present_roots(&[present, missing]),
            ..Default::default()
        };
        assert!(build(&options, &AtomicBool::new(false), &|_| {}).is_ok());
    }

    #[test]
    fn illegal_ascii_filename_bytes_match_previous_character_rule() {
        let check = |name: &str| {
            let old_invalid = name.contains(['\0', '/', '\\']);
            let new_invalid = memchr::memchr3(0, b'/', b'\\', name.as_bytes()).is_some();
            assert_eq!(new_invalid, old_invalid, "{name:?}");
            let old_valid = !name.is_empty() && name != "." && name != ".." && !old_invalid;
            let new_valid = !name.is_empty()
                && name != "."
                && name != ".."
                && memchr::memchr3(0, b'/', b'\\', name.as_bytes()).is_none();
            assert_eq!(new_valid, old_valid, "{name:?}");
        };
        for byte in 0u8..=127 {
            let name = format!("é{}文😀", char::from(byte));
            check(&name);
            assert_eq!(
                name.contains(['\0', '/', '\\']),
                matches!(byte, 0 | b'/' | b'\\')
            );
        }
        for base in [
            "",
            ".",
            "..",
            "a",
            "Valid_123.TXT",
            "合法名称.txt",
            "éİ文𐐀😀",
            "e\u{0301}",
            "／",
            "＼",
            "∕",
            "∖",
            "⧵",
            r"C:\目录\文件.txt",
            "C:/目录/文件.txt",
            r"\\server\共享\文件.txt",
        ] {
            check(base);
            let positions: Vec<_> = base
                .char_indices()
                .map(|(at, _)| at)
                .chain(std::iter::once(base.len()))
                .collect();
            for illegal in ['\0', '/', '\\'] {
                for &at in &positions {
                    let mut name = base.to_owned();
                    name.insert(at, illegal);
                    check(&name);
                }
            }
        }
        for lookalike in ["／", "＼", "∕", "∖", "⧵", "İé文𐐀😀"] {
            assert!(memchr::memchr3(0, b'/', b'\\', lookalike.as_bytes()).is_none());
        }
        for width in [1usize, 7, 8, 15, 16, 31, 32, 63, 64, 255, 256, 4096] {
            let base = format!("{}é文😀{}", "a".repeat(width), "Z".repeat(width));
            check(&base);
            for at in [
                0,
                1,
                7,
                8,
                15,
                16,
                31,
                32,
                63,
                64,
                255,
                256,
                width,
                width + "é".len(),
                width + "é文😀".len(),
                base.len(),
            ] {
                if at > base.len() || !base.is_char_boundary(at) {
                    continue;
                }
                for illegal in ['\0', '/', '\\'] {
                    let mut name = base.clone();
                    name.insert(at, illegal);
                    check(&name);
                }
            }
        }
    }

    fn chunk_wire_fixture(count: usize) -> Vec<u8> {
        let mut wire = Vec::new();
        for id in 0..count {
            let fields = [
                (id as u32).wrapping_mul(17),
                (id as u32 % 31) + 1,
                u32::MAX - id as u32,
                (if id % 2 == 0 {
                    u32::from(ATTR_DIRECTORY)
                } else {
                    0
                }) | (if id % 3 == 0 {
                    entry_attributes_u32(ATTR_DELETED)
                } else {
                    0
                }),
            ];
            for field in fields {
                wire.extend_from_slice(&field.to_le_bytes());
            }
            wire.extend_from_slice(&(0xfedc_ba98_7654_0000u64 + id as u64).to_le_bytes());
            wire.extend_from_slice(&(u64::MAX - id as u64).to_le_bytes());
        }
        wire
    }

    fn chunk_entry_fields(entry: &Entry) -> (u32, u32, u32, u32, u32, u32) {
        (
            entry.name_start,
            u32::from(entry.name_len),
            entry.parent,
            entry_attributes_u32(entry.attributes),
            entry.size,
            entry.modified,
        )
    }

    #[test]
    fn chunked_entry_wire_matches_legacy_codec_checksum_and_exact_trailer() {
        use std::io::Cursor;
        struct Counted {
            inner: Cursor<Vec<u8>>,
            reads: usize,
        }
        impl Read for Counted {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                self.reads += 1;
                self.inner.read(bytes)
            }
        }
        for count in [0usize, 1, 2047, 2048, 2049, 4099] {
            let wire = chunk_wire_fixture(count);
            let seed = 0x9e37_79b9_7f4a_7c15;
            let mut expected_hash = seed;
            hash_bytes(&mut expected_hash, &wire);
            let mut data = wire.clone();
            data.extend_from_slice(&expected_hash.to_le_bytes());
            data.push(0xa7);
            let mut legacy = HashedReader::new(Cursor::new(&data));
            legacy.checksum = seed;
            let mut expected = Vec::new();
            for _ in 0..count {
                let name_start = legacy.u32().unwrap();
                let name_len = legacy.u32().unwrap();
                let parent = legacy.u32().unwrap();
                let attributes = legacy.u32().unwrap();
                let size = legacy.u64().unwrap();
                let modified = legacy.u64().unwrap();
                expected.push((
                    name_start,
                    name_len,
                    parent,
                    attributes,
                    entry_size_u32(size),
                    entry_time_u32(modified),
                ));
            }
            let legacy_checksum = legacy.checksum;
            let mut input = HashedReader::new(Counted {
                inner: Cursor::new(data),
                reads: 0,
            });
            input.checksum = seed;
            let mut actual = Vec::new();
            read_wire_entries(&mut input, count, |entry, _| {
                actual.push(chunk_entry_fields(&entry));
                Ok(())
            })
            .unwrap();
            assert_eq!(actual, expected, "count={count}");
            assert_eq!(input.checksum, legacy_checksum);
            assert_eq!(input.checksum, expected_hash);
            assert_eq!(input.inner.inner.position(), (count * 32) as u64);
            assert_eq!(input.inner.reads, count.div_ceil(2048));
            let mut checksum = [0; 8];
            input.inner.read_exact(&mut checksum).unwrap();
            assert_eq!(u64::from_le_bytes(checksum), expected_hash);
            assert_eq!(input.checksum, expected_hash, "trailer must bypass hashing");
            let mut trailing = [0];
            input.inner.read_exact(&mut trailing).unwrap();
            assert_eq!(trailing, [0xa7]);
        }
    }

    #[test]
    fn chunked_entry_wire_handles_fragmented_interrupted_reads_and_truncation() {
        use std::io::{Cursor, Error, ErrorKind};
        struct Fragmented {
            inner: Cursor<Vec<u8>>,
            reads: usize,
        }
        impl Read for Fragmented {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                self.reads += 1;
                if self.reads % 7 == 1 {
                    return Err(Error::from(ErrorKind::Interrupted));
                }
                let take = bytes.len().min(3);
                self.inner.read(&mut bytes[..take])
            }
        }
        let wire = chunk_wire_fixture(2049);
        let mut expected_hash = FNV_OFFSET;
        hash_bytes(&mut expected_hash, &wire);
        let mut input = HashedReader::new(Fragmented {
            inner: Cursor::new(wire),
            reads: 0,
        });
        let mut seen = 0;
        read_wire_entries(&mut input, 2049, |_, _| {
            seen += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, 2049);
        assert_eq!(input.checksum, expected_hash);
        for count in [1usize, 2049] {
            for missing in 1..=31 {
                let mut wire = chunk_wire_fixture(count);
                wire.truncate(wire.len() - missing);
                let mut input = HashedReader::new(Cursor::new(wire));
                let mut seen = 0;
                let error = read_wire_entries(&mut input, count, |_, _| {
                    seen += 1;
                    Ok(())
                })
                .unwrap_err();
                assert_eq!(
                    error
                        .downcast_ref::<std::io::Error>()
                        .map(std::io::Error::kind),
                    Some(ErrorKind::UnexpectedEof)
                );
                assert_eq!(
                    seen,
                    ((count - 1) / 2048) * 2048,
                    "no partial batch callbacks"
                );
            }
        }
    }

    #[test]
    fn chunked_entry_wire_propagates_io_and_visitor_errors() {
        use std::io::{Cursor, Error, ErrorKind};
        struct Failing(Cursor<Vec<u8>>);
        impl Read for Failing {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                let remaining = 17usize.saturating_sub(self.0.position() as usize);
                if remaining == 0 {
                    return Err(Error::new(
                        ErrorKind::PermissionDenied,
                        "sentinel read failure",
                    ));
                }
                let take = remaining.min(bytes.len());
                self.0.read(&mut bytes[..take])
            }
        }
        let mut input = HashedReader::new(Failing(Cursor::new(chunk_wire_fixture(1))));
        let mut seen = 0;
        let error = read_wire_entries(&mut input, 1, |_, _| {
            seen += 1;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(ErrorKind::PermissionDenied)
        );
        assert_eq!(seen, 0);
        let mut input = HashedReader::new(Cursor::new(chunk_wire_fixture(4097)));
        let mut seen = 0;
        let error = read_wire_entries(&mut input, 4097, |_, _| {
            seen += 1;
            if seen == 201 {
                anyhow::bail!("测试验证拒绝");
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "测试验证拒绝");
        assert_eq!(
            seen, 201,
            "do not invoke later record callbacks after a validation error"
        );
        assert_eq!(
            input.inner.position(),
            2048 * 32,
            "only the first bounded batch was read"
        );
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let suffix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("wwss-engine-{}-{suffix}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn options(&self) -> ScanOptions {
            ScanOptions {
                roots: vec![self.0.clone()],
                excluded: Vec::new(),
                include_hidden: true,
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn scan(options: &ScanOptions) -> Index {
        build(options, &AtomicBool::new(false), &|_| {}).unwrap()
    }

    #[test]
    fn canonical_name_flag_skips_second_dedup_and_recomputes_after_append() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("a.txt"), b"x").unwrap();
        let index = scan(&fixture.options());
        let first_db = fixture.0.join("first.db");
        index.save(&first_db).unwrap();
        let mut loaded = Index::load(&first_db).unwrap();
        assert!(loaded.names_deduped);

        loaded.push("a.txt", 0, 0, 1, 1).unwrap();
        assert!(!loaded.names_deduped);
        let duplicate_bytes = loaded.names.len();
        let second_db = fixture.0.join("second.db");
        loaded.save(&second_db).unwrap();
        let reloaded = Index::load(&second_db).unwrap();
        assert!(reloaded.names_deduped);
        assert!(
            reloaded.names.len() < duplicate_bytes,
            "重复名称应在重新加载时被压缩"
        );
    }

    #[test]
    fn cancelled_root_refresh_preserves_the_last_complete_snapshot() {
        use crate::watch::{Change, ChangeKind};
        let fixture = Fixture::new();
        let original = fixture.0.join("原有.txt");
        fs::write(&original, b"old").unwrap();
        let options = fixture.options();
        let mut index = scan(&options);
        let stored = Fixture::new();
        let database = stored.0.join("index.db");
        index.save(&database).unwrap();
        let bytes = fs::read(&database).unwrap();
        fs::remove_file(&original).unwrap();
        fs::write(fixture.0.join("新建.txt"), b"new").unwrap();
        let changes = [Change {
            path: fixture.0.clone(),
            kind: ChangeKind::Rescan,
        }];
        let cancel = AtomicBool::new(true);
        let error = index
            .refresh_changes_with_snapshots_cancelable(&changes, &options, &cancel)
            .err()
            .unwrap();
        assert!(error.to_string().contains("取消"));
        assert_eq!(index.stats.files, 1);
        assert!(index.entries.iter().enumerate().any(|(id, _)| {
            index.name(id) == "原有.txt" && index.entries[id].attributes & ATTR_DELETED == 0
        }));
        assert_eq!(fs::read(&database).unwrap(), bytes);
        let restored = Index::load(&database).unwrap();
        assert_eq!(restored.stats.files, 1);

        // Existing callers still complete conservative rescans unchanged.
        index.refresh_changes(&changes, &options).unwrap();
        assert!(index.entries.iter().enumerate().any(|(id, _)| {
            index.name(id) == "新建.txt" && index.entries[id].attributes & ATTR_DELETED == 0
        }));
        assert!(!index.entries.iter().enumerate().any(|(id, _)| {
            index.name(id) == "原有.txt" && index.entries[id].attributes & ATTR_DELETED == 0
        }));
    }

    #[test]
    fn refresh_snapshots_skip_unrelated_rows_and_keep_relevant_changes() {
        use crate::query::{
            ExeScope, SearchOptions, refresh_changes_affect_query, search_reference,
        };
        use crate::watch::{Change, ChangeKind};
        let fixture = Fixture::new();
        for id in 0..12 {
            fs::write(fixture.0.join(format!("命中-{id:02}.txt")), b"old").unwrap();
        }
        let noise = fixture.0.join("后台.log");
        fs::write(&noise, b"old").unwrap();
        let options = fixture.options();
        let query_options = SearchOptions::default();
        let mut index = scan(&options);
        let parent = index.entries[0].parent;
        for id in 0..5000 {
            index
                .append_delta(&format!("unrelated-{id:04}.bin"), parent, 0, 3, 1)
                .unwrap();
        }
        index.sort_for_incremental();
        assert_eq!(
            search_reference(&index, "命中", &query_options, usize::MAX)
                .unwrap()
                .total,
            12
        );
        let relevant = |snapshots: &RefreshSnapshots| {
            refresh_changes_affect_query(snapshots, "命中", &query_options, ExeScope::Any).unwrap()
        };
        for size in [7, 9, 11] {
            fs::write(&noise, vec![b'x'; size]).unwrap();
            let (_, snapshots) = index
                .refresh_changes_with_snapshots(
                    &[Change {
                        path: noise.clone(),
                        kind: ChangeKind::Modified,
                    }],
                    &options,
                )
                .unwrap();
            let snapshots = snapshots.unwrap();
            assert_eq!(snapshots.before.entries().len(), 1);
            assert_eq!(snapshots.after.entries().len(), 1);
            assert!(!relevant(&snapshots));
        }
        let matched = fixture.0.join("命中-00.txt");
        fs::write(&matched, b"new size").unwrap();
        let (_, snapshots) = index
            .refresh_changes_with_snapshots(
                &[Change {
                    path: matched.clone(),
                    kind: ChangeKind::Modified,
                }],
                &options,
            )
            .unwrap();
        assert!(relevant(&snapshots.unwrap()));
        let added = fixture.0.join("命中-new.txt");
        fs::write(&added, b"added").unwrap();
        let (_, snapshots) = index
            .refresh_changes_with_snapshots(
                &[Change {
                    path: added.clone(),
                    kind: ChangeKind::Namespace,
                }],
                &options,
            )
            .unwrap();
        assert!(relevant(&snapshots.unwrap()));
        let renamed = fixture.0.join("other.txt");
        fs::rename(&added, &renamed).unwrap();
        let (_, snapshots) = index
            .refresh_changes_with_snapshots(
                &[
                    Change {
                        path: added,
                        kind: ChangeKind::Namespace,
                    },
                    Change {
                        path: renamed,
                        kind: ChangeKind::Namespace,
                    },
                ],
                &options,
            )
            .unwrap();
        assert!(relevant(&snapshots.unwrap()));
        fs::remove_file(&matched).unwrap();
        let (_, snapshots) = index
            .refresh_changes_with_snapshots(
                &[Change {
                    path: matched,
                    kind: ChangeKind::Namespace,
                }],
                &options,
            )
            .unwrap();
        assert!(relevant(&snapshots.unwrap()));
        let directory = fixture.0.join("new-directory");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("命中-inside.txt"), b"nested").unwrap();
        let (_, snapshots) = index
            .refresh_changes_with_snapshots(
                &[Change {
                    path: directory,
                    kind: ChangeKind::Namespace,
                }],
                &options,
            )
            .unwrap();
        assert!(
            snapshots.is_none(),
            "a subtree scan must retain conservative refresh"
        );
        let (_, snapshots) = index
            .refresh_changes_with_snapshots(
                &[Change {
                    path: fixture.0.clone(),
                    kind: ChangeKind::Rescan,
                }],
                &options,
            )
            .unwrap();
        assert!(snapshots.is_none());
    }

    #[test]
    fn unicode_metadata_empty_directory_and_round_trip() {
        assert_eq!(std::mem::size_of::<Entry>(), 20);
        let fixture = Fixture::new();
        fs::write(fixture.0.join("中文报告.txt"), b"1234567").unwrap();
        fs::create_dir(fixture.0.join("空目录")).unwrap();
        let index = scan(&fixture.options());
        assert_eq!(
            (index.stats.files, index.stats.folders, index.stats.errors),
            (1, 1, 0)
        );
        let id = (0..index.entries.len())
            .find(|&id| index.name(id) == "中文报告.txt")
            .unwrap();
        assert_eq!(index.entries[id].size, 7);
        assert!(index.entries[id].modified > 1_600_000_000);
        assert_eq!(index.full_path(id), fixture.0.join("中文报告.txt"));
        let path = fixture.0.join("index.db");
        index.save(&path).unwrap();
        let loaded = Index::load(&path).unwrap();
        assert_eq!(loaded.names, index.names);
        assert_eq!(loaded.directories, index.directories);
        assert_eq!(loaded.entries.len(), 2);
        index.save(&path).unwrap(); // 已有文件原子替换。
        assert_eq!(Index::load(&path).unwrap().stats.files, 1);
    }

    #[test]
    fn overlapping_roots_exclusion_boundary_and_cancellation() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.0.join("skip")).unwrap();
        fs::create_dir_all(fixture.0.join("skip2")).unwrap();
        fs::write(fixture.0.join("skip/a.txt"), b"a").unwrap();
        fs::write(fixture.0.join("skip2/b.txt"), b"b").unwrap();
        let mut options = fixture.options();
        options
            .roots
            .extend([fixture.0.clone(), fixture.0.join("skip2")]);
        options.excluded.push(fixture.0.join("skip"));
        let index = scan(&options);
        assert_eq!((index.stats.files, index.stats.folders), (1, 1));
        assert!((0..index.entries.len()).any(|id| index.name(id) == "b.txt"));
        assert!(
            build(&options, &AtomicBool::new(true), &|_| {})
                .unwrap_err()
                .to_string()
                .contains("取消")
        );
        options.roots.clear();
        assert!(build(&options, &AtomicBool::new(false), &|_| {}).is_err());
    }

    #[test]
    fn wake_order_companion_preserves_names_and_rejects_damage_or_other_database() {
        let fixture = Fixture::new();
        for name in ["chapter10.txt", "chapter2.txt", "其他.txt"] {
            fs::write(fixture.0.join(name), b"data").unwrap();
        }
        let options = fixture.options();
        let mut index = scan(&options);
        let prepared = index.prepare_hibernation().unwrap();
        let database = fixture.0.join("hibernate.db");
        let order = fixture.0.join("hibernate.order");
        let checksum = index.save_with_checksum(&database).unwrap();
        let load = || {
            Index::load_hibernation(
                &mut File::open(&database).unwrap(),
                Some(prepared),
                None,
                Some((&order, SortOrder::Name)),
            )
            .unwrap()
        };
        assert!(
            !index
                .write_wake_order(&order, checksum, SortOrder::Name)
                .unwrap()
        );
        assert!(!order.exists());
        index.name_order_snapshot().unwrap();
        assert!(
            index
                .write_wake_order(&order, checksum, SortOrder::Name)
                .unwrap()
        );
        let expected = crate::query::search(&index, "", &Default::default(), usize::MAX).unwrap();
        let mut valid = load();
        assert_eq!(
            valid
                .complete_cached_name_order(SortOrder::Name, true)
                .unwrap(),
            expected.ids
        );
        assert_eq!(valid.name(expected.ids[0] as usize), "chapter2.txt");
        let added = fixture.0.join("chapter1.txt");
        fs::write(&added, b"new").unwrap();
        let removed = fixture.0.join("chapter10.txt");
        let renamed = fixture.0.join("chapter21.txt");
        fs::rename(&removed, &renamed).unwrap();
        valid
            .refresh_paths(&[added, removed, renamed], &options)
            .unwrap();
        assert!(
            valid
                .complete_cached_name_order(SortOrder::Name, true)
                .is_none()
        );
        let delta = valid
            .reconcile_verified_wake_order(SortOrder::Name)
            .unwrap()
            .unwrap();
        let reference =
            crate::query::search_reference(&valid, "", &Default::default(), usize::MAX).unwrap();
        assert_eq!(delta, reference.ids);
        let names = delta
            .iter()
            .map(|&id| valid.name(id as usize))
            .collect::<Vec<_>>();
        assert_eq!(
            &names[..3],
            &["chapter1.txt", "chapter2.txt", "chapter21.txt"]
        );

        let mut bad = fs::read(&order).unwrap();
        let end = bad.len() - 1;
        bad[end] ^= 1;
        fs::write(&order, bad).unwrap();
        assert!(
            load()
                .complete_cached_name_order(SortOrder::Name, true)
                .is_none()
        );
        assert!(
            index
                .write_wake_order(&order, checksum ^ 1, SortOrder::Name)
                .unwrap()
        );
        assert!(
            load()
                .complete_cached_name_order(SortOrder::Name, true)
                .is_none()
        );

        assert!(
            index
                .write_wake_order(&order, checksum, SortOrder::Name)
                .unwrap()
        );
        let good = fs::read(&order).unwrap();
        let payload_end = good.len() - 8;
        for replacement in [good[24..28].try_into().unwrap(), u32::MAX.to_le_bytes()] {
            let mut bad = good.clone();
            bad[28..32].copy_from_slice(&replacement);
            let mut checksum = FNV_OFFSET;
            hash_bytes(&mut checksum, &bad[..payload_end]);
            bad[payload_end..].copy_from_slice(&checksum.to_le_bytes());
            fs::write(&order, bad).unwrap();
            assert!(
                load()
                    .complete_cached_name_order(SortOrder::Name, true)
                    .is_none()
            );
        }
        fs::write(&order, &good[..payload_end]).unwrap();
        assert!(
            load()
                .complete_cached_name_order(SortOrder::Name, true)
                .is_none()
        );
        fs::remove_file(&order).unwrap();
        assert!(
            load()
                .complete_cached_name_order(SortOrder::Name, true)
                .is_none()
        );
        index.sort_for_incremental();
        assert!(
            !index
                .write_wake_order(&order, checksum, SortOrder::Name)
                .unwrap()
        );
        assert!(!order.exists());
    }

    #[test]
    fn parallel_empty_wake_order_replays_removals_and_falls_back_past_delta_cap() {
        let fixture = Fixture::new();
        let count = crate::parallel::MIN_PARALLEL_ENTRIES;
        let mut names = String::new();
        let entries = (0..count)
            .map(|i| {
                let start = names.len();
                let group = i % 4;
                let extension = [".exe", ".txt", ".bin", ""][group];
                names.push_str(&format!("第{i}{extension}"));
                Entry {
                    name_start: start as u32,
                    name_len: (names.len() - start) as u16,
                    parent: 0,
                    attributes: if group == 3 { ATTR_DIRECTORY } else { 0 },
                    size: 0,
                    modified: i as u32,
                }
            })
            .collect();
        let mut index = Index::from_parts(
            entries,
            names,
            vec![absolute_display_path(&fixture.0).unwrap()],
            IndexStats {
                files: (count - count / 4) as u64,
                folders: (count / 4) as u64,
                ..Default::default()
            },
        )
        .unwrap();
        let prepared = index.prepare_hibernation().unwrap();
        let database = fixture.0.join("snapshot.db");
        let order = fixture.0.join("snapshot.order");
        let checksum = index.save_with_checksum(&database).unwrap();
        index.complete_order_snapshot(SortOrder::Preferred).unwrap();
        assert!(
            index
                .write_wake_order(&order, checksum, SortOrder::Preferred)
                .unwrap()
        );
        let mismatched = Index::load_hibernation(
            &mut File::open(&database).unwrap(),
            Some(prepared),
            None,
            Some((&order, SortOrder::Name)),
        )
        .unwrap();
        assert!(!mismatched.has_complete_order(SortOrder::Name));
        assert_eq!(mismatched.entries.len(), count);
        let load = || {
            Index::load_hibernation(
                &mut File::open(&database).unwrap(),
                Some(prepared),
                Some(File::open(&database).unwrap()),
                Some((&order, SortOrder::Preferred)),
            )
            .unwrap()
        };
        let options = crate::query::SearchOptions {
            sort: crate::query::SortOrder::Preferred,
            ..Default::default()
        };
        for removals in [0, 1, 128, 129] {
            let mut valid = load();
            let before = valid
                .complete_cached_name_order(SortOrder::Preferred, true)
                .unwrap();
            for id in 0..removals {
                valid.invalidate_entry(id);
            }
            let result = crate::query::search(&valid, "", &options, usize::MAX).unwrap();
            let reference =
                crate::query::search_reference(&valid, "", &options, usize::MAX).unwrap();
            assert_eq!(result.ids, reference.ids);
            assert_eq!(result.total, count - removals);
            assert_eq!(before.len(), count);
            if removals == 0 {
                assert!(Arc::ptr_eq(&before, &result.ids));
            }
            if removals <= 128 {
                assert_eq!(valid.name_order_stats().prefix_len, 0);
            }
        }

        let mut valid = load();
        let old = fixture.0.join("第1.txt");
        let renamed = fixture.0.join("第1.exe");
        fs::write(&old, b"test").unwrap();
        fs::rename(&old, &renamed).unwrap();
        valid
            .refresh_paths(&[old, renamed], &fixture.options())
            .unwrap();
        let result = crate::query::search(&valid, "", &options, usize::MAX).unwrap();
        let reference = crate::query::search_reference(&valid, "", &options, usize::MAX).unwrap();
        assert_eq!(result.ids, reference.ids);
        assert_eq!(valid.name(result.ids[1] as usize), "第1.exe");
        assert_eq!(valid.name_order_stats().prefix_len, 0);
    }

    #[test]
    fn prepared_hibernation_reuses_bounded_growth_and_validates_order_and_checksum() {
        let fixture = Fixture::new();
        for folder in ["left", "right"] {
            fs::create_dir(fixture.0.join(folder)).unwrap();
            fs::write(fixture.0.join(folder).join("shared.txt"), b"x").unwrap();
        }
        let options = fixture.options();
        let mut index = scan(&options);
        let old_len = index.names.len();
        let prepared = index.prepare_hibernation().unwrap();
        // Fresh builds already intern once; a second preparation is idempotent.
        assert!(prepared <= old_len as u64);
        let database = fixture.0.join("hibernation.db");
        let load = || {
            Index::load_hibernation(
                &mut File::open(&database).unwrap(),
                Some(prepared),
                None,
                None,
            )
        };
        index.save(&database).unwrap();
        let mut loaded = load().unwrap();
        assert_eq!(
            loaded.incremental.interned_name_bytes,
            Some(prepared as usize)
        );

        let new_file = fixture.0.join("left/new.txt");
        fs::write(&new_file, b"y").unwrap();
        loaded.refresh_paths(&[new_file], &options).unwrap();
        assert_eq!(loaded.prepare_hibernation().unwrap(), prepared);
        assert!(loaded.names.len() > prepared as usize);
        loaded.save(&database).unwrap();
        let mut restored = load().unwrap();
        assert_eq!(
            restored.incremental.interned_name_bytes,
            Some(prepared as usize)
        );
        assert_eq!(restored.incremental.sorted_len, restored.entries.len());
        assert_eq!(restored.stats.files, 3);
        let ordered = (0..restored.entries.len())
            .map(|id| restored.full_path(id))
            .collect::<Vec<_>>();

        // Even a valid checksum and claimed preparation do not let an
        // unsorted legacy file publish the wrong parent ranges.
        let last = restored.entries.len() - 1;
        restored.entries.swap(0, last);
        restored.save(&database).unwrap();
        let sorted = load().unwrap();
        assert_eq!(
            (0..sorted.entries.len())
                .map(|id| sorted.full_path(id))
                .collect::<Vec<_>>(),
            ordered
        );
        let mut bad = fs::read(&database).unwrap();
        *bad.last_mut().unwrap() ^= 1;
        fs::write(&database, bad).unwrap();
        assert!(load().is_err());
    }

    #[test]
    fn parallel_snapshot_checksum_rejects_valid_structure_with_corrupted_body() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("name.txt"), b"x").unwrap();
        let mut index = scan(&fixture.options());
        let prepared = index.prepare_hibernation().unwrap();
        let path = fixture.0.join("parallel.db");
        index.save(&path).unwrap();
        let load = || {
            Index::load_hibernation(
                &mut File::open(&path).unwrap(),
                Some(prepared),
                Some(File::open(&path).unwrap()),
                None,
            )
        };
        assert_eq!(load().unwrap().stats.files, 1);
        let mut invalid = fs::read(&path).unwrap();
        let modified_time = invalid.len() - 16;
        invalid[modified_time] ^= 1;
        fs::write(&path, invalid).unwrap();
        assert!(load().unwrap_err().to_string().contains("索引校验失败"));
    }

    #[test]
    fn loaded_name_arena_checks_referenced_spans_when_unreferenced_bytes_are_forbidden() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("name.txt"), b"x").unwrap();
        let mut index = scan(&fixture.options());
        let prepared = index.prepare_hibernation().unwrap();
        let path = fixture.0.join("unreferenced.db");
        let load =
            || Index::load_hibernation(&mut File::open(&path).unwrap(), Some(prepared), None, None);
        index.names.push_str("/\\\0");
        index.save(&path).unwrap();
        assert_eq!(load().unwrap().name(0), "name.txt");
        assert_eq!(Index::load(&path).unwrap().name(0), "name.txt");

        let start = index.entries[0].name_start as usize;
        index.names.replace_range(start..start + 1, "/");
        index.save(&path).unwrap();
        assert!(load().unwrap_err().to_string().contains("索引名称无效"));
        assert!(Index::load(&path).is_err());
    }

    #[test]
    fn corrupt_and_oversized_database_is_rejected() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("x.txt"), b"x").unwrap();
        let index = scan(&fixture.options());
        let path = fixture.0.join("test.db");
        index.save(&path).unwrap();
        let valid = fs::read(&path).unwrap();
        let mut corrupted = valid.clone();
        corrupted[64] ^= 1;
        fs::write(&path, corrupted).unwrap();
        assert!(Index::load(&path).is_err());
        let mut oversized = valid.clone();
        oversized[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
        fs::write(&path, oversized).unwrap();
        assert!(Index::load(&path).is_err());
        fs::write(&path, &valid[..valid.len() - 1]).unwrap();
        assert!(Index::load(&path).is_err());
    }

    #[test]
    fn raw_components_reject_bad_utf8_before_sorting() {
        let entries = vec![Entry {
            name_start: 0,
            name_len: 1,
            parent: 0,
            attributes: 0,
            size: 0,
            modified: 0,
        }];
        let result = Index::from_components(
            entries,
            Vec::new(),
            vec![0xff],
            vec!["C:\\".to_owned()],
            IndexStats {
                files: 1,
                ..Default::default()
            },
        );
        assert!(result.unwrap_err().to_string().contains("编码损坏"));
    }

    #[cfg(windows)]
    #[test]
    fn unicode_path_keys_match_windows_ordinal_for_all_fixture_pairs() {
        use windows_sys::Win32::Globalization::CompareStringOrdinal;
        prepare_path_keys().unwrap();
        let fixtures = [
            "µ",
            "Μ",
            "μ",
            "ß",
            "SS",
            "ẞ",
            "K",
            "K",
            "k",
            "ſ",
            "S",
            "s",
            "ı",
            "I",
            "İ",
            "i",
            "é",
            "e\u{301}",
            "𐐨",
            "𐐀",
            "中文路径",
        ];
        for left in fixtures {
            for right in fixtures {
                let a: Vec<_> = left.encode_utf16().collect();
                let b: Vec<_> = right.encode_utf16().collect();
                let native = unsafe {
                    CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1)
                };
                assert_ne!(native, 0);
                let expected = native == 2;
                assert_eq!(path_equal(left, right), expected, "{left:?}/{right:?}");
                assert_eq!(
                    path_key(left) == path_key(right),
                    expected,
                    "{left:?}/{right:?}"
                );
                if expected {
                    assert_eq!(key_hash(left), key_hash(right));
                }
            }
        }
        assert!(path_equal("C:/测试/μ/", "c:\\测试\\Μ"));
        assert_eq!(key_hash("C:/测试/μ/"), key_hash("c:\\测试\\Μ"));
    }

    #[cfg(windows)]
    #[test]
    fn ordinal_subtree_prefix_matches_materialized_path_keys() {
        prepare_path_keys().unwrap();
        let paths = [
            "",
            "/",
            "\\",
            "C:",
            "C:\\",
            "c:/",
            "C:\\Parent",
            "c:/parent//",
            "C:\\PARENT\\child",
            "C:\\Parentish",
            "D:\\Parent",
            "C:\\测试\\μ",
            "c:/测试/Μ/文档",
            "C:\\K",
            "C:\\K\\suffix",
            "C:\\ß",
            "C:\\ẞ\\suffix",
            "C:\\𐐨",
            "C:\\𐐀\\suffix",
            "C:\\�\\suffix",
            "\\\\server\\share",
            "//SERVER/share/folder/",
            "\\\\?\\C:\\Parent\\child",
        ];
        for parent in paths {
            let key: Vec<_> = ordinal_path_units(parent).collect();
            let legacy_parent = path_key(parent);
            for candidate in paths {
                assert_eq!(
                    within_ordinal_path(candidate, &key),
                    within(&path_key(candidate), &legacy_parent),
                    "{candidate:?} below {parent:?}"
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn distinct_unicode_files_and_directories_keep_independent_delta_ids() {
        let fixture = Fixture::new();
        for (number, (first, second)) in
            [("K.txt", "K.txt"), ("ß.txt", "ẞ.txt"), ("𐐨.txt", "𐐀.txt")]
                .into_iter()
                .enumerate()
        {
            let root = fixture.0.join(number.to_string());
            fs::create_dir(&root).unwrap();
            let options = ScanOptions {
                roots: vec![root.clone()],
                ..Default::default()
            };
            let mut index = scan(&options);
            for (name, bytes) in [(first, b"first".as_slice()), (second, b"second".as_slice())] {
                let path = root.join(name);
                fs::write(&path, bytes).unwrap();
                index.refresh_paths(&[path], &options).unwrap();
            }
            assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
            assert_eq!(index.stats.files, 2);
            let first_id = index
                .entries
                .iter()
                .enumerate()
                .find(|(id, entry)| {
                    entry.attributes & ATTR_DELETED == 0 && index.name(*id) == first
                })
                .unwrap()
                .0;
            let second_id = index
                .entries
                .iter()
                .enumerate()
                .find(|(id, entry)| {
                    entry.attributes & ATTR_DELETED == 0 && index.name(*id) == second
                })
                .unwrap()
                .0;
            fs::write(root.join(first), b"updated-first").unwrap();
            index.refresh_paths(&[root.join(first)], &options).unwrap();
            assert_eq!(index.entries[first_id].size, 13);
            assert_eq!(index.entries[second_id].size, 6);
            assert_eq!(index.name(second_id), second);
            assert_eq!(index.stats.files, 2);
        }
        let excluded = fixture.0.join("K");
        let included = fixture.0.join("K");
        fs::create_dir(&excluded).unwrap();
        fs::create_dir(&included).unwrap();
        fs::write(excluded.join("excluded.txt"), b"a").unwrap();
        fs::write(included.join("included.txt"), b"b").unwrap();
        let both_options = ScanOptions {
            roots: vec![excluded.clone(), included.clone()],
            ..Default::default()
        };
        let mut both = scan(&both_options);
        assert_eq!(both.stats.files, 2);
        fs::write(excluded.join("excluded.txt"), b"updated-a").unwrap();
        both.refresh_paths(&[excluded.join("excluded.txt")], &both_options)
            .unwrap();
        assert_eq!(both.stats.files, 2);
        let paths: HashSet<_> = both
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.attributes & ATTR_DELETED == 0)
            .map(|(id, _)| both.full_path(id))
            .collect();
        assert!(paths.contains(&excluded.join("excluded.txt")));
        assert!(paths.contains(&included.join("included.txt")));
        let options = ScanOptions {
            roots: vec![excluded.clone(), included.clone()],
            excluded: vec![excluded],
            include_hidden: true,
        };
        let mut index = scan(&options);
        assert_eq!(index.stats.files, 1);
        assert_eq!(index.name(0), "included.txt");
        fs::write(included.join("included.txt"), b"updated").unwrap();
        index
            .refresh_paths(&[included.join("included.txt")], &options)
            .unwrap();
        assert_eq!(index.stats.files, 1);
        assert_eq!(index.entries[0].size, 7);
    }

    #[cfg(windows)]
    #[test]
    fn unicode_case_only_rename_of_appended_delta_keeps_id() {
        let fixture = Fixture::new();
        let options = fixture.options();
        let mut index = scan(&options);
        let old = fixture.0.join("Μ.txt");
        let new = fixture.0.join("μ.txt");
        fs::write(&old, b"greek").unwrap();
        index
            .refresh_paths(std::slice::from_ref(&old), &options)
            .unwrap();
        let original = index.entries.len() - 1;
        fs::rename(&old, &new).unwrap();
        assert!(old.exists());
        index.refresh_paths(&[old, new], &options).unwrap();
        assert_eq!(index.entries.len(), 1);
        assert_eq!(index.stats.files, 1);
        assert_eq!(index.name(original), "μ.txt");
        assert_eq!(index.entries[original].attributes & ATTR_DELETED, 0);
    }

    #[test]
    fn name_cache_preserves_ids_metadata_delta_deletion_merge_and_compaction() {
        prepare_path_keys().unwrap();
        let mut index = Index::empty();
        index.directories.push("C:\\root").unwrap();
        for id in 0..9500 {
            index
                .push(&format!("name-{id:06}.txt"), 0, 0, id, 0)
                .unwrap();
        }
        index.sort_for_incremental();
        let check = |index: &Index| {
            let options = crate::query::SearchOptions::default();
            for limit in [0, 17, 1000, usize::MAX] {
                let actual = crate::query::search(index, "", &options, limit).unwrap();
                let reference = crate::query::search_reference(index, "", &options, limit).unwrap();
                assert_eq!(actual.total, reference.total);
                assert_eq!(actual.ids, reference.ids);
            }
        };
        assert_eq!(index.name_order_stats().builds, 0);
        check(&index);
        let snapshot = index.name_order_snapshot().unwrap();
        assert_eq!(snapshot.stats.builds, 1);
        assert_eq!(snapshot.stats.dirty_len, 0);
        let base = Arc::clone(&snapshot.base);
        drop(snapshot);
        let stable_name = index.name(9000).to_owned();
        index.entries[9000].size += 100;
        assert_eq!(index.name_order_stats().dirty_len, 0);
        assert!(Arc::ptr_eq(
            &base,
            &index.name_order_snapshot().unwrap().base
        ));
        index.update_entry_name(100, "A-renamed.txt").unwrap();
        index.update_entry_name(100, "B-renamed.txt").unwrap();
        assert_eq!(index.name_order_stats().dirty_len, 1);
        index.invalidate_entry(200);
        index.append_delta("000-added.txt", 0, 0, 3, 0).unwrap();
        check(&index);
        assert_eq!(index.name_order_stats().builds, 1);
        assert_eq!(index.name_order_stats().merges, 0);
        for id in 300..4500 {
            index
                .update_entry_name(id, &format!("changed-{id:06}.txt"))
                .unwrap();
        }
        check(&index);
        assert_eq!(index.name_order_stats().merges, 1);
        assert_eq!(index.name_order_stats().dirty_len, 0);
        assert_eq!(index.name(9000), stable_name);
        assert_eq!(index.entries[9000].attributes & ATTR_DELETED, 0);
        assert_eq!(base.len(), 9500); // an old snapshot never aliases a changed vector
        index.compact();
        assert_eq!(index.name_order_stats().builds, 1);
        check(&index);
        assert_eq!(index.name_order_stats().builds, 2);
    }

    #[test]
    fn name_gram_cache_lifecycle_preserves_exact_queries_and_metadata_does_not_invalidate() {
        let mut names = String::new();
        let mut entries = Vec::new();
        for id in 0..50_017u32 {
            let name = format!("alpha-config-{id:05}.txt");
            entries.push(Entry {
                name_start: names.len() as u32,
                name_len: name.len() as u16,
                parent: id % 2,
                attributes: 0,
                size: id,
                modified: 1_700_000_000,
            });
            names.push_str(&name);
        }
        let mut index = Index::from_parts(
            entries,
            names,
            vec![r"C:\grams\left".into(), r"D:\grams\right".into()],
            IndexStats {
                files: 50_017,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(index.name_order_stats().gram_capacity_bytes, 0);
        let before = index.estimated_bytes();
        let capacity = index.name_gram_snapshot().unwrap().capacity_bytes();
        assert_eq!(index.estimated_bytes() - before, capacity);
        let stable_id = index
            .entries
            .iter()
            .enumerate()
            .find(|(id, _)| index.name(*id) == "alpha-config-00063.txt")
            .unwrap()
            .0;
        let name_bytes = index.names.len();
        index.entries[stable_id].size += 123;
        index.entries[stable_id].modified += 60;
        index.entries[stable_id].attributes ^= 0x20;
        index
            .directories
            .replace(0, r"C:\grams\renamed-parent")
            .unwrap();
        index.mark_parent_name_order_dirty(0);
        assert!(index.name_grams.get().is_some_and(Option::is_some));
        assert_eq!(index.name_order_stats().gram_capacity_bytes, capacity);
        assert_eq!(index.names.len(), name_bytes);
        index
            .update_entry_name(stable_id, "zulu-entirely-different.PDF")
            .unwrap();
        assert_eq!(index.name(stable_id), "zulu-entirely-different.PDF");
        index.invalidate_entry(7);
        index
            .append_delta("new-append-config.txt", 0, 0, 987, 1_700_000_500)
            .unwrap();
        index
            .append_delta("新增〇文件.txt", 1, 0, 11, 1_700_000_500)
            .unwrap();
        assert_eq!(index.name_order_stats().gram_len, index.entries.len());
        // Two-byte names now carry real signatures. Rename and append must
        // update their stable slots, rather than retaining a trigram-empty row.
        index.update_entry_name(stable_id, "CC").unwrap();
        index.append_delta("if", 0, 0, 2, 1_700_000_600).unwrap();
        index.append_delta("iiii", 1, 0, 4, 1_700_000_600).unwrap();
        let verify = |index: &Index| {
            for text in [
                "config",
                "entirely",
                "new-append",
                "if",
                "IF",
                "cc",
                "ii",
                "中文",
                "不存在",
            ] {
                for limit in [0, 1, 1000, usize::MAX] {
                    let options = crate::query::SearchOptions::default();
                    let actual = crate::query::search(index, text, &options, limit).unwrap();
                    let expected =
                        crate::query::search_reference(index, text, &options, limit).unwrap();
                    assert_eq!(actual.total, expected.total, "{text}/{limit}");
                    assert_eq!(actual.ids, expected.ids, "{text}/{limit}");
                }
            }
        };
        verify(&index);
        index.compact();
        assert!(index.name_grams.get().is_none());
        verify(&index);
        assert!(index.name_grams.get().is_some());
        let fixture = Fixture::new();
        let db = fixture.0.join("gram-lifecycle.db");
        index.save(&db).unwrap();
        let mut loaded = Index::load(&db).unwrap();
        assert_eq!(loaded.name_order_stats().gram_capacity_bytes, 0);
        verify(&loaded);
        let other_name = "new-append-other.txt";
        let other = Index::from_parts(
            vec![Entry {
                name_start: 0,
                name_len: other_name.len() as u16,
                parent: 0,
                attributes: 0,
                size: 5,
                modified: 1_700_000_000,
            }],
            other_name.into(),
            vec![r"E:\other".into()],
            IndexStats {
                files: 1,
                ..Default::default()
            },
        )
        .unwrap();
        loaded.merge(other).unwrap();
        assert!(loaded.name_grams.get().is_none());
        verify(&loaded);
        // Allocation/budget rejection leaves the original full scan usable.
        loaded.name_grams.take();
        loaded.name_grams.set(None).unwrap();
        verify(&loaded);
    }

    #[test]
    fn name_prefix_cache_updates_in_place_and_reserves_bounded_append_capacity() {
        prepare_path_keys().unwrap();
        let mut index = Index::empty();
        index.directories.push(r"C:\prefix-test").unwrap();
        for id in 0..60_000u64 {
            index
                .push(&format!("name-{id:06}.txt"), 0, 0, id, id)
                .unwrap();
        }
        index.sort_for_incremental();
        assert!(index.name_prefixes.get().is_none());
        let before = index.estimated_bytes();
        let pointer = index.name_prefix_keys().unwrap().as_ptr();
        assert_eq!(index.estimated_bytes() - before, 60_000 * 8);
        assert_eq!(index.name_order_stats().prefix_len, 60_000);
        assert_eq!(index.name_order_stats().prefix_capacity_bytes, 60_000 * 8);
        index.entries[10].size += 1;
        index.entries[10].modified += 1;
        index.invalidate_entry(20);
        index.update_entry_name(30, "İ-改名.txt").unwrap();
        index
            .directories
            .replace(0, r"C:\prefix-test-moved")
            .unwrap();
        index.mark_parent_name_order_dirty(0);
        assert_eq!(index.name_prefix_keys().unwrap().as_ptr(), pointer);
        assert_eq!(
            index.name_prefix_keys().unwrap()[30],
            crate::query::name_prefix_key("İ-改名.txt", 0)
        );
        let capacity = index
            .name_prefixes
            .get()
            .unwrap()
            .as_ref()
            .unwrap()
            .capacity();
        index.append_delta("newly-added.txt", 0, 0, 3, 4).unwrap();
        let keys = index.name_prefixes.get().unwrap().as_ref().unwrap();
        assert_eq!(keys.len(), index.entries.len());
        assert!(keys.capacity() - capacity <= 256 * 1024 / 8);
        assert_eq!(
            keys.last().copied(),
            Some(crate::query::name_prefix_key("newly-added.txt", 0))
        );
        let check = |index: &Index| {
            for limit in [1000, usize::MAX] {
                let options = crate::query::SearchOptions::default();
                let expected = crate::query::search_reference(index, "", &options, limit).unwrap();
                let actual = crate::query::search(index, "", &options, limit).unwrap();
                assert_eq!(actual.total, expected.total);
                assert_eq!(actual.ids, expected.ids);
            }
        };
        check(&index);
        index.compact();
        assert!(index.name_prefixes.get().is_none());
        check(&index);
        let mut other = Index::empty();
        other.directories.push(r"D:\other").unwrap();
        other.push("000-merged.txt", 0, 0, 0, 0).unwrap();
        index.merge(other).unwrap();
        assert!(index.name_prefixes.get().is_none());
        check(&index);
    }

    #[test]
    fn unavailable_name_prefix_cache_falls_back_without_changing_results() {
        prepare_path_keys().unwrap();
        let mut index = Index::empty();
        index.directories.push(r"C:\prefix-fallback").unwrap();
        for id in 0..50_013u64 {
            index
                .push(&format!("名字-{id:06}.txt"), 0, 0, id, id)
                .unwrap();
        }
        index.sort_for_incremental();
        // Simulate a failed optional allocation: the query stays operational
        // and name changes do not turn the failed cache into a partial vector.
        index.name_prefixes.set(None).unwrap();
        index.update_entry_name(100, "A-renamed.txt").unwrap();
        index.append_delta("Z-added.txt", 0, 0, 1, 1).unwrap();
        for limit in [0, 1000, usize::MAX] {
            let options = crate::query::SearchOptions::default();
            let expected = crate::query::search_reference(&index, "", &options, limit).unwrap();
            let actual = crate::query::search(&index, "", &options, limit).unwrap();
            assert_eq!(actual.total, expected.total);
            assert_eq!(actual.ids, expected.ids);
        }
        assert!(index.name_prefix_keys().is_none());
        assert_eq!(index.name_order_stats().prefix_capacity_bytes, 0);
    }

    #[test]
    fn parallel_warm_cache_preserves_dirty_rename_delete_append_and_parent_ties() {
        prepare_path_keys().unwrap();
        let mut index = Index::empty();
        index.directories = DirectoryPool::from_strings(vec![
            r"C:\root\Alpha".to_owned(),
            r"C:\root\Beta".to_owned(),
        ])
        .unwrap();
        for id in 0..60_000u64 {
            index
                .push(
                    &format!("same-{:05}.txt", id / 2),
                    (id % 2) as u32,
                    0,
                    id,
                    id,
                )
                .unwrap();
        }
        index.sort_for_incremental();
        let options = crate::query::SearchOptions::default();
        let check = |index: &Index| {
            for text in ["", "same|中文", "size:>40000"] {
                for limit in [1000, usize::MAX] {
                    let expected =
                        crate::query::search_reference(index, text, &options, limit).unwrap();
                    let actual = crate::query::search(index, text, &options, limit).unwrap();
                    assert_eq!(actual.total, expected.total);
                    assert_eq!(actual.ids, expected.ids);
                }
            }
        };
        // The first unbounded request really builds the parallel Name order.
        crate::query::search(&index, "", &options, usize::MAX).unwrap();
        assert_eq!(index.name_order_stats().builds, 1);
        index.update_entry_name(123, "中文-new.txt").unwrap();
        index.invalidate_entry(456);
        index.append_delta("000-added.txt", 1, 0, 7, 7).unwrap();
        assert_eq!(index.name_order_stats().dirty_len, 2);
        check(&index);
        assert_eq!(index.name_order_stats().merges, 0);
        index.directories.replace(1, r"C:\root\000-moved").unwrap();
        index.mark_parent_name_order_dirty(1);
        check(&index);
        assert_eq!(index.name_order_stats().merges, 1);
        assert_eq!(index.name_order_stats().dirty_len, 0);
        assert_eq!(index.name(123), "中文-new.txt");
        assert_ne!(index.entries[456].attributes & ATTR_DELETED, 0);
    }

    #[test]
    fn name_cache_tracks_real_refresh_but_metadata_only_keeps_base() {
        let fixture = Fixture::new();
        let file = fixture.0.join("A.txt");
        fs::write(&file, b"a").unwrap();
        fs::write(fixture.0.join("Z.txt"), b"z").unwrap();
        let time = fs::metadata(&file).unwrap().modified().unwrap();
        let options = fixture.options();
        let mut index = scan(&options);
        let base = Arc::clone(&index.name_order_snapshot().unwrap().base);
        fs::write(&file, b"metadata-only").unwrap();
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(time))
            .unwrap();
        index.refresh_paths(&[file], &options).unwrap();
        assert_eq!(index.name_order_stats().dirty_len, 0);
        assert!(Arc::ptr_eq(
            &base,
            &index.name_order_snapshot().unwrap().base
        ));
        fs::rename(fixture.0.join("A.txt"), fixture.0.join("ZZ.txt")).unwrap();
        index
            .refresh_paths(
                &[fixture.0.join("A.txt"), fixture.0.join("ZZ.txt")],
                &options,
            )
            .unwrap();
        assert_eq!(index.stats.files, 2);
        assert_eq!(index.name_order_stats().dirty_len, 1);
        fs::write(fixture.0.join("overflow.txt"), b"new").unwrap();
        index
            .refresh_paths(std::slice::from_ref(&fixture.0), &options)
            .unwrap();
        assert_eq!(index.stats.files, 3);
        assert!(index.name_order_stats().dirty_len >= 3);
        let snapshot = index.name_order_snapshot().unwrap();
        assert!(snapshot.dirty_ids.iter().all(|id| snapshot.is_dirty(*id)));
    }

    #[test]
    fn typed_parent_metadata_keeps_warm_cache_ids_and_does_not_cover_children() {
        use crate::watch::{Change, ChangeKind};
        let fixture = Fixture::new();
        let directory = fixture.0.join("parent");
        fs::create_dir(&directory).unwrap();
        let child = directory.join("child.txt");
        fs::write(&child, b"old").unwrap();
        let child_time = fs::metadata(&child).unwrap().modified().unwrap();
        let directory_time = fs::metadata(&directory).unwrap().modified().unwrap();
        let options = fixture.options();
        let mut index = scan(&options);
        let child_id = index
            .entries
            .iter()
            .enumerate()
            .find(|(id, _)| index.name(*id) == "child.txt")
            .unwrap()
            .0;
        let directory_id = index
            .entries
            .iter()
            .enumerate()
            .find(|(id, _)| index.name(*id) == "parent")
            .unwrap()
            .0;
        let (entry_len, name_len) = (index.entries.len(), index.names.len());
        let base = Arc::clone(&index.name_order_snapshot().unwrap().base);
        index
            .refresh_changes(
                &[Change {
                    path: directory.clone(),
                    kind: ChangeKind::Modified,
                }],
                &options,
            )
            .unwrap();
        assert_eq!(
            (index.entries.len(), index.names.len()),
            (entry_len, name_len)
        );
        assert_eq!(index.name_order_stats().dirty_len, 0);
        assert!(Arc::ptr_eq(
            &base,
            &index.name_order_snapshot().unwrap().base
        ));
        assert_eq!(index.entries[child_id].attributes & ATTR_DELETED, 0);
        assert_eq!(index.name(directory_id), "parent");
        fs::write(&child, b"updated").unwrap();
        let added = directory.join("added.txt");
        fs::write(&added, b"new").unwrap();
        File::options()
            .write(true)
            .open(&child)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(child_time))
            .unwrap();
        index
            .refresh_changes(
                &[
                    Change {
                        path: directory.clone(),
                        kind: ChangeKind::Modified,
                    },
                    Change {
                        path: child,
                        kind: ChangeKind::Modified,
                    },
                    Change {
                        path: added,
                        kind: ChangeKind::Namespace,
                    },
                ],
                &options,
            )
            .unwrap();
        assert_eq!(index.entries[child_id].size, 7);
        assert_eq!(index.entries[child_id].attributes & ATTR_DELETED, 0);
        assert_eq!(index.stats.files, 2);
        assert_eq!(index.entries.len(), entry_len + 1);
        assert_eq!(index.names.len(), name_len + "added.txt".len());
        let directory_date_changed = fs::metadata(&directory)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            != directory_time
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
        assert_eq!(
            index.name_order_stats().dirty_len,
            1 + usize::from(directory_date_changed)
        );
        // A stronger namespace event on this same parent must still scan it.
        fs::write(directory.join("unreported.txt"), b"extra").unwrap();
        let upgraded = crate::watch::coalesce_changes([
            Change {
                path: directory.clone(),
                kind: ChangeKind::Modified,
            },
            Change {
                path: directory.clone(),
                kind: ChangeKind::Namespace,
            },
        ]);
        index.refresh_changes(&upgraded, &options).unwrap();
        assert_eq!(index.stats.files, 3);
        assert_ne!(index.entries[child_id].attributes & ATTR_DELETED, 0);
        // Public refresh_paths retains the explicit conservative rescan contract.
        fs::write(directory.join("explicit.txt"), b"explicit").unwrap();
        index.refresh_paths(&[directory], &options).unwrap();
        assert_eq!(index.stats.files, 4);
    }

    #[test]
    fn typed_file_impact_tracks_changes_and_ignores_unchanged_rows() {
        use crate::watch::{Change, ChangeKind};
        let fixture = Fixture::new();
        let left = fixture.0.join("left");
        let right = fixture.0.join("right");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        let source = left.join("file.txt");
        let target = right.join("renamed.txt");
        let excluded = fixture.0.join("excluded.txt");
        fs::write(&source, b"old").unwrap();
        let mut options = fixture.options();
        options.excluded.push(excluded.clone());
        let mut index = scan(&options);
        index.prepare_directory_lookup().unwrap();
        let left_id = index.directory_id(&display_path(&left).unwrap()).unwrap();
        let right_id = index.directory_id(&display_path(&right).unwrap()).unwrap();
        let mut both_parents = vec![left_id, right_id];
        both_parents.sort_unstable();
        let modified = |path: &Path| Change {
            path: path.to_owned(),
            kind: ChangeKind::Modified,
        };
        let namespace = |path: &Path| Change {
            path: path.to_owned(),
            kind: ChangeKind::Namespace,
        };
        fs::write(&excluded, b"ignored").unwrap();
        assert_eq!(
            index
                .refresh_changes_with_impact(&[modified(&source), namespace(&excluded)], &options)
                .unwrap(),
            ChangeImpact::Parents(vec![])
        );
        fs::write(&source, b"size changed").unwrap();
        assert_eq!(
            index
                .refresh_changes_with_impact(&[modified(&source)], &options)
                .unwrap(),
            ChangeImpact::Parents(vec![left_id])
        );
        fs::rename(&source, &target).unwrap();
        assert_eq!(
            index
                .refresh_changes_with_impact(&[namespace(&source), namespace(&target)], &options)
                .unwrap(),
            ChangeImpact::Parents(both_parents)
        );
        assert!(index.find_entry(left_id, "file.txt").is_none());
        assert!(index.find_entry(right_id, "renamed.txt").is_some());
        assert_eq!(index.stats.files, 1);
        let root_id = index
            .directory_id(&display_path(&fixture.0).unwrap())
            .unwrap();
        let mut subtree_parents = vec![root_id, right_id];
        subtree_parents.sort_unstable();
        assert_eq!(
            index
                .refresh_changes_with_impact(&[namespace(&right)], &options)
                .unwrap(),
            ChangeImpact::Parents(subtree_parents)
        );
        assert_eq!(
            index
                .refresh_changes_with_impact(
                    &[Change {
                        path: fixture.0.clone(),
                        kind: ChangeKind::Rescan,
                    }],
                    &options,
                )
                .unwrap(),
            ChangeImpact::Unknown
        );
    }

    #[test]
    fn typed_directory_reparse_semantics_change_keeps_conservative_rescan() {
        use crate::watch::{Change, ChangeKind};
        let fixture = Fixture::new();
        let directory = fixture.0.join("linked");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("new-child.txt"), b"child").unwrap();
        // Valid previous-index state for a reparse directory that was not
        // traversed, now replaced by a normal directory at this same name.
        let mut index = Index::from_parts(
            vec![Entry {
                name_start: 0,
                name_len: 6,
                parent: 0,
                attributes: ATTR_DIRECTORY | ATTR_REPARSE_POINT,
                size: 0,
                modified: 0,
            }],
            "linked".to_owned(),
            vec![absolute_display_path(&fixture.0).unwrap()],
            IndexStats {
                folders: 1,
                ..Default::default()
            },
        )
        .unwrap();
        index
            .refresh_changes(
                &[Change {
                    path: directory,
                    kind: ChangeKind::Modified,
                }],
                &fixture.options(),
            )
            .unwrap();
        assert_eq!((index.stats.files, index.stats.folders), (1, 1));
        assert_eq!(index.entries[0].attributes & ATTR_REPARSE_POINT, 0);
        assert!(
            index
                .entries
                .iter()
                .enumerate()
                .any(|(id, item)| item.attributes & ATTR_DELETED == 0
                    && index.name(id) == "new-child.txt")
        );
    }

    #[test]
    fn initial_scan_keeps_standard_growth_but_large_incremental_append_is_bounded() {
        let mut initial = Index::empty();
        let (mut standard_entries, mut standard_names, mut standard_directories) =
            (Vec::new(), String::new(), Vec::new());
        for number in 0..80 {
            let directory = format!("directory-{number}");
            let parent = initial
                .add_directory(directory.clone(), &mut ChangeImpact::Unknown)
                .unwrap();
            standard_directories.push(directory);
            let name = format!("name-{number}.txt");
            initial.push(&name, parent, 0, 0, 0).unwrap();
            standard_entries.push(Entry {
                name_start: standard_names.len() as u32,
                name_len: name.len() as u16,
                parent,
                attributes: 0,
                size: 0,
                modified: 0,
            });
            standard_names.push_str(&name);
        }
        assert_eq!(initial.entries.capacity(), standard_entries.capacity());
        assert_eq!(initial.names.capacity(), standard_names.capacity());
        assert_eq!(initial.directories.to_vec(), standard_directories);
        assert!(
            initial.directories.stats().span_capacity_bytes
                <= standard_directories.capacity() * std::mem::size_of::<String>()
        );

        let fixture = Fixture::new();
        let count = 700_000usize;
        let mut names = String::new();
        let mut entries = Vec::with_capacity(count);
        for number in 0..count {
            let name = format!("entry-{number:08}-unchanged-payload.txt");
            entries.push(Entry {
                name_start: names.len() as u32,
                name_len: name.len() as u16,
                parent: 0,
                attributes: 0,
                size: 1,
                modified: 0,
            });
            names.push_str(&name);
        }
        let mut index = Index::from_parts(
            entries,
            names,
            vec![absolute_display_path(&fixture.0).unwrap()],
            IndexStats {
                files: count as u64,
                ..Default::default()
            },
        )
        .unwrap();
        // Exercise the real loader's finite first allocation, not merely a
        // synthetic capacity calculation. The fixture is temporary; no large
        // collection of filesystem entries is created.
        let original_count = count;
        let database = fixture.0.join("headroom-boundary.db");
        index.save(&database).unwrap();
        index = Index::load(&database).unwrap();
        let entry_pointer = index.entries.as_ptr();
        let name_pointer = index.names.as_ptr();
        let entry_capacity = index.entries.capacity();
        let name_capacity = index.names.capacity();
        assert!(entry_capacity >= original_count + 8_192);
        assert!(name_capacity - index.names.len() >= 128 * 1024);
        for number in 0..8_192 {
            index
                .push(&format!("h-{number:04x}"), 0, 0, number, 7)
                .unwrap();
        }
        assert_eq!(index.entries.as_ptr(), entry_pointer);
        assert_eq!(index.entries.capacity(), entry_capacity);
        assert_eq!(index.names.as_ptr(), name_pointer);
        assert_eq!(index.names.capacity(), name_capacity);

        // Honor any allocator-granted excess before crossing the actual
        // entry boundary. Later growth retains its existing 4 MiB ceiling.
        while index.entries.len() < index.entries.capacity() {
            let name = format!("tail-{}", index.entries.len());
            index.push(&name, 0, 0, 3, 4).unwrap();
        }
        let full_capacity = index.entries.capacity();
        index.push("entry-boundary.txt", 0, 0, 5, 6).unwrap();
        assert!(index.entries.capacity() > full_capacity);
        assert!(
            (index.entries.capacity() - full_capacity) * std::mem::size_of::<Entry>()
                <= 4 * 1024 * 1024
        );
        for id in 0..original_count {
            assert_eq!(
                index.name(id),
                format!("entry-{id:08}-unchanged-payload.txt")
            );
            let entry = &index.entries[id];
            assert_eq!(
                (entry.parent, entry.attributes, entry.size, entry.modified),
                (0, 0, 1, 0)
            );
        }
        assert_eq!(index.stats.files, index.entries.len() as u64);
        let count = index.entries.len();

        index.entries.shrink_to_fit();
        index.names.shrink_to_fit();
        index.directories.shrink_to_fit();
        let first_name = index.name(0).to_owned();
        let last_name = index.name(count - 1).to_owned();
        let before = index.estimated_bytes();
        let added = fixture.0.join("just-one.txt");
        fs::write(&added, b"a").unwrap();
        index
            .refresh_paths(std::slice::from_ref(&added), &fixture.options())
            .unwrap();
        assert_eq!(index.entries.len(), count + 1);
        assert_eq!(index.stats.files, count as u64 + 1);
        assert!(index.estimated_bytes() - before <= 6 * 1024 * 1024);
        assert_eq!(index.name(0), first_name);
        assert_eq!(index.name(count - 1), last_name);
        let capacity = index.estimated_bytes();
        fs::write(&added, b"metadata-update").unwrap();
        index.refresh_paths(&[added], &fixture.options()).unwrap();
        assert_eq!(index.estimated_bytes(), capacity);
    }

    #[test]
    fn incremental_directory_headers_do_not_double_after_exact_load() {
        let fixture = Fixture::new();
        let mut names = String::new();
        let mut entries = Vec::new();
        let mut directories = vec![absolute_display_path(&fixture.0).unwrap()];
        for number in 0..5000 {
            let name = format!("old-{number:06}.txt");
            entries.push(Entry {
                name_start: names.len() as u32,
                name_len: name.len() as u16,
                parent: 0,
                attributes: 0,
                size: 0,
                modified: 0,
            });
            names.push_str(&name);
            directories.push(
                fixture
                    .0
                    .join(format!("catalog-{number}"))
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        let mut index = Index::from_parts(
            entries,
            names,
            directories,
            IndexStats {
                files: 5000,
                ..Default::default()
            },
        )
        .unwrap();
        index.directories.shrink_to_fit();
        let previous_capacity = index.directories.capacity();
        let added = fixture.0.join("new-directory");
        fs::create_dir(&added).unwrap();
        index.refresh_paths(&[added], &fixture.options()).unwrap();
        assert_eq!(index.directories.len(), 5002);
        assert_eq!(index.stats.folders, 1);
        assert!(index.directories.capacity() <= previous_capacity + previous_capacity / 4 + 64);
    }

    #[test]
    fn missing_root_is_reported_without_hiding_valid_root() {
        let fixture = Fixture::new();
        let mut options = fixture.options();
        options.roots.push(fixture.0.join("missing"));
        let index = scan(&options);
        assert_eq!(index.stats.errors, 1);
        assert_eq!(index.stats.files, 0);
        assert_eq!(index.diagnostics().len(), 1);
        assert_eq!(index.diagnostics()[0].phase, "root-open");
        assert_eq!(index.diagnostics()[0].path, fixture.0.join("missing"));
    }

    #[test]
    fn incremental_file_update_rename_delete_and_stable_ids() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("stable.txt"), b"stable").unwrap();
        fs::write(fixture.0.join("old.txt"), b"old").unwrap();
        let options = fixture.options();
        let mut index = scan(&options);
        let stable_id = (0..index.entries.len())
            .find(|&id| index.name(id) == "stable.txt")
            .unwrap();
        let old_path = fixture.0.join("old.txt");
        let new_path = fixture.0.join("新名.txt");
        fs::rename(&old_path, &new_path).unwrap();
        fs::write(fixture.0.join("stable.txt"), b"updated-longer").unwrap();
        index
            .refresh_paths(
                &[old_path, new_path.clone(), fixture.0.join("stable.txt")],
                &options,
            )
            .unwrap();
        assert_eq!(index.stats.files, 2);
        assert_eq!(index.name(stable_id), "stable.txt");
        assert_eq!(index.entries[stable_id].size, 14);
        let renamed_id = (0..index.entries.len())
            .find(|&id| {
                index.name(id) == "新名.txt" && index.entries[id].attributes & ATTR_DELETED == 0
            })
            .unwrap();
        fs::remove_file(&new_path).unwrap();
        index.refresh_paths(&[new_path], &options).unwrap();
        assert_eq!(index.stats.files, 1);
        assert_eq!(index.stats.errors, 0);
        assert!(index.diagnostics().is_empty());
        assert_ne!(index.entries[renamed_id].attributes & ATTR_DELETED, 0);
        let database = fixture.0.join("delta.db");
        index.save(&database).unwrap();
        assert_eq!(Index::load(&database).unwrap().stats.files, 1);
    }

    #[test]
    fn deleted_subtree_does_not_invalidate_a_prefix_sibling() {
        let fixture = Fixture::new();
        let removed = fixture.0.join("前缀");
        let retained = fixture.0.join("前缀保留");
        for path in [&removed, &retained] {
            fs::create_dir_all(path.join("nested")).unwrap();
            fs::write(path.join("nested/data.txt"), b"x").unwrap();
        }
        let options = fixture.options();
        let mut index = scan(&options);
        fs::remove_dir_all(&removed).unwrap();
        index.refresh_paths(&[removed], &options).unwrap();
        assert_eq!((index.stats.files, index.stats.folders), (1, 2));
        let live_file = index
            .entries
            .iter()
            .enumerate()
            .find(|(_, entry)| entry.attributes & ATTR_DELETED == 0 && !entry.is_dir())
            .unwrap();
        assert_eq!(
            index.full_path(live_file.0),
            retained.join("nested/data.txt")
        );
    }

    #[test]
    fn incremental_directory_tree_and_overflow_root_rescan() {
        let fixture = Fixture::new();
        let options = fixture.options();
        let mut index = scan(&options);
        let old = fixture.0.join("old");
        let new = fixture.0.join("中文目录");
        fs::create_dir_all(old.join("nested")).unwrap();
        fs::write(old.join("nested/a.txt"), b"a").unwrap();
        index
            .refresh_paths(&[old.clone(), old.join("nested/a.txt")], &options)
            .unwrap();
        assert_eq!((index.stats.files, index.stats.folders), (1, 2));
        fs::rename(&old, &new).unwrap();
        index.refresh_paths(&[old, new.clone()], &options).unwrap();
        assert_eq!((index.stats.files, index.stats.folders), (1, 2));
        assert!(
            (0..index.entries.len())
                .filter(|&id| index.entries[id].attributes & ATTR_DELETED == 0)
                .all(|id| !index.full_path(id).to_string_lossy().contains("old"))
        );
        fs::write(fixture.0.join("missed.txt"), b"m").unwrap();
        index
            .refresh_paths(std::slice::from_ref(&fixture.0), &options)
            .unwrap();
        assert_eq!((index.stats.files, index.stats.folders), (2, 2));
        fs::remove_dir_all(&new).unwrap();
        index.refresh_paths(&[new], &options).unwrap();
        assert_eq!((index.stats.files, index.stats.folders), (1, 0));
    }

    #[test]
    fn scan_supports_paths_longer_than_260_characters() {
        let fixture = Fixture::new();
        let mut directory = fixture.0.clone();
        for _ in 0..8 {
            directory.push("long-directory-name-中文-12345");
        }
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("long-file.txt"), b"long").unwrap();
        let index = scan(&fixture.options());
        assert_eq!(index.stats.files, 1);
        assert_eq!(index.stats.errors, 0);
        let id = (0..index.entries.len())
            .find(|&id| index.name(id) == "long-file.txt")
            .unwrap();
        assert!(index.full_path(id).as_os_str().len() > 260);
        assert_eq!(index.entries[id].size, 4);
    }

    #[test]
    fn invalid_type_statistics_never_replace_last_valid_database() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("a.txt"), b"a").unwrap();
        let mut index = scan(&fixture.options());
        let database = fixture.0.join("index.db");
        index.save(&database).unwrap();
        let before = fs::read(&database).unwrap();
        index.entries[0].attributes |= ATTR_DELETED;
        assert!(index.save(&database).is_err());
        assert_eq!(fs::read(&database).unwrap(), before);
        assert_eq!(Index::load(&database).unwrap().stats.files, 1);
    }

    #[cfg(windows)]
    #[test]
    fn case_only_rename_reads_actual_name_preserves_id_and_search_case() {
        let fixture = Fixture::new();
        let old = fixture.0.join("alpha.txt");
        let new = fixture.0.join("ALPHA.txt");
        fs::write(&old, b"alpha").unwrap();
        fs::write(fixture.0.join("zebra.txt"), b"z").unwrap();
        let options = fixture.options();
        let mut index = scan(&options);
        let old_id = (0..index.entries.len())
            .find(|&id| index.name(id) == "alpha.txt")
            .unwrap();
        fs::rename(&old, &new).unwrap();
        index.refresh_paths(&[old.clone(), new], &options).unwrap();
        assert_eq!(index.name(old_id), "ALPHA.txt");
        assert_eq!(index.entries[old_id].attributes & ATTR_DELETED, 0);
        let search = crate::query::SearchOptions {
            case_sensitive: true,
            ..Default::default()
        };
        assert_eq!(
            crate::query::search(&index, "ALPHA", &search, 100)
                .unwrap()
                .total,
            1
        );
        assert_eq!(
            crate::query::search(&index, "alpha", &search, 100)
                .unwrap()
                .total,
            0
        );
        fs::write(fixture.0.join("zebra.txt"), b"updated").unwrap();
        index
            .refresh_paths(&[fixture.0.join("zebra.txt"), old], &options)
            .unwrap();
        assert_eq!(index.stats.files, 2);
        assert_eq!(index.name(old_id), "ALPHA.txt");
        let database = fixture.0.join("renamed.db");
        index.save(&database).unwrap();
        let loaded = Index::load(&database).unwrap();
        assert_eq!(
            crate::query::search(&loaded, "ALPHA", &search, 100)
                .unwrap()
                .total,
            1
        );
    }

    #[cfg(windows)]
    #[test]
    fn directory_case_only_rename_updates_shared_descendant_paths() {
        use crate::watch::{Change, ChangeKind};
        let fixture = Fixture::new();
        let old = fixture.0.join("case-folder");
        let new = fixture.0.join("CASE-FOLDER");
        fs::create_dir_all(old.join("nested")).unwrap();
        fs::write(old.join("nested/child.txt"), b"child").unwrap();
        let options = fixture.options();
        let mut index = scan(&options);
        let old_id = (0..index.entries.len())
            .find(|&id| index.name(id) == "case-folder")
            .unwrap();
        fs::rename(&old, &new).unwrap();
        assert_eq!(
            index
                .refresh_changes_with_impact(
                    &[old, new.clone()].map(|path| Change {
                        path,
                        kind: ChangeKind::Namespace,
                    }),
                    &options,
                )
                .unwrap(),
            ChangeImpact::Unknown
        );
        assert_eq!(index.name(old_id), "CASE-FOLDER");
        let child = (0..index.entries.len())
            .find(|&id| {
                index.name(id) == "child.txt" && index.entries[id].attributes & ATTR_DELETED == 0
            })
            .unwrap();
        assert_eq!(index.full_path(child), new.join("nested/child.txt"));
        assert_eq!((index.stats.files, index.stats.folders), (1, 2));
    }

    #[cfg(windows)]
    #[test]
    fn notified_hard_link_refreshes_all_included_aliases_without_full_scan() {
        use crate::watch::{Change, ChangeKind};
        let fixture = Fixture::new();
        let outside = Fixture::new();
        let first = fixture.0.join("first.txt");
        let second = fixture.0.join("links/第二个别名.txt");
        let excluded = fixture.0.join("excluded.txt");
        fs::create_dir(fixture.0.join("links")).unwrap();
        fs::write(&first, b"old").unwrap();
        fs::hard_link(&first, &second).unwrap();
        fs::hard_link(&first, &excluded).unwrap();
        fs::hard_link(&first, outside.0.join("outside.txt")).unwrap();
        let mut options = fixture.options();
        options.excluded.push(excluded);
        let mut index = scan(&options);
        let first_id = (0..index.entries.len())
            .find(|&id| index.name(id) == "first.txt")
            .unwrap();
        let second_id = (0..index.entries.len())
            .find(|&id| index.name(id) == "第二个别名.txt")
            .unwrap();
        fs::write(&first, vec![42; 8192]).unwrap();
        File::options()
            .write(true)
            .open(&first)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_770_000_000))
            .unwrap();
        let mut parents = vec![
            index.entries[first_id].parent,
            index.entries[second_id].parent,
        ];
        parents.sort_unstable();
        assert_eq!(
            index
                .refresh_changes_with_impact(
                    &[Change {
                        path: first,
                        kind: ChangeKind::Modified,
                    }],
                    &options,
                )
                .unwrap(),
            ChangeImpact::Parents(parents)
        );
        assert_eq!(index.entries[first_id].size, 8192);
        assert_eq!(index.entries[second_id].size, 8192);
        assert_eq!(index.entries[first_id].modified, 1_770_000_000);
        assert_eq!(index.entries[second_id].modified, 1_770_000_000);
        assert_eq!(
            (index.stats.files, index.stats.folders, index.stats.errors),
            (2, 1, 0)
        );
        assert!(
            index
                .entries
                .iter()
                .all(|entry| entry.attributes & ATTR_DELETED == 0)
        );
        assert!(
            (0..index.entries.len())
                .all(|id| !index.name(id).contains("excluded")
                    && !index.name(id).contains("outside"))
        );
        fs::write(&second, b"reverse").unwrap();
        index.refresh_paths(&[second], &options).unwrap();
        assert_eq!(index.entries[first_id].size, 7);
        assert_eq!(index.entries[second_id].size, 7);
        assert_eq!(index.stats.files, 2);
    }

    #[test]
    fn compact_entry_round_trips_large_size_through_the_wire_format() {
        let directory = tempfile::tempdir().unwrap();
        let mut index = Index::empty();
        let parent = index
            .add_directory(r"C:\big".to_owned(), &mut ChangeImpact::Unknown)
            .unwrap();
        let big_size = u64::from(u32::MAX) + 12_345;
        index
            .push("zzz-big.bin", parent, 0, big_size, 1_700_000_123)
            .unwrap();
        index
            .push("aaa-small.txt", parent, 0, 123, 1_700_000_124)
            .unwrap();
        index.sort_for_incremental();
        let big_id = index
            .entries
            .iter()
            .position(|entry| entry.size == BIG_SIZE_SENTINEL)
            .unwrap();
        assert_eq!(big_id, 1, "the big row sorts after aaa-small.txt");
        assert_eq!(index.entry_size(big_id), big_size);
        assert_eq!(index.entries[0].size, 123);
        assert_eq!(index.entries[big_id].modified, 1_700_000_123);

        let path = directory.path().join("index.db");
        index.save(&path).unwrap();
        let loaded = Index::load(&path).unwrap();
        assert_eq!(loaded.entry_size(big_id), big_size);
        assert_eq!(loaded.entry_size(0), 123);
        assert_eq!(loaded.entries[big_id].modified, 1_700_000_123);
        assert_eq!(loaded.entries[big_id].size, BIG_SIZE_SENTINEL);

        let options = crate::query::SearchOptions::default();
        let result = crate::query::search(&loaded, "size:>4gb", &options, 10).unwrap();
        assert_eq!(result.total, 1);
        assert_eq!(result.ids.as_slice(), &[big_id as u32]);
    }

    #[test]
    fn compact_remaps_large_sizes_and_drops_deleted_tombstones() {
        let directory = tempfile::tempdir().unwrap();
        let mut index = Index::empty();
        let parent = index
            .add_directory(r"C:\compact".to_owned(), &mut ChangeImpact::Unknown)
            .unwrap();
        let big_a = u64::from(u32::MAX) + 101;
        let big_deleted = u64::from(u32::MAX) + 202;
        let big_b = u64::from(u32::MAX) + 303;
        index
            .push("aaa-small.txt", parent, 0, 11, 1_700_000_001)
            .unwrap();
        index
            .push("bbb-bigA.bin", parent, 0, big_a, 1_700_000_002)
            .unwrap();
        index
            .push("ccc-small.txt", parent, 0, 13, 1_700_000_003)
            .unwrap();
        index
            .push("ddd-deleted-big.bin", parent, 0, big_deleted, 1_700_000_004)
            .unwrap();
        index
            .push("eee-bigB.bin", parent, 0, big_b, 1_700_000_005)
            .unwrap();
        index.entries[3].attributes |= ATTR_DELETED;
        index.incremental.deleted_count = 1;
        index.stats.files = 4;

        index.compact();

        assert_eq!(index.entries.len(), 4);
        assert!(
            (0..index.entries.len()).all(|id| index.entries[id].attributes & ATTR_DELETED == 0)
        );
        let sizes: Vec<(String, u64)> = (0..index.entries.len())
            .map(|id| (index.name(id).to_owned(), index.entry_size(id)))
            .collect();
        assert_eq!(
            sizes,
            vec![
                ("aaa-small.txt".to_owned(), 11),
                ("bbb-bigA.bin".to_owned(), big_a),
                ("ccc-small.txt".to_owned(), 13),
                ("eee-bigB.bin".to_owned(), big_b),
            ]
        );
        assert_eq!(index.entries[1].size, BIG_SIZE_SENTINEL);
        assert_eq!(index.entries[3].size, BIG_SIZE_SENTINEL);

        let path = directory.path().join("compact.db");
        index.save(&path).unwrap();
        let loaded = Index::load(&path).unwrap();
        assert_eq!(loaded.entry_size(1), big_a);
        assert_eq!(loaded.entry_size(3), big_b);
        let options = crate::query::SearchOptions::default();
        let result = crate::query::search(&loaded, "size:>4gb", &options, 10).unwrap();
        assert_eq!(result.total, 2);
    }
}

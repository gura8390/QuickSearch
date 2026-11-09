//! Candidate UTF-8 directory storage. IDs are stable and views borrow &str;
//! filesystem identity/case rules remain the owner's responsibility.
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::io::{Read, Write};
use std::ops::Index;

const OVERFLOW: u32 = u32::MAX;
const POOL_LIMIT: usize = u32::MAX as usize;
const MAX_PATH_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct Span {
    start: u32,
    // Length for an arena span; overflow slot when start == OVERFLOW.
    len: u32,
}

/// Explicit initial headroom; all actual capacity is included in stats.
/// Default zero permits a separate layout-only experiment.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PoolReserve {
    pub text_bytes: usize,
    pub directories: usize,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct DirectoryPoolStats {
    pub directories: usize,
    pub text_len: usize,
    pub text_capacity_bytes: usize,
    pub span_capacity_bytes: usize,
    pub overflow_directories: usize,
    pub overflow_headers_capacity_bytes: usize,
    pub overflow_text_capacity_bytes: usize,
    pub buffer_capacity_bytes: usize,
}

#[derive(Debug, Default)]
pub struct DirectoryPool {
    text: String,
    spans: Vec<Span>,
    // Only needed beyond the u32 arena offset range. This preserves the old
    // database's larger directory-text range without changing its wire format.
    overflow: Vec<String>,
}

fn reserve_vec<T>(values: &mut Vec<T>, additional: usize, step_bytes: usize) -> Result<()> {
    let required = values
        .len()
        .checked_add(additional)
        .context("目录池容量溢出")?;
    if required > values.capacity() {
        let step =
            (values.capacity() / 8).clamp(16, (step_bytes / std::mem::size_of::<T>()).max(16));
        let capacity = required.max(
            values
                .capacity()
                .checked_add(step)
                .context("目录池容量溢出")?,
        );
        values
            .try_reserve_exact(capacity - values.len())
            .context("内存不足，无法扩展目录编号表")?;
    }
    Ok(())
}

fn owned_path(path: &str) -> Result<String> {
    let mut value = String::new();
    value
        .try_reserve_exact(path.len())
        .context("内存不足，无法保存目录路径")?;
    value.push_str(path);
    Ok(value)
}

impl DirectoryPool {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn from_strings(directories: Vec<String>) -> Result<Self> {
        let mut pool = Self::new();
        let mut text_bytes = 0usize;
        for path in &directories {
            text_bytes = text_bytes
                .checked_add(path.len())
                .context("目录路径总长度溢出")?;
        }
        pool.reserve_initial(
            directories.len(),
            text_bytes,
            PoolReserve::default(),
            POOL_LIMIT,
        )?;
        for path in directories {
            pool.push(&path)?;
        }
        Ok(pool)
    }

    fn reserve_initial(
        &mut self,
        count: usize,
        text_bytes: usize,
        reserve: PoolReserve,
        limit: usize,
    ) -> Result<()> {
        ensure!(
            count <= u32::MAX as usize && limit <= POOL_LIMIT,
            "目录池容量字段无效"
        );
        let spans = count
            .saturating_add(reserve.directories)
            .min(u32::MAX as usize);
        self.spans
            .try_reserve_exact(spans)
            .context("内存不足，无法预留目录编号表")?;
        let bytes = text_bytes.saturating_add(reserve.text_bytes).min(limit);
        self.text
            .try_reserve_exact(bytes)
            .context("内存不足，无法预留目录正文池")?;
        Ok(())
    }

    /// The reader receives the exact same length-prefixed directory bytes as
    /// WWSSIDX1. No intermediate Vec<String> or per-normal-path allocation.
    pub(crate) fn read_from(
        reader: &mut impl Read,
        count: usize,
        text_bytes: usize,
        reserve: PoolReserve,
    ) -> Result<Self> {
        Self::read_with_limit(reader, count, text_bytes, reserve, POOL_LIMIT)
    }

    fn read_with_limit(
        reader: &mut impl Read,
        count: usize,
        text_bytes: usize,
        reserve: PoolReserve,
        limit: usize,
    ) -> Result<Self> {
        ensure!(
            count <= u32::MAX as usize && limit <= POOL_LIMIT,
            "目录池容量字段无效"
        );
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(text_bytes.saturating_add(reserve.text_bytes).min(limit))
            .context("内存不足，无法读取目录正文池")?;
        let mut spans = Vec::new();
        spans
            .try_reserve_exact(
                count
                    .saturating_add(reserve.directories)
                    .min(u32::MAX as usize),
            )
            .context("内存不足，无法读取目录编号表")?;
        let mut overflow = Vec::new();
        let mut consumed = 0usize;
        for _ in 0..count {
            let mut size = [0; 4];
            reader.read_exact(&mut size)?;
            let size = u32::from_le_bytes(size) as usize;
            ensure!(size > 0 && size <= MAX_PATH_BYTES, "索引目录长度无效");
            consumed = consumed.checked_add(size).context("索引目录长度溢出")?;
            ensure!(consumed <= text_bytes, "索引目录长度超过声明范围");
            if size <= limit - bytes.len() {
                let start = bytes.len();
                bytes.resize(start + size, 0);
                reader.read_exact(&mut bytes[start..])?;
                spans.push(Span {
                    start: start as u32,
                    len: size as u32,
                });
            } else {
                let mut value = Vec::new();
                value
                    .try_reserve_exact(size)
                    .context("内存不足，无法读取超限目录路径")?;
                value.resize(size, 0);
                reader.read_exact(&mut value)?;
                let path = String::from_utf8(value).context("索引目录编码损坏")?;
                ensure!(!path.contains('\0'), "索引目录包含无效字符");
                reserve_vec(&mut overflow, 1, 128 * 1024)?;
                let id = u32::try_from(overflow.len()).context("超限目录数量过多")?;
                overflow.push(path);
                spans.push(Span {
                    start: OVERFLOW,
                    len: id,
                });
            }
        }
        ensure!(consumed == text_bytes, "索引目录正文长度与声明不符");
        let text = String::from_utf8(bytes).context("索引目录编码损坏")?;
        ensure!(!text.contains('\0'), "索引目录包含无效字符");
        // Whole-arena UTF-8 validity alone is insufficient: two invalid
        // individual paths could form one valid scalar across their boundary.
        for span in &spans {
            if span.start != OVERFLOW {
                ensure!(
                    text.get(span.start as usize..span.start as usize + span.len as usize)
                        .is_some(),
                    "索引目录编码边界损坏"
                );
            }
        }
        Ok(Self {
            text,
            spans,
            overflow,
        })
    }

    pub(crate) fn write_to(&self, writer: &mut impl Write) -> Result<()> {
        for path in self.iter() {
            ensure!(
                !path.is_empty() && path.len() <= MAX_PATH_BYTES && !path.contains('\0'),
                "目录路径无效，不能写入索引"
            );
            writer.write_all(&(path.len() as u32).to_le_bytes())?;
            writer.write_all(path.as_bytes())?;
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.spans.len()
    }
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }
    pub fn capacity(&self) -> usize {
        self.spans.capacity()
    }

    pub fn get(&self, id: usize) -> Option<&str> {
        let span = self.spans.get(id)?;
        if span.start == OVERFLOW {
            self.overflow.get(span.len as usize).map(String::as_str)
        } else {
            self.text
                .get(span.start as usize..span.start as usize + span.len as usize)
        }
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &str> + DoubleEndedIterator + '_ {
        (0..self.len()).map(|id| self.get(id).expect("目录池保留有效路径边界"))
    }

    fn reserve_text(&mut self, additional: usize, limit: usize) -> Result<()> {
        let required = self
            .text
            .len()
            .checked_add(additional)
            .context("目录正文容量溢出")?;
        ensure!(required <= limit, "目录正文超过连续池范围");
        if required > self.text.capacity() {
            let step = (self.text.capacity() / 8).clamp(1024, 1024 * 1024);
            let target = required.max(self.text.capacity().saturating_add(step).min(limit));
            self.text
                .try_reserve_exact(target - self.text.len())
                .context("内存不足，无法扩展目录正文池")?;
        }
        Ok(())
    }

    fn store(&mut self, path: &str, limit: usize) -> Result<Span> {
        ensure!(
            !path.is_empty()
                && path.len() <= MAX_PATH_BYTES
                && !path.contains('\0')
                && limit <= POOL_LIMIT,
            "目录路径无效或过长"
        );
        if self.text.len() < limit && path.len() <= limit - self.text.len() {
            self.reserve_text(path.len(), limit)?;
            let span = Span {
                start: self.text.len() as u32,
                len: path.len() as u32,
            };
            self.text.push_str(path);
            Ok(span)
        } else {
            let value = owned_path(path)?;
            ensure!(self.overflow.len() < u32::MAX as usize, "超限目录数量过多");
            reserve_vec(&mut self.overflow, 1, 128 * 1024)?;
            let span = Span {
                start: OVERFLOW,
                len: self.overflow.len() as u32,
            };
            self.overflow.push(value);
            Ok(span)
        }
    }

    pub(crate) fn push(&mut self, path: &str) -> Result<u32> {
        self.push_with_limit(path, POOL_LIMIT)
    }

    fn push_with_limit(&mut self, path: &str, limit: usize) -> Result<u32> {
        ensure!(self.len() < u32::MAX as usize, "目录数量超过容量上限");
        reserve_vec(&mut self.spans, 1, 128 * 1024)?;
        let span = self.store(path, limit)?;
        let id = self.len() as u32;
        self.spans.push(span);
        Ok(id)
    }

    pub(crate) fn replace(&mut self, id: usize, path: &str) -> Result<()> {
        self.replace_with_limit(id, path, POOL_LIMIT)
    }

    fn replace_with_limit(&mut self, id: usize, path: &str, limit: usize) -> Result<()> {
        let previous = self.get(id).context("替换目录编号无效")?;
        if previous == path {
            return Ok(());
        }
        ensure!(
            !path.is_empty() && path.len() <= MAX_PATH_BYTES && !path.contains('\0'),
            "替换目录路径无效或过长"
        );
        let old = self.spans[id];
        if old.start != OVERFLOW && path.len() == old.len as usize {
            // Each span owns its bytes. Equal-width case/spelling updates can
            // reuse them without moving any other directory or growing text.
            let start = old.start as usize;
            self.text
                .replace_range(start..start + old.len as usize, path);
            return Ok(());
        }
        let span = self.store(path, limit)?;
        // Allocation/validation has already succeeded; old IDs and values
        // were untouched on every earlier error path.
        self.spans[id] = span;
        Ok(())
    }

    pub(crate) fn extend(&mut self, other: &Self) -> Result<()> {
        let total = self
            .len()
            .checked_add(other.len())
            .context("合并目录数量溢出")?;
        ensure!(total <= u32::MAX as usize, "合并目录数量超过容量上限");
        let mut remaining = POOL_LIMIT - self.text.len();
        let (mut bytes, mut overflow_count) = (0usize, 0usize);
        for path in other.iter() {
            if remaining > 0 && path.len() <= remaining {
                bytes += path.len();
                remaining -= path.len();
            } else {
                overflow_count += 1;
            }
        }
        reserve_vec(&mut self.spans, other.len(), 128 * 1024)?;
        self.reserve_text(bytes, POOL_LIMIT)?;
        reserve_vec(&mut self.overflow, overflow_count, 128 * 1024)?;
        let before = (self.text.len(), self.spans.len(), self.overflow.len());
        for path in other.iter() {
            if let Err(error) = self.push(path) {
                self.text.truncate(before.0);
                self.spans.truncate(before.1);
                self.overflow.truncate(before.2);
                return Err(error);
            }
        }
        Ok(())
    }

    pub(crate) fn shrink_to_fit(&mut self) {
        self.text.shrink_to_fit();
        self.spans.shrink_to_fit();
        self.overflow.shrink_to_fit();
        for path in &mut self.overflow {
            path.shrink_to_fit();
        }
    }

    /// Explicit compatibility/export conversion; never needed for normal
    /// loading, querying or saving, where it would recreate per-path heaps.
    pub fn try_into_strings(self) -> Result<Vec<String>> {
        let mut values = Vec::new();
        values
            .try_reserve_exact(self.len())
            .context("内存不足，无法导出目录列表")?;
        for path in self.iter() {
            values.push(owned_path(path)?);
        }
        Ok(values)
    }

    /// Compatibility for callers that explicitly need owned paths. Normal
    /// loading/querying/saving must use borrowed views, not this allocation.
    pub fn to_vec(&self) -> Vec<String> {
        self.iter().map(str::to_owned).collect()
    }

    pub(crate) fn stats(&self) -> DirectoryPoolStats {
        let text = self.text.capacity();
        let spans = self.spans.capacity() * std::mem::size_of::<Span>();
        let headers = self.overflow.capacity() * std::mem::size_of::<String>();
        let overflow_text = self.overflow.iter().map(String::capacity).sum::<usize>();
        DirectoryPoolStats {
            directories: self.len(),
            text_len: self.text.len(),
            text_capacity_bytes: text,
            span_capacity_bytes: spans,
            overflow_directories: self.overflow.len(),
            overflow_headers_capacity_bytes: headers,
            overflow_text_capacity_bytes: overflow_text,
            buffer_capacity_bytes: text + spans + headers + overflow_text,
        }
    }
}

impl Index<usize> for DirectoryPool {
    type Output = str;
    fn index(&self, id: usize) -> &str {
        self.get(id).expect("目录编号越界")
    }
}

impl PartialEq for DirectoryPool {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}
impl Eq for DirectoryPool {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn equal_width_directory_case_changes_reuse_text_without_growing() {
        let mut pool =
            DirectoryPool::from_strings(vec![r"C:\ALPHA".into(), "C:\\中文".into()]).unwrap();
        let before = pool.stats();
        for _ in 0..1000 {
            pool.replace(0, r"c:\alpha").unwrap();
            pool.replace(0, r"C:\ALPHA").unwrap();
        }
        assert_eq!(pool.get(0), Some(r"C:\ALPHA"));
        assert_eq!(pool.get(1), Some("C:\\中文"));
        assert_eq!(pool.stats().text_len, before.text_len);
        assert_eq!(pool.stats().text_capacity_bytes, before.text_capacity_bytes);
    }

    fn wire(paths: &[&str]) -> Vec<u8> {
        let mut data = Vec::new();
        for path in paths {
            data.extend_from_slice(&(path.len() as u32).to_le_bytes());
            data.extend_from_slice(path.as_bytes());
        }
        data
    }

    #[test]
    fn direct_wire_load_preserves_unicode_case_ids_and_exact_format() {
        let paths = [
            r"C:\",
            r"C:\中文\子目录",
            r"C:\ALPHA",
            r"C:\alpha",
            r"\\server\共享",
        ];
        let bytes = wire(&paths);
        let total = paths.iter().map(|path| path.len()).sum();
        let mut pool = DirectoryPool::read_from(
            &mut Cursor::new(&bytes),
            paths.len(),
            total,
            PoolReserve::default(),
        )
        .unwrap();
        assert_eq!(std::mem::size_of::<Span>(), 8);
        assert_eq!(pool.len(), paths.len());
        assert_eq!(pool.iter().collect::<Vec<_>>(), paths);
        assert_eq!(&pool[1], paths[1]);
        assert_eq!(pool.get(99), None);
        assert_eq!(pool.stats().overflow_directories, 0);
        assert_eq!(pool.stats().text_capacity_bytes, total);
        assert_eq!(pool.stats().span_capacity_bytes, paths.len() * 8);
        let old = pool.iter().map(str::to_owned).collect::<Vec<_>>();
        let id = pool.push(r"D:\新增").unwrap();
        assert_eq!(id as usize, old.len());
        assert_eq!(
            pool.iter().take(old.len()).collect::<Vec<_>>(),
            old.iter().map(String::as_str).collect::<Vec<_>>()
        );
        pool.replace(1, r"C:\中文\改名").unwrap();
        assert_eq!(pool.len(), paths.len() + 1);
        assert_eq!(&pool[1], r"C:\中文\改名");
        let mut emitted = Vec::new();
        pool.write_to(&mut emitted).unwrap();
        assert_eq!(
            emitted,
            wire(&[
                paths[0],
                r"C:\中文\改名",
                paths[2],
                paths[3],
                paths[4],
                r"D:\新增"
            ])
        );
        let restored = DirectoryPool::read_from(
            &mut Cursor::new(&emitted),
            pool.len(),
            pool.iter().map(str::len).sum(),
            PoolReserve::default(),
        )
        .unwrap();
        assert_eq!(pool, restored);
    }

    #[test]
    fn malformed_wire_and_cross_path_unicode_boundaries_are_rejected() {
        for data in [
            vec![0, 0, 0, 0],
            vec![1, 0, 0, 0, 0xff],
            vec![1, 0, 0, 0, 0],
        ] {
            assert!(
                DirectoryPool::read_from(&mut Cursor::new(data), 1, 1, PoolReserve::default())
                    .is_err()
            );
        }
        let boundary = vec![1, 0, 0, 0, 0xc3, 1, 0, 0, 0, 0xa9];
        assert!(
            DirectoryPool::read_from(&mut Cursor::new(boundary), 2, 2, PoolReserve::default())
                .is_err()
        );
        assert!(
            DirectoryPool::read_from(
                &mut Cursor::new(wire(&["abc"])),
                1,
                4,
                PoolReserve::default()
            )
            .is_err()
        );
        assert!(
            DirectoryPool::read_from(
                &mut Cursor::new(wire(&["abc"])),
                1,
                2,
                PoolReserve::default()
            )
            .is_err()
        );
        assert!(
            DirectoryPool::read_from(
                &mut Cursor::new(Vec::<u8>::new()),
                1,
                1,
                PoolReserve::default()
            )
            .is_err()
        );
    }

    #[test]
    fn overflow_sidecar_keeps_large_database_range_and_wire_compatibility() {
        let paths = ["abc", "中文", "def", "more"];
        let mut pool = DirectoryPool::read_with_limit(
            &mut Cursor::new(wire(&paths)),
            paths.len(),
            paths.iter().map(|path| path.len()).sum(),
            PoolReserve::default(),
            6,
        )
        .unwrap();
        assert_eq!(pool.iter().collect::<Vec<_>>(), paths);
        assert_eq!(pool.stats().overflow_directories, 2);
        pool.replace_with_limit(0, "changed", 6).unwrap();
        assert_eq!(&pool[0], "changed");
        assert_eq!(&pool[1], "中文");
        assert_eq!(&pool[2], "def");
        let before = pool.iter().map(str::to_owned).collect::<Vec<_>>();
        assert!(pool.replace_with_limit(99, "bad", 6).is_err());
        assert!(pool.push_with_limit("bad", POOL_LIMIT + 1).is_err());
        assert_eq!(
            pool.iter().collect::<Vec<_>>(),
            before.iter().map(String::as_str).collect::<Vec<_>>()
        );
        let mut emitted = Vec::new();
        pool.write_to(&mut emitted).unwrap();
        assert_eq!(emitted, wire(&["changed", "中文", "def", "more"]));
    }

    #[test]
    fn extend_keeps_parent_offset_order_and_explicit_headroom_is_accounted() {
        let mut first = DirectoryPool::from_strings(vec![r"C:\".into(), r"C:\a".into()]).unwrap();
        let second = DirectoryPool::from_strings(vec![r"D:\".into(), r"D:\b".into()]).unwrap();
        let offset = first.len();
        first.extend(&second).unwrap();
        assert_eq!(&first[offset], r"D:\");
        assert_eq!(&first[offset + 1], r"D:\b");
        assert_eq!(&first[1], r"C:\a");
        let paths = first.try_into_strings().unwrap();
        assert_eq!(paths, [r"C:\", r"C:\a", r"D:\", r"D:\b"]);
        let reserve = PoolReserve {
            text_bytes: 1024,
            directories: 16,
        };
        let pool =
            DirectoryPool::read_from(&mut Cursor::new(wire(&["abc"])), 1, 3, reserve).unwrap();
        assert!(pool.capacity() >= 17);
        assert!(pool.stats().text_capacity_bytes >= 1027);
        assert_eq!(
            pool.stats().buffer_capacity_bytes,
            pool.stats().text_capacity_bytes + pool.stats().span_capacity_bytes
        );
        assert!(DirectoryPool::new().is_empty());
    }
}

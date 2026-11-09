//! Candidate directory-ID lookup: sorted SoA base and a bounded normal-case
//! append overlay. This module never reorders or rewrites the owner's directory
//! table or strings; directory IDs remain stable.
//!
//! Hashing and equality are supplied by the owner, which must use the same
//! Windows ordinal identity rules as the rest of the index. This module does
//! not introduce its own Unicode normalization or case conversion.
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::collections::HashMap;

type HashPath = fn(&str) -> u64;
type EqualPath = fn(&str, &str) -> bool;
type Tables = (Vec<u32>, Vec<u32>);

pub(crate) trait DirectoryPaths {
    fn len(&self) -> usize;
    fn get(&self, id: usize) -> Option<&str>;
}

impl DirectoryPaths for [String] {
    fn len(&self) -> usize {
        <[String]>::len(self)
    }
    fn get(&self, id: usize) -> Option<&str> {
        <[String]>::get(self, id).map(String::as_str)
    }
}

impl DirectoryPaths for Vec<String> {
    fn len(&self) -> usize {
        self.as_slice().len()
    }
    fn get(&self, id: usize) -> Option<&str> {
        self.as_slice().get(id).map(String::as_str)
    }
}

impl DirectoryPaths for crate::directory_pool::DirectoryPool {
    fn len(&self) -> usize {
        self.len()
    }
    fn get(&self, id: usize) -> Option<&str> {
        self.get(id)
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct DirectoryLookupStats {
    pub base_directories: usize,
    pub indexed_directories: usize,
    pub delta_directories: usize,
    pub base_keys_capacity_bytes: usize,
    pub base_ids_capacity_bytes: usize,
    // std does not expose the allocation's bucket/control-byte size. Report
    // actual element capacity, not an invented exact allocation byte count.
    pub delta_len: usize,
    pub delta_capacity: usize,
    pub merge_threshold: usize,
    pub merges: u64,
    pub merge_failures: u64,
}

#[derive(Debug)]
pub(crate) struct DirectoryLookup {
    // Only a compact search fingerprint. Identity still uses the complete
    // injected u64 hash and real path equality inside its equal-key run.
    keys: Vec<u32>,
    ids: Vec<u32>,
    base_directories: usize,
    indexed_directories: usize,
    delta: HashMap<u64, u32>,
    hash: HashPath,
    equal: EqualPath,
    merges: u64,
    merge_failures: u64,
}

fn merge_threshold(base: usize) -> usize {
    (base / 32).clamp(4096, 32768)
}

fn allocate_tables(len: usize) -> Result<Tables> {
    let mut keys = Vec::new();
    keys.try_reserve_exact(len)
        .context("内存不足，无法建立目录哈希基表")?;
    let mut ids = Vec::new();
    ids.try_reserve_exact(len)
        .context("内存不足，无法建立目录编号基表")?;
    Ok((keys, ids))
}

fn sorted_pairs(
    directories: &(impl DirectoryPaths + ?Sized),
    range: std::ops::Range<usize>,
    hash: HashPath,
) -> Result<Vec<(u32, u32)>> {
    ensure!(
        directories.len() <= u32::MAX as usize
            && range.start <= range.end
            && range.end <= directories.len(),
        "目录编号范围无效"
    );
    let mut pairs = Vec::new();
    pairs
        .try_reserve_exact(range.len())
        .context("内存不足，无法整理目录查找表")?;
    pairs.extend(range.map(|id| {
        (
            hash(directories.get(id).expect("validated directory ID")) as u32,
            id as u32,
        )
    }));
    // IDs stay ascending inside each compact run. Query-time full hashes
    // distinguish ordinary low32 collisions from genuine identity collisions.
    pairs.sort_unstable();
    Ok(pairs)
}

impl DirectoryLookup {
    pub(crate) fn from_directories(
        directories: &(impl DirectoryPaths + ?Sized),
        hash: HashPath,
        equal: EqualPath,
    ) -> Result<Self> {
        let pairs = sorted_pairs(directories, 0..directories.len(), hash)?;
        let (mut keys, mut ids) = allocate_tables(pairs.len())?;
        for (key, id) in pairs {
            keys.push(key);
            ids.push(id);
        }
        Ok(Self {
            keys,
            ids,
            base_directories: directories.len(),
            indexed_directories: directories.len(),
            delta: HashMap::new(),
            hash,
            equal,
            merges: 0,
            merge_failures: 0,
        })
    }

    pub(crate) fn find(
        &self,
        path: &str,
        directories: &(impl DirectoryPaths + ?Sized),
    ) -> Option<u32> {
        let key = (self.hash)(path);
        let compact = key as u32;
        let begin = self.keys.partition_point(|value| *value < compact);
        let end = self.keys.partition_point(|value| *value <= compact);
        let base_run = &self.ids[begin..end];
        // A failed insertion must not make an appended directory invisible.
        // In ordinary operation this suffix is empty; it is not a full-table
        // miss scan. The latest unregistered ID has the old map's precedence.
        let pending = (self.indexed_directories..directories.len())
            .rev()
            .find_map(|id| {
                let candidate = directories.get(id)?;
                if (self.hash)(candidate) == key {
                    u32::try_from(id).ok()
                } else {
                    None
                }
            });
        let id = pending
            .or_else(|| self.delta.get(&key).copied())
            .or_else(|| {
                // A low32 collision must not choose another full-hash winner
                // or fall back to a whole-directory scan. The run is ordered
                // by original ID, so the first reverse full match is the old
                // HashMap collect's last-ID representative.
                base_run.iter().rev().copied().find(|id| {
                    directories
                        .get(*id as usize)
                        .is_some_and(|candidate| (self.hash)(candidate) == key)
                })
            })?;
        if directories
            .get(id as usize)
            .is_some_and(|candidate| (self.equal)(candidate, path))
        {
            Some(id)
        } else {
            // The representative above really has the full u64 query hash.
            // Only a genuine full-hash collision reaches this branch. Keep
            // the legacy first-equal ID, looking at the relevant base run
            // first, then complete appended history (not just delta's last
            // winner). Base IDs all precede that history. Failed registration
            // or merge must not hide an earlier overwritten appended path.
            base_run
                .iter()
                .copied()
                .find(|id| {
                    directories.get(*id as usize).is_some_and(|candidate| {
                        (self.hash)(candidate) == key && (self.equal)(candidate, path)
                    })
                })
                .or_else(|| {
                    (self.base_directories..directories.len()).find_map(|id| {
                        let candidate = directories.get(id)?;
                        if (self.hash)(candidate) == key && (self.equal)(candidate, path) {
                            u32::try_from(id).ok()
                        } else {
                            None
                        }
                    })
                })
        }
    }

    /// Call after appending an ID to the owner's directory vector. If an
    /// earlier reservation failed, register the whole real new-ID suffix.
    /// Merging never reorders directories or entries, only these lookup arrays.
    pub(crate) fn insert(
        &mut self,
        id: u32,
        directories: &(impl DirectoryPaths + ?Sized),
    ) -> Result<()> {
        ensure!(
            directories.len() <= u32::MAX as usize
                && (id as usize) < directories.len()
                && self.indexed_directories <= directories.len(),
            "新增目录编号或目录表长度无效"
        );
        let additional = directories.len() - self.indexed_directories;
        if additional == 0 {
            return Ok(());
        }
        self.delta
            .try_reserve(additional)
            .context("内存不足，无法登记新增目录")?;
        for id in self.indexed_directories..directories.len() {
            let directory = directories.get(id).context("新增目录编号无效")?;
            self.delta.insert((self.hash)(directory), id as u32);
        }
        self.indexed_directories = directories.len();
        // Do not use delta.len(): collisions/duplicate names can overwrite a
        // delta hash winner without reducing the number of appended IDs.
        if self.indexed_directories - self.base_directories
            >= merge_threshold(self.base_directories)
        {
            self.merge_with_allocator(directories, allocate_tables)?;
        }
        Ok(())
    }

    /// Existing IDs may only replace their spelling with an ordinal-equivalent
    /// path. No lookup update is needed, and changing the hash winner here
    /// would change the legacy duplicate-path behavior. A real path identity
    /// change must use the owner's existing new-directory-ID path instead.
    pub(crate) fn replace(
        &self,
        id: u32,
        previous_path: &str,
        directories: &(impl DirectoryPaths + ?Sized),
    ) -> Result<()> {
        let current = directories.get(id as usize).context("替换目录编号无效")?;
        ensure!(
            (self.hash)(previous_path) == (self.hash)(current)
                && (self.equal)(previous_path, current),
            "目录路径身份已改变，不能原位复用目录编号"
        );
        Ok(())
    }

    // Allocate every replacement buffer before committing. The injected
    // allocator is private, letting unit tests exercise a real merge error
    // without exhausting machine memory or exposing a production override.
    fn merge_with_allocator(
        &mut self,
        directories: &(impl DirectoryPaths + ?Sized),
        allocate: impl FnOnce(usize) -> Result<Tables>,
    ) -> Result<()> {
        let replacement = (|| -> Result<Tables> {
            ensure!(
                self.indexed_directories <= directories.len(),
                "归并目录表长度无效"
            );
            let new = sorted_pairs(
                directories,
                self.base_directories..self.indexed_directories,
                self.hash,
            )?;
            let (mut keys, mut ids) = allocate(self.indexed_directories)?;
            let (mut base_at, mut new_at) = (0, 0);
            while base_at < self.keys.len() || new_at < new.len() {
                let take_base = new_at == new.len()
                    || (base_at < self.keys.len()
                        && (self.keys[base_at], self.ids[base_at]) <= new[new_at]);
                let (key, id) = if take_base {
                    let pair = (self.keys[base_at], self.ids[base_at]);
                    base_at += 1;
                    pair
                } else {
                    let pair = new[new_at];
                    new_at += 1;
                    pair
                };
                keys.push(key);
                ids.push(id);
            }
            Ok((keys, ids))
        })();
        let (keys, ids) = match replacement {
            Ok(tables) => tables,
            Err(error) => {
                self.merge_failures = self.merge_failures.saturating_add(1);
                return Err(error);
            }
        };
        self.keys = keys;
        self.ids = ids;
        self.base_directories = self.indexed_directories;
        self.delta = HashMap::new();
        self.merges = self.merges.saturating_add(1);
        Ok(())
    }

    pub(crate) fn stats(&self) -> DirectoryLookupStats {
        DirectoryLookupStats {
            base_directories: self.base_directories,
            indexed_directories: self.indexed_directories,
            delta_directories: self.indexed_directories - self.base_directories,
            base_keys_capacity_bytes: self.keys.capacity() * std::mem::size_of::<u32>(),
            base_ids_capacity_bytes: self.ids.capacity() * std::mem::size_of::<u32>(),
            delta_len: self.delta.len(),
            delta_capacity: self.delta.capacity(),
            merge_threshold: merge_threshold(self.base_directories),
            merges: self.merges,
            merge_failures: self.merge_failures,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    // Fixture callbacks only. Production must inject the engine's existing
    // Windows ordinal functions; ASCII lowercasing is not an NLS substitute.
    fn units(path: &str) -> impl Iterator<Item = u8> + '_ {
        path.trim_end_matches(['/', '\\']).bytes().map(|byte| {
            if byte == b'/' {
                b'\\'
            } else {
                byte.to_ascii_lowercase()
            }
        })
    }
    fn hash(path: &str) -> u64 {
        units(path).fold(0xcbf2_9ce4_8422_2325, |value, byte| {
            (value ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        })
    }
    fn equal(left: &str, right: &str) -> bool {
        units(left).eq(units(right))
    }
    fn collide(_: &str) -> u64 {
        7
    }

    fn collision_family(path: &str) -> Option<usize> {
        [
            r"D:\collide\alpha",
            r"D:\collide\beta",
            r"D:\collide\gamma",
            r"D:\collide\missing",
        ]
        .iter()
        .position(|candidate| equal(candidate, path))
    }

    // Ordinary low32 collisions: all four paths have different full hashes.
    fn low32_collide(path: &str) -> u64 {
        collision_family(path)
            .map(|family| ((family as u64 + 1) << 32) | 7)
            .unwrap_or_else(|| hash(path))
    }

    // Alpha/beta really share all 64 bits; gamma/missing share only low32.
    fn low32_and_full_collide(path: &str) -> u64 {
        collision_family(path)
            .map(|family| {
                let high = match family {
                    0 | 1 => 1,
                    2 => 2,
                    _ => 3,
                };
                (high << 32) | 7
            })
            .unwrap_or_else(|| hash(path))
    }

    struct GuardedPaths {
        values: Vec<String>,
        unrelated_prefix: usize,
        reject_unrelated_reads: Cell<bool>,
        reads: Cell<usize>,
    }

    impl DirectoryPaths for GuardedPaths {
        fn len(&self) -> usize {
            self.values.len()
        }
        fn get(&self, id: usize) -> Option<&str> {
            assert!(
                !self.reject_unrelated_reads.get() || id >= self.unrelated_prefix,
                "lookup touched an unrelated base directory"
            );
            self.reads.set(self.reads.get() + 1);
            self.values.as_slice().get(id).map(String::as_str)
        }
    }

    fn legacy_find(
        path: &str,
        directories: &[String],
        hash: HashPath,
        equal: EqualPath,
    ) -> Option<u32> {
        let map: HashMap<_, _> = directories
            .iter()
            .enumerate()
            .map(|(id, path)| (hash(path), id as u32))
            .collect();
        let id = *map.get(&hash(path))?;
        if equal(&directories[id as usize], path) {
            Some(id)
        } else {
            directories
                .iter()
                .position(|candidate| equal(candidate, path))
                .map(|id| id as u32)
        }
    }

    #[test]
    fn low32_collisions_keep_last_full_hash_id_and_do_not_scan_unrelated_base() {
        let mut values: Vec<_> = (0..2048)
            .map(|id| format!(r"E:\unrelated-{id}"))
            .filter(|path| hash(path) as u32 != 7)
            .collect();
        let unrelated_prefix = values.len();
        values.extend([
            r"D:\collide\alpha".into(),
            "d:/COLLIDE/ALPHA/".into(),
            r"D:\collide\beta".into(),
        ]);
        assert_ne!(
            low32_collide(&values[unrelated_prefix]),
            low32_collide(&values[unrelated_prefix + 2])
        );
        assert_eq!(
            low32_collide(&values[unrelated_prefix]) as u32,
            low32_collide(&values[unrelated_prefix + 2]) as u32
        );
        let directories = GuardedPaths {
            values,
            unrelated_prefix,
            reject_unrelated_reads: Cell::new(false),
            reads: Cell::new(0),
        };
        let lookup = DirectoryLookup::from_directories(&directories, low32_collide, equal).unwrap();
        directories.reject_unrelated_reads.set(true);
        for query in [
            r"D:\collide\alpha",
            r"D:\collide\beta",
            r"D:\collide\missing",
        ] {
            directories.reads.set(0);
            assert_eq!(
                lookup.find(query, &directories),
                legacy_find(query, &directories.values, low32_collide, equal)
            );
            assert!(directories.reads.get() <= 4);
        }
        assert_eq!(
            lookup.find(r"D:\collide\alpha", &directories),
            Some((unrelated_prefix + 1) as u32)
        );
        // A genuine full64 collision keeps first-equal semantics too, without
        // looking at any of the unrelated prefix's paths.
        directories.reject_unrelated_reads.set(false);
        let full =
            DirectoryLookup::from_directories(&directories, low32_and_full_collide, equal).unwrap();
        directories.reject_unrelated_reads.set(true);
        assert_eq!(
            full.find(r"D:\collide\alpha", &directories),
            Some(unrelated_prefix as u32)
        );
        assert_eq!(full.find(r"D:\collide\missing", &directories), None);
    }

    #[test]
    fn full_collision_fallback_keeps_overwritten_delta_history_and_unregistered_suffix() {
        let mut directories = vec![r"D:\collide\gamma".into()];
        let mut lookup =
            DirectoryLookup::from_directories(&directories, low32_and_full_collide, equal).unwrap();
        for path in [r"D:\collide\alpha", "d:/COLLIDE/ALPHA/", r"D:\collide\beta"] {
            directories.push(path.into());
            lookup
                .insert((directories.len() - 1) as u32, &directories)
                .unwrap();
        }
        // Last full-hash winner is beta, but first equal alpha lives in an
        // earlier delta slot overwritten in HashMap<u64,u32>.
        assert_eq!(lookup.find(r"D:\collide\alpha", &directories), Some(1));
        directories.push("d:/COLLIDE/BETA/".into());
        // Simulate the real suffix left by failed registration, without
        // exhausting host memory. The old full-hash precedence still applies.
        for query in [
            r"D:\collide\alpha",
            r"D:\collide\beta",
            r"D:\collide\gamma",
            r"D:\collide\missing",
        ] {
            assert_eq!(
                lookup.find(query, &directories),
                legacy_find(query, &directories, low32_and_full_collide, equal)
            );
        }
        lookup.insert(4, &directories).unwrap();
        let old_keys = lookup.keys.clone();
        let old_ids = lookup.ids.clone();
        let failure = lookup.merge_with_allocator(&directories, |_| {
            let mut impossible = Vec::<u32>::new();
            impossible
                .try_reserve_exact(usize::MAX)
                .context("测试目录归并容量溢出")?;
            unreachable!("usize::MAX u32 elements cannot be allocated")
        });
        assert!(failure.is_err());
        assert_eq!(lookup.keys, old_keys);
        assert_eq!(lookup.ids, old_ids);
        assert_eq!(lookup.stats().merge_failures, 1);
        // A pending suffix remains outside the subsequently merged base.
        directories.push("d:/COLLIDE/GAMMA/".into());
        for merge in [false, true] {
            if merge {
                lookup
                    .merge_with_allocator(&directories, allocate_tables)
                    .unwrap();
            }
            for query in [
                r"D:\collide\alpha",
                r"D:\collide\beta",
                r"D:\collide\gamma",
                r"D:\collide\missing",
            ] {
                assert_eq!(
                    lookup.find(query, &directories),
                    legacy_find(query, &directories, low32_and_full_collide, equal)
                );
            }
        }
        assert_eq!(lookup.stats().indexed_directories, 5);
        assert_eq!(lookup.find(r"D:\collide\gamma", &directories), Some(5));
        lookup.insert(5, &directories).unwrap();
        lookup
            .merge_with_allocator(&directories, allocate_tables)
            .unwrap();
        assert_eq!(lookup.stats().base_directories, 6);
        assert_eq!(lookup.stats().delta_len, 0);
        for query in [
            r"D:\collide\alpha",
            r"D:\collide\beta",
            r"D:\collide\gamma",
            r"D:\collide\missing",
        ] {
            assert_eq!(
                lookup.find(query, &directories),
                legacy_find(query, &directories, low32_and_full_collide, equal)
            );
        }
    }

    #[test]
    fn low32_collision_base_delta_pending_and_merged_match_independent_legacy_oracle() {
        let mut directories = vec![
            r"D:\collide\alpha".into(),
            r"D:\collide\beta".into(),
            "d:/COLLIDE/ALPHA/".into(),
            r"D:\collide\gamma".into(),
        ];
        let mut lookup =
            DirectoryLookup::from_directories(&directories, low32_collide, equal).unwrap();
        for (path, register) in [("D:\\collide\\alpha", true), ("D:\\collide\\beta", false)] {
            directories.push(path.into());
            if register {
                lookup
                    .insert((directories.len() - 1) as u32, &directories)
                    .unwrap();
            }
            for query in [
                r"D:\collide\alpha",
                r"D:\collide\beta",
                r"D:\collide\gamma",
                r"D:\collide\missing",
            ] {
                assert_eq!(
                    lookup.find(query, &directories),
                    legacy_find(query, &directories, low32_collide, equal)
                );
            }
        }
        lookup.insert(5, &directories).unwrap();
        lookup
            .merge_with_allocator(&directories, allocate_tables)
            .unwrap();
        assert_eq!(
            lookup.stats().base_keys_capacity_bytes,
            directories.len() * 4
        );
        assert_eq!(
            lookup.stats().base_ids_capacity_bytes,
            directories.len() * 4
        );
        assert_eq!(directories[0], r"D:\collide\alpha");
        assert_eq!(directories[5], r"D:\collide\beta");
        for query in [
            r"D:\collide\alpha",
            r"D:\collide\beta",
            r"D:\collide\gamma",
            r"D:\collide\missing",
        ] {
            assert_eq!(
                lookup.find(query, &directories),
                legacy_find(query, &directories, low32_collide, equal)
            );
        }
    }

    #[test]
    fn identity_case_slashes_replacement_and_legacy_duplicates_are_preserved() {
        let mut directories = vec![r"C:\root\One".into(), r"C:\root\Two".into()];
        let lookup = DirectoryLookup::from_directories(&directories, hash, equal).unwrap();
        assert_eq!(lookup.find("c:/ROOT/one/", &directories), Some(0));
        assert_eq!(lookup.find(r"C:\root\missing", &directories), None);
        let previous = std::mem::replace(&mut directories[0], "c:/ROOT/ONE".into());
        lookup.replace(0, &previous, &directories).unwrap();
        assert_eq!(lookup.find(r"C:\root\One", &directories), Some(0));
        directories[0] = r"C:\root\Different".into();
        assert!(lookup.replace(0, &previous, &directories).is_err());

        let directories = vec![r"D:\same".into(), r"d:/SAME/".into(), r"D:\other".into()];
        for hasher in [hash as HashPath, collide as HashPath] {
            let mut lookup =
                DirectoryLookup::from_directories(&directories, hasher, equal).unwrap();
            let mut directories = directories.clone();
            for query in [r"D:\same", r"D:\other", r"D:\none"] {
                assert_eq!(
                    lookup.find(query, &directories),
                    legacy_find(query, &directories, hasher, equal)
                );
            }
            directories.push(r"D:\new".into());
            lookup.insert(3, &directories).unwrap();
            for query in [r"D:\same", r"D:\other", r"D:\new", r"D:\none"] {
                assert_eq!(
                    lookup.find(query, &directories),
                    legacy_find(query, &directories, hasher, equal)
                );
            }
        }
    }

    #[test]
    fn unregistered_suffix_and_merge_errors_keep_all_real_directory_ids() {
        let mut directories = vec![r"D:\original".into()];
        let mut lookup = DirectoryLookup::from_directories(&directories, collide, equal).unwrap();
        directories.push(r"D:\second".into());
        directories.push(r"D:\third".into());
        // An earlier failed reserve (or a batch append) leaves a real suffix.
        assert_eq!(lookup.find(r"D:\third", &directories), Some(2));
        lookup.insert(2, &directories).unwrap();
        assert_eq!(lookup.stats().delta_directories, 2);
        assert_eq!(lookup.stats().delta_len, 1);
        let old_keys = lookup.keys.clone();
        let old_ids = lookup.ids.clone();
        let error = lookup.merge_with_allocator(&directories, |_| {
            let mut impossible = Vec::<u64>::new();
            impossible
                .try_reserve_exact(usize::MAX)
                .context("测试注入的分配失败")?;
            unreachable!("usize::MAX u64 元素不可能分配成功")
        });
        assert!(error.is_err());
        assert_eq!(lookup.keys, old_keys);
        assert_eq!(lookup.ids, old_ids);
        assert_eq!(lookup.stats().indexed_directories, 3);
        assert_eq!(lookup.stats().merge_failures, 1);
        for (id, path) in directories.iter().enumerate() {
            assert_eq!(lookup.find(path, &directories), Some(id as u32));
        }
        lookup
            .merge_with_allocator(&directories, allocate_tables)
            .unwrap();
        assert_eq!(lookup.stats().base_directories, 3);
        assert_eq!(lookup.stats().delta_capacity, 0);
        for (id, path) in directories.iter().enumerate() {
            assert_eq!(lookup.find(path, &directories), Some(id as u32));
        }
    }

    #[test]
    fn merge_uses_append_count_not_unique_hash_count_and_never_reorders_owner() {
        let mut directories = vec![r"E:\base".into()];
        let mut lookup = DirectoryLookup::from_directories(&directories, collide, equal).unwrap();
        for id in 1..=4096u32 {
            directories.push(format!(r"E:\new-{id}"));
            lookup.insert(id, &directories).unwrap();
        }
        let stats = lookup.stats();
        assert_eq!(stats.merges, 1);
        assert_eq!(stats.base_directories, directories.len());
        assert_eq!(stats.delta_len, 0);
        assert_eq!(stats.delta_capacity, 0);
        assert_eq!(directories[0], r"E:\base");
        assert_eq!(directories[4096], r"E:\new-4096");
        assert_eq!(lookup.find(r"E:\new-2048", &directories), Some(2048));
        assert_eq!(lookup.find(r"E:\new-4096", &directories), Some(4096));
        assert_eq!(lookup.find(r"E:\base", &directories), Some(0));
    }

    #[test]
    fn base_capacity_is_two_arrays_and_append_merge_keeps_every_id() {
        let mut directories: Vec<_> = (0..8192).map(|id| format!(r"F:\base-{id}")).collect();
        let mut lookup = DirectoryLookup::from_directories(&directories, hash, equal).unwrap();
        let stats = lookup.stats();
        assert_eq!(stats.base_keys_capacity_bytes, directories.len() * 4);
        assert_eq!(stats.base_ids_capacity_bytes, directories.len() * 4);
        assert_eq!(stats.delta_capacity, 0);
        assert_eq!(merge_threshold(1), 4096);
        assert_eq!(merge_threshold(495_022), 15_469);
        assert_eq!(merge_threshold(usize::MAX), 32768);
        for id in 8192..12288u32 {
            directories.push(format!(r"F:\appended-{id}"));
            lookup.insert(id, &directories).unwrap();
        }
        assert_eq!(lookup.stats().merges, 1);
        for (id, path) in directories.iter().enumerate() {
            assert_eq!(lookup.find(path, &directories), Some(id as u32));
        }
        assert_eq!(lookup.find(r"F:\not-present", &directories), None);
        let paths: &[String] = &[];
        let empty = DirectoryLookup::from_directories(paths, hash, equal).unwrap();
        assert_eq!(empty.find(r"F:\none", paths), None);
    }
}

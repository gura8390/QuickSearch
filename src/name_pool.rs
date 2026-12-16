//! One-time exact filename interning at a fully validated load boundary.
//!
//! The temporary table stores validated old spans and mapped name offsets.
//! No dictionary survives this call,
//! and neither entry order nor any field other than `name_start` is changed.
//! Do not call while NTFS DirectoryName or incremental original-name offsets
//! still refer to the old arena.
use crate::engine::Entry;
use anyhow::{Context, Result, ensure};
use hashbrown::{HashTable, hash_table::Entry as TableEntry};
use std::hash::BuildHasher;

#[derive(Clone, Copy)]
#[repr(C)]
struct InternSpan {
    start: u32,
    len: u32,
    offset: u32,
}

const _: () = assert!(std::mem::size_of::<InternSpan>() == 12);

// Only spans copied after the original Entry passed validation reach here.
// The old arena stays unchanged until after the table is dropped.
fn span_name<'a>(arena: &'a str, span: &InternSpan) -> &'a str {
    let start = span.start as usize;
    &arena[start..start + span.len as usize]
}

/// Return a smaller name pool with explicit growth slack, or `None` when the
/// filename bytes do not shrink. Slack does not change offsets or contents.
///
/// Every entry is retained, including deleted entries. All validation, checked
/// arithmetic and fallible allocation finish before the first entry mutation.
/// An error therefore leaves the complete entry slice unchanged. The caller
/// replaces its old arena only after this function returns `Some`.
pub(crate) fn deduplicate_names_with_spare(
    entries: &mut [Entry],
    arena: &str,
    spare_bytes: usize,
) -> Result<Option<String>> {
    ensure!(
        arena.len() <= u32::MAX as usize && entries.len() <= u32::MAX as usize,
        "名称池或索引条目超过容量上限"
    );
    // Retain std's existing randomized seed source; do not enter ahash's
    // optional runtime RNG / OnceBox initialization path.
    let seed_source = std::collections::hash_map::RandomState::new();
    let hash_builder = ahash::RandomState::with_seeds(
        seed_source.hash_one(0x4e41_4d45_504f_4f30u64),
        seed_source.hash_one(0x4e41_4d45_504f_4f31u64),
        seed_source.hash_one(0x4e41_4d45_504f_4f32u64),
        seed_source.hash_one(0x4e41_4d45_504f_4f33u64),
    );
    let mut spans: HashTable<InternSpan> = HashTable::new();
    let hash_span = |span: &InternSpan| hash_builder.hash_one(span_name(arena, span));
    let mut remap: Vec<u32> = Vec::new();
    remap
        .try_reserve_exact(entries.len())
        .context("内存不足，无法准备文件名偏移提交表")?;
    // Best-effort hint for this temporary map only. On failure, retain the
    // checked incremental growth path so low-uniqueness inputs can still fit.
    if entries.len() >= 1_000_000 {
        let reserve_hint = (entries.len() / 2).min(1_500_000);
        let _ = spans.try_reserve(reserve_hint, hash_span);
    }
    let mut compact_len = 0usize;

    // First pass: validate every old span and assign offsets in first-entry
    // order. Borrowed str equality is exact UTF-8, including original case.
    for entry in entries.iter() {
        let start = entry.name_start as usize;
        let end = start
            .checked_add(entry.name_len as usize)
            .context("名称池文件名边界溢出")?;
        let name = arena.get(start..end).context("名称池文件名边界损坏")?;
        ensure!(
            !name.is_empty()
                && name != "."
                && name != ".."
                && memchr::memchr3(0, b'/', b'\\', name.as_bytes()).is_none(),
            "名称池包含无效文件名"
        );
        // Reserve before acquiring an Entry borrow. A vacant insertion then
        // cannot allocate; occupied entries still need only one lookup.
        if spans.len() == spans.capacity() {
            spans
                .try_reserve(1, hash_span)
                .context("内存不足，无法准备文件名去重表")?;
        }
        let hash = hash_builder.hash_one(name);
        let offset = match spans.entry(
            hash,
            |span| span.len == u32::from(entry.name_len) && span_name(arena, span) == name,
            hash_span,
        ) {
            TableEntry::Occupied(slot) => slot.get().offset,
            TableEntry::Vacant(slot) => {
                let next = compact_len
                    .checked_add(name.len())
                    .context("去重名称池容量溢出")?;
                ensure!(next <= u32::MAX as usize, "去重名称池超过容量上限");
                let offset = compact_len as u32;
                let _ = slot.insert(InternSpan {
                    start: entry.name_start,
                    len: u32::from(entry.name_len),
                    offset,
                });
                compact_len = next;
                offset
            }
        };
        // Exact reservation above covers every entry, including tombstones.
        remap.push(offset);
    }
    // No table lookup is needed while committing. Release old-span records
    // before allocating the new arena, reducing their overlap.
    drop(spans);
    if compact_len >= arena.len() {
        return Ok(None);
    }

    let mut compact = String::new();
    compact
        .try_reserve_exact(
            compact_len
                .checked_add(spare_bytes)
                .context("名称池余量溢出")?,
        )
        .context("内存不足，无法准备去重名称池")?;

    // Second pass: every old span and remapped offset is already validated.
    // First occurrences have the next output offset; repeats point back.
    // Both buffers are reserved before changing the first entry. This commit
    // performs no hashing, allocation or fallible operation and changes no ID.
    for (entry, offset) in entries.iter_mut().zip(remap) {
        let start = entry.name_start as usize;
        let name = &arena[start..start + entry.name_len as usize];
        if compact.len() == offset as usize {
            compact.push_str(name);
        }
        entry.name_start = offset;
    }
    Ok(Some(compact))
}

#[cfg(test)]
fn deduplicate_names(entries: &mut [Entry], arena: &str) -> Result<Option<String>> {
    deduplicate_names_with_spare(entries, arena, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DELETED: u16 = 0x8000;

    fn fixture(names: &[(&str, u16)]) -> (Vec<Entry>, String) {
        let mut arena = String::from("unreferenced-prefix:");
        let entries = names
            .iter()
            .enumerate()
            .map(|(id, (name, attributes))| {
                let start = arena.len() as u32;
                arena.push_str(name);
                Entry {
                    name_start: start,
                    name_len: name.len() as u16,
                    parent: (id as u32).wrapping_mul(7),
                    attributes: *attributes,
                    size: 101 + id as u32 * 13,
                    modified: 1_700_000_000 + id as u32,
                }
            })
            .collect();
        arena.push_str(":unreferenced-suffix");
        (entries, arena)
    }

    fn names_at(entries: &[Entry], arena: &str) -> Vec<String> {
        entries
            .iter()
            .map(|entry| {
                let start = entry.name_start as usize;
                arena[start..start + entry.name_len as usize].to_owned()
            })
            .collect()
    }

    fn snapshot(entries: &[Entry]) -> Vec<(u32, u32, u32, u32, u32, u32)> {
        entries
            .iter()
            .map(|entry| {
                (
                    entry.name_start,
                    u32::from(entry.name_len),
                    entry.parent,
                    u32::from(entry.attributes),
                    entry.size,
                    entry.modified,
                )
            })
            .collect()
    }

    fn assert_same_non_offset_fields(before: &[Entry], after: &[Entry]) {
        assert_eq!(before.len(), after.len());
        for (old, new) in before.iter().zip(after) {
            assert_eq!(
                (
                    old.name_len,
                    old.parent,
                    old.attributes,
                    old.size,
                    old.modified
                ),
                (
                    new.name_len,
                    new.parent,
                    new.attributes,
                    new.size,
                    new.modified
                )
            );
        }
    }

    #[test]
    fn identical_names_share_storage_without_changing_ids_or_metadata() {
        let (mut entries, arena) = fixture(&[
            ("Alpha.txt", 0x20),
            ("中文.txt", 0x10),
            ("Alpha.txt", 0x2),
            ("中文.txt", 0x400),
        ]);
        let before = entries.clone();
        let expected_names = names_at(&entries, &arena);
        let compact = deduplicate_names(&mut entries, &arena).unwrap().unwrap();
        assert_eq!(compact, "Alpha.txt中文.txt");
        assert_eq!(compact.len(), "Alpha.txt中文.txt".len());
        assert_eq!(names_at(&entries, &compact), expected_names);
        assert_same_non_offset_fields(&before, &entries);
        assert_eq!(entries[0].name_start, entries[2].name_start);
        assert_eq!(entries[1].name_start, entries[3].name_start);
        assert_ne!(before[0].name_start, before[2].name_start);
    }

    #[test]
    fn case_unicode_folding_and_normalization_never_merge_different_names() {
        let distinct = [
            "K", "K", "k", "ſ", "s", "S", "é", "e\u{301}", "İ", "i\u{307}", "ß", "ẞ",
        ];
        let mut input: Vec<_> = distinct.iter().map(|name| (*name, 0)).collect();
        input.push(("K", 0));
        let (mut entries, arena) = fixture(&input);
        let before = entries.clone();
        let expected_names = names_at(&entries, &arena);
        let compact = deduplicate_names(&mut entries, &arena).unwrap().unwrap();
        assert_eq!(compact, distinct.concat());
        assert_eq!(names_at(&entries, &compact), expected_names);
        assert_same_non_offset_fields(&before, &entries);
        let starts: std::collections::HashSet<_> = entries[..distinct.len()]
            .iter()
            .map(|entry| entry.name_start)
            .collect();
        assert_eq!(starts.len(), distinct.len());
        assert_eq!(entries[0].name_start, entries[distinct.len()].name_start);
    }

    #[test]
    fn tombstone_only_names_remain_valid_and_can_share_with_live_names() {
        let (mut entries, arena) = fixture(&[
            ("shared.txt", 0x20),
            ("deleted-only.txt", DELETED | 0x20),
            ("shared.txt", DELETED | 0x2),
        ]);
        let before = entries.clone();
        let expected_names = names_at(&entries, &arena);
        let compact = deduplicate_names(&mut entries, &arena).unwrap().unwrap();
        assert_eq!(compact, "shared.txtdeleted-only.txt");
        assert_eq!(names_at(&entries, &compact), expected_names);
        assert_same_non_offset_fields(&before, &entries);
        assert_eq!(entries[0].name_start, entries[2].name_start);
    }

    #[test]
    fn valid_slices_deduplicate_only_equal_names_not_overlapping_substrings() {
        let arena = "xxalphayybetazzalphaqq";
        let mut entries = [(2, 5), (9, 4), (4, 3), (15, 5)].map(|(start, len)| Entry {
            name_start: start,
            name_len: len,
            parent: 7,
            attributes: 0,
            size: 1,
            modified: 2,
        });
        let before = entries;
        let compact = deduplicate_names(&mut entries, arena).unwrap().unwrap();
        assert_eq!(compact, "alphabetapha");
        assert_eq!(entries.map(|entry| entry.name_start), [0, 5, 9, 0]);
        assert_eq!(
            names_at(&entries, &compact),
            ["alpha", "beta", "pha", "alpha"]
        );
        assert_same_non_offset_fields(&before, &entries);
    }

    #[test]
    fn no_gain_or_overlapping_input_never_rewrites_entries() {
        for (arena, spans) in [
            ("leftRIGHT", vec![(4, 5), (0, 4)]),
            ("abc", vec![(0, 3), (1, 2)]),
        ] {
            let mut entries: Vec<_> = spans
                .into_iter()
                .map(|(start, len)| Entry {
                    name_start: start,
                    name_len: len,
                    parent: 0,
                    attributes: 0,
                    size: 3,
                    modified: 4,
                })
                .collect();
            let before = snapshot(&entries);
            assert!(deduplicate_names(&mut entries, arena).unwrap().is_none());
            assert_eq!(snapshot(&entries), before);
        }
    }

    #[test]
    fn invalid_later_span_leaves_every_entry_unchanged() {
        let (valid, arena) = fixture(&[("甲.txt", 0), ("second.txt", DELETED)]);
        for (start, len) in [
            (0, 0),
            (u32::MAX, 1),
            (arena.len() as u32, 1),
            (valid[0].name_start + 1, 1),
            (valid[0].name_start, 1),
        ] {
            let mut entries = valid.clone();
            entries[1].name_start = start;
            entries[1].name_len = len;
            let before = snapshot(&entries);
            assert!(deduplicate_names(&mut entries, &arena).is_err());
            assert_eq!(snapshot(&entries), before, "span {start}+{len}");
        }
    }

    #[test]
    fn invalid_later_filename_including_tombstones_is_transactional() {
        for invalid in [".", "..", "a/b", "a\\b", "a\0b"] {
            let (mut entries, arena) = fixture(&[("valid.txt", 0), (invalid, DELETED)]);
            let before = snapshot(&entries);
            assert!(deduplicate_names(&mut entries, &arena).is_err());
            assert_eq!(snapshot(&entries), before);
        }
    }

    #[test]
    fn canonical_ids_are_original_entry_indices_after_duplicate_gaps() {
        let (mut entries, arena) = fixture(&[
            ("a.txt", 0x20),
            ("a.txt", DELETED),
            ("b.txt", 0x2),
            ("b.txt", 0),
            ("c.txt", 0x10),
            ("a.txt", 0x400),
            ("c.txt", DELETED),
        ]);
        let before = entries.clone();
        let expected_names = names_at(&entries, &arena);
        let compact = deduplicate_names(&mut entries, &arena).unwrap().unwrap();
        assert_eq!(compact, "a.txtb.txtc.txt");
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.name_start)
                .collect::<Vec<_>>(),
            [0, 0, 5, 5, 10, 0, 10]
        );
        assert_eq!(names_at(&entries, &compact), expected_names);
        assert_same_non_offset_fields(&before, &entries);
    }

    #[test]
    fn canonical_ids_survive_growth_and_late_bad_span_is_transactional() {
        const UNIQUE: usize = 257;
        let mut input = Vec::new();
        for id in 0..UNIQUE {
            let name = format!("r-{id:04}.txt");
            assert_eq!(name.len(), 10);
            input.push((name.clone(), 0x20));
            input.push((name, if id % 2 == 0 { DELETED } else { 0x2 }));
        }
        for (id, attributes) in [(0, 0x20), (128, 0x2), (256, DELETED)] {
            input.push((format!("r-{id:04}.txt"), attributes));
        }
        let borrowed: Vec<_> = input
            .iter()
            .map(|(name, attributes)| (name.as_str(), *attributes))
            .collect();
        let (mut entries, arena) = fixture(&borrowed);
        let before = entries.clone();
        let expected_names = names_at(&entries, &arena);
        // This small input does not use the million-entry initial reserve.
        // Repeated growth must preserve first-occurrence offsets despite duplicates.
        let compact = deduplicate_names(&mut entries, &arena).unwrap().unwrap();
        let expected_compact = (0..UNIQUE)
            .map(|id| format!("r-{id:04}.txt"))
            .collect::<Vec<_>>()
            .concat();
        assert_eq!(compact, expected_compact);
        assert_eq!(names_at(&entries, &compact), expected_names);
        for id in 0..UNIQUE {
            assert_eq!(entries[2 * id].name_start, (id * 10) as u32);
            assert_eq!(entries[2 * id + 1].name_start, (id * 10) as u32);
        }
        assert_eq!(
            entries[2 * UNIQUE..]
                .iter()
                .map(|entry| entry.name_start)
                .collect::<Vec<_>>(),
            [0, 1280, 2560]
        );
        assert_same_non_offset_fields(&before, &entries);

        // Independently rebuild old spans, then fail after the real table
        // has grown and handled both duplicate gaps and late lookups.
        let (mut invalid, invalid_arena) = fixture(&borrowed);
        let last = invalid.last_mut().unwrap();
        assert_ne!(last.attributes & DELETED, 0);
        last.name_start = invalid_arena.len() as u32;
        last.name_len = 1;
        let original_snapshot = snapshot(&invalid);
        assert!(deduplicate_names(&mut invalid, &invalid_arena).is_err());
        assert_eq!(snapshot(&invalid), original_snapshot);
    }

    #[test]
    fn empty_index_releases_only_unreferenced_arena_bytes() {
        let mut entries = [];
        assert_eq!(
            deduplicate_names(&mut entries, "unreferenced").unwrap(),
            Some(String::new())
        );
        assert!(deduplicate_names(&mut entries, "").unwrap().is_none());
    }
}

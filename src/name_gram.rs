//! Optional ASCII-name bigram prefilter. Every positive still needs the real
//! matcher. Non-ASCII/invalid names are all-pass, preserving Unicode/phonetics.
use rayon::prelude::*;
use std::ops::Range;

pub(crate) const MAX_BYTES: usize = 32 * 1024 * 1024;
const BLOCK: usize = 64;
const GRAM_BYTES: usize = 2;
const WORD_BYTES: usize = std::mem::size_of::<u64>();

fn folded(byte: u8) -> u8 {
    byte.to_ascii_lowercase()
}

fn gram_bits(pair: &[u8]) -> u64 {
    let value = u32::from(folded(pair[0])) | (u32::from(folded(pair[1])) << 8);
    let mixed = value.wrapping_mul(0x9e37_79b1);
    let mixed = mixed ^ (mixed >> 16);
    (1u64 << (mixed & 63)) | (1u64 << ((mixed >> 6) & 63))
}

/// Eligibility is additionally restricted by query's parsed expression. This
/// function only prepares the exact same folded byte grams as the name table.
pub(crate) fn query_mask(text: &str) -> Option<u64> {
    (text.is_ascii() && text.len() >= GRAM_BYTES).then(|| {
        text.as_bytes()
            .windows(GRAM_BYTES)
            .fold(0, |mask, pair| mask | gram_bits(pair))
    })
}

fn signature(name: Option<&str>) -> u64 {
    let Some(name) = name else {
        return u64::MAX;
    };
    // Broad fallback is deliberate: e.g. Unicode simple-fold aliases, 〇 and
    // extended dictionary characters must survive when phonetics are enabled.
    if !name.is_ascii()
        || name.is_empty()
        || name == "."
        || name == ".."
        || memchr::memchr3(0, b'/', b'\\', name.as_bytes()).is_some()
    {
        return u64::MAX;
    }
    name.as_bytes()
        .windows(GRAM_BYTES)
        .fold(0, |mask, pair| mask | gram_bits(pair))
}

/// Safe in-place 64x64 bit transpose. Input rows are per-entry signatures;
/// output row b is the bitmap of entries containing signature bit b.
fn transpose(rows: &mut [u64; BLOCK]) {
    for (shift, mask) in [
        (1, 0x5555_5555_5555_5555),
        (2, 0x3333_3333_3333_3333),
        (4, 0x0f0f_0f0f_0f0f_0f0f),
        (8, 0x00ff_00ff_00ff_00ff),
        (16, 0x0000_ffff_0000_ffff),
        (32, 0x0000_0000_ffff_ffff),
    ] {
        for row in 0..BLOCK {
            if row & shift == 0 {
                let exchange = ((rows[row] >> shift) ^ rows[row | shift]) & mask;
                rows[row] ^= exchange << shift;
                rows[row | shift] ^= exchange;
            }
        }
    }
}

fn words_for(entries: usize) -> Option<usize> {
    let words = entries.div_ceil(BLOCK).checked_mul(BLOCK)?;
    (words <= MAX_BYTES / WORD_BYTES).then_some(words)
}

#[derive(Debug)]
pub(crate) struct NameGram {
    planes: Vec<u64>,
    len: usize,
}

impl NameGram {
    pub(crate) fn build<'a>(
        len: usize,
        name: impl Fn(usize) -> Option<&'a str> + Sync,
    ) -> Option<Self> {
        let words = words_for(len)?;
        let mut planes = Vec::new();
        // Reserve a finite 128 KiB tail on the first allocation of a large
        // table, avoiding a full 16-32 MiB copy at its first live block.
        // Both the slack and near-quota case remain inside MAX_BYTES.
        let capacity = if words >= 16 * 1024 * 1024 / WORD_BYTES {
            words
                .saturating_add(128 * 1024 / WORD_BYTES)
                .min(MAX_BYTES / WORD_BYTES)
        } else {
            words
        };
        planes.try_reserve_exact(capacity).ok()?;
        if planes.capacity() > MAX_BYTES / WORD_BYTES {
            return None;
        }
        planes.resize(words, 0);
        let fill = |(block, output): (usize, &mut [u64])| {
            // No N-entry signature intermediate. At most one 512-byte block
            // per executing worker exists outside the final allocation.
            let mut rows = [0; BLOCK];
            for (slot, row) in rows.iter_mut().enumerate() {
                let id = block * BLOCK + slot;
                if id < len {
                    *row = signature(name(id));
                }
            }
            transpose(&mut rows);
            output.copy_from_slice(&rows);
        };
        if let Some(pool) = crate::parallel::pool(len) {
            pool.install(|| planes.par_chunks_mut(BLOCK).enumerate().for_each(fill));
        } else {
            planes.chunks_mut(BLOCK).enumerate().for_each(fill);
        }
        Some(Self { planes, len })
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }
    pub(crate) fn capacity_bytes(&self) -> usize {
        self.planes.capacity() * WORD_BYTES
    }

    /// Performs one plane-AND per block, never one whole AND per Entry.
    pub(crate) fn candidate_mask(&self, block: usize, required: u64) -> u64 {
        let Some(start) = block.checked_mul(BLOCK) else {
            return 0;
        };
        if start >= self.len {
            return 0;
        }
        let valid = (self.len - start).min(BLOCK);
        let mut candidates = if valid == BLOCK {
            u64::MAX
        } else {
            (1u64 << valid) - 1
        };
        let mut required = required;
        while required != 0 && candidates != 0 {
            let bit = required.trailing_zeros() as usize;
            candidates &= self.planes[start + bit];
            required &= required - 1;
        }
        candidates
    }

    pub(crate) fn candidates(&self, required: u64, range: Range<usize>) -> CandidateIds<'_> {
        CandidateIds {
            table: self,
            required,
            start: range.start.min(self.len),
            end: range.end.min(self.len),
            block: range.start.min(self.len) / BLOCK,
            bits: 0,
            bits_base: 0,
        }
    }

    fn write_row(&mut self, id: usize, value: u64) {
        let start = id / BLOCK * BLOCK;
        let slot = 1u64 << (id % BLOCK);
        for bit in 0..BLOCK {
            let plane = &mut self.planes[start + bit];
            *plane = (*plane & !slot) | if value & (1u64 << bit) != 0 { slot } else { 0 };
        }
    }

    pub(crate) fn update(&mut self, id: usize, name: Option<&str>) -> bool {
        if id >= self.len {
            return false;
        }
        self.write_row(id, signature(name));
        true
    }

    /// False disables this optional cache; existing Index records stay valid.
    pub(crate) fn append(&mut self, name: Option<&str>) -> bool {
        let Some(new_len) = self.len.checked_add(1) else {
            return false;
        };
        let Some(words) = words_for(new_len) else {
            return false;
        };
        if words > self.planes.capacity() {
            let step = (self.planes.capacity() / 8)
                .clamp(BLOCK, 1024 * 1024 / WORD_BYTES)
                .next_multiple_of(BLOCK);
            let target = self
                .planes
                .capacity()
                .saturating_add(step)
                .max(words)
                .min(MAX_BYTES / WORD_BYTES);
            if self
                .planes
                .try_reserve_exact(target - self.planes.len())
                .is_err()
                || self.planes.capacity() > MAX_BYTES / WORD_BYTES
            {
                return false;
            }
        }
        self.planes.resize(words, 0);
        self.write_row(self.len, signature(name));
        self.len = new_len;
        true
    }
}

pub(crate) struct CandidateIds<'a> {
    table: &'a NameGram,
    required: u64,
    start: usize,
    end: usize,
    block: usize,
    bits: u64,
    bits_base: usize,
}

impl Iterator for CandidateIds<'_> {
    type Item = usize;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.bits != 0 {
                let slot = self.bits.trailing_zeros() as usize;
                self.bits &= self.bits - 1;
                return Some(self.bits_base + slot);
            }
            let base = self.block * BLOCK;
            if base >= self.end || self.start >= self.end {
                return None;
            }
            let mut bits = self.table.candidate_mask(self.block, self.required);
            let lower = self.start.saturating_sub(base).min(BLOCK);
            let upper = (self.end - base).min(BLOCK);
            if lower != 0 {
                bits &= u64::MAX << lower;
            }
            if upper != BLOCK {
                bits &= (1u64 << upper) - 1;
            }
            self.bits = bits;
            self.bits_base = base;
            self.block += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transpose_preserves_all_single_bits_and_random_rows() {
        for row in 0..BLOCK {
            for bit in 0..BLOCK {
                let mut input = [0; BLOCK];
                input[row] = 1u64 << bit;
                transpose(&mut input);
                assert_eq!(input[bit], 1u64 << row);
                assert_eq!(input.iter().map(|word| word.count_ones()).sum::<u32>(), 1);
            }
        }
        let mut random = [0; BLOCK];
        let mut state = 0x9d37_01cd_e001_b2e4u64;
        for row in &mut random {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            *row = state;
        }
        let original = random;
        transpose(&mut random);
        for (row, input) in original.iter().enumerate() {
            for (bit, plane) in random.iter().enumerate() {
                assert_eq!((input >> bit) & 1, (plane >> row) & 1);
            }
        }
    }

    #[test]
    fn all_literal_substrings_survive_folding_and_non_ascii_is_all_pass() {
        let names = [
            "Config-Main.TXT",
            "abcabcabc",
            "xy",
            "",
            "中文〇𠀀",
            "ſKİ",
            ".",
            "bad/name",
        ];
        let table = NameGram::build(names.len(), |id| Some(names[id])).unwrap();
        for (id, name) in names.iter().enumerate().take(3) {
            for length in GRAM_BYTES..=name.len() {
                for needle in name.as_bytes().windows(length) {
                    let text = std::str::from_utf8(needle).unwrap().to_ascii_uppercase();
                    let mask = query_mask(&text).unwrap();
                    assert!(
                        table
                            .candidates(mask, 0..names.len())
                            .any(|candidate| candidate == id)
                    );
                }
            }
        }
        for needle in ["config", "unrelated", "xxx"] {
            let ids: Vec<_> = table
                .candidates(query_mask(needle).unwrap(), 0..names.len())
                .collect();
            for id in [3, 4, 5, 6, 7] {
                assert!(ids.contains(&id));
            }
        }
        for needle in ["", "a", "中文", "aKb"] {
            assert!(query_mask(needle).is_none());
        }
    }

    #[test]
    fn arbitrary_ranges_padding_and_slot_updates_preserve_the_row_oracle() {
        let mut names: Vec<String> = (0..129)
            .map(|id| format!("initial-{id:03}-config.txt"))
            .collect();
        let mut table = NameGram::build(names.len(), |id| Some(names[id].as_str())).unwrap();
        names[63] = "renamed-中文.txt".into();
        assert!(table.update(63, Some(&names[63])));
        names[64] = "entirely-different.PDF".into();
        assert!(table.update(64, Some(&names[64])));
        for name in ["new-after-padding.txt", "追加.txt"] {
            assert!(table.append(Some(name)));
            names.push(name.into());
        }
        let required = query_mask("CONFIG").unwrap();
        for start in [0, 1, 63, 64, 65, 127, 128, 129, 131, 999] {
            for end in [0, 1, 63, 64, 65, 127, 128, 129, 131, 999] {
                let actual: Vec<_> = table.candidates(required, start..end).collect();
                let expected: Vec<_> = (start.min(names.len())..end.min(names.len()))
                    .filter(|&id| signature(Some(&names[id])) & required == required)
                    .collect();
                assert_eq!(actual, expected, "{start}..{end}");
            }
        }
        assert_eq!(table.candidate_mask(usize::MAX, required), 0);
        assert_eq!(table.candidates(0, 0..999).count(), names.len());
        assert!(!table.update(names.len(), Some("bad")));
    }

    #[test]
    fn large_cache_first_live_blocks_keep_storage_and_unicode_candidates() {
        let initial = 16 * 1024 * 1024 / WORD_BYTES;
        let mut table = NameGram::build(initial, |_| Some("base.txt")).unwrap();
        let pointer = table.planes.as_ptr();
        let before = table.capacity_bytes();
        let tail = (table.planes.capacity() - table.planes.len()) / BLOCK * BLOCK;
        assert!(tail >= 128 * 1024 / WORD_BYTES);
        for _ in 0..tail {
            assert!(table.append(Some("中文.txt")));
        }
        assert_eq!(table.planes.as_ptr(), pointer);
        assert_eq!(table.capacity_bytes(), before);
        assert!(before <= MAX_BYTES);
        // The next real block crosses the initial tail. Preserve the existing
        // bounded append policy and all previously written Unicode rows.
        assert!(table.append(Some("跨界.txt")));
        assert!(table.capacity_bytes() > before);
        assert!(table.capacity_bytes() - before <= 1024 * 1024);
        let required = query_mask("zz").unwrap();
        assert_eq!(
            table
                .candidates(required, initial..initial + tail + 1)
                .collect::<Vec<_>>(),
            (initial..initial + tail + 1).collect::<Vec<_>>()
        );
    }

    #[test]
    fn budget_rejection_is_before_allocation_and_append_growth_is_bounded() {
        assert_eq!(words_for(usize::MAX), None);
        assert!(NameGram::build(MAX_BYTES / WORD_BYTES + 1, |_| Some("unused")).is_none());
        let mut table = NameGram::build(64, |_| Some("config.txt")).unwrap();
        for _ in 0..3000 {
            let before = table.capacity_bytes();
            assert!(table.append(Some("another-file.txt")));
            assert!(table.capacity_bytes() - before <= 1024 * 1024);
        }
        assert!(table.capacity_bytes() <= MAX_BYTES);
    }
}

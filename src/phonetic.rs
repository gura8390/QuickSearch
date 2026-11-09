//! Xiaohe double-pinyin and initial matching over the pinned MIT-licensed
//! pinyin 0.11.0 character dictionary, with plain and heteronym features.
//!
//! The existing literal matcher remains authoritative. This matcher only adds
//! matches containing at least one pronunciation substitution. Three separate
//! channels are unioned: complete Xiaohe syllables, ordinary pinyin initials,
//! and Xiaohe initial keys. Channels do not mix within one match. Raw characters
//! may occur between substituted Han characters, preserving separators and the
//! case setting of actual ASCII filename characters. Pronunciation keys are
//! case independent; Chinese characters themselves have no letter case.

use anyhow::{Context, Result};
use pinyin::ToPinyinMulti;
use regex::Regex;
use std::{collections::HashMap, sync::Arc};

const ALPHABET: usize = 26;
const CODE_WORDS: usize = (ALPHABET * ALPHABET).div_ceil(64);
const RAW: u8 = 1;
const CONVERTED: u8 = 2;

/// A two-key Xiaohe spelling for an ordinary, toneless Mandarin syllable.
/// Rare syllabic m/n/ng/hm/hng and ê have no rule in the official keymap;
/// they retain literal matching and any available ordinary initial channel.
/// No invented full-syllable mapping is returned for these spellings.
pub fn xiaohe_code(plain: &str) -> Option<[u8; 2]> {
    let zero = match plain {
        "a" => Some(*b"aa"),
        "e" => Some(*b"ee"),
        "o" => Some(*b"oo"),
        "ai" | "ei" | "ao" | "ou" | "an" | "en" | "er" => {
            Some([plain.as_bytes()[0], plain.as_bytes()[1]])
        }
        "ang" => Some(*b"ah"),
        "eng" => Some(*b"eg"),
        "ong" => Some(*b"os"),
        _ => None,
    };
    if zero.is_some() {
        return zero;
    }
    let (initial, final_part) = if let Some(rest) = plain.strip_prefix("zh") {
        (b'v', rest)
    } else if let Some(rest) = plain.strip_prefix("ch") {
        (b'i', rest)
    } else if let Some(rest) = plain.strip_prefix("sh") {
        (b'u', rest)
    } else {
        let first = *plain.as_bytes().first()?;
        if !b"bpmfdtnlgkhjqxrzcsyw".contains(&first) {
            return None;
        }
        (first, &plain[1..])
    };
    let final_key = match final_part {
        "a" => b'a',
        "o" => b'o',
        "e" => b'e',
        "i" => b'i',
        "u" => b'u',
        "ü" | "v" => b'v',
        "iu" => b'q',
        "ei" => b'w',
        "uan" | "üan" | "van" => b'r',
        "ue" | "üe" | "ve" => b't',
        "un" | "ün" | "vn" => b'y',
        "uo" => b'o',
        "ie" => b'p',
        "ong" | "iong" => b's',
        "ai" => b'd',
        "en" => b'f',
        "eng" => b'g',
        "ang" => b'h',
        "an" => b'j',
        "ing" | "uai" => b'k',
        "iang" | "uang" => b'l',
        "ou" => b'z',
        "ia" | "ua" => b'x',
        "ao" => b'c',
        "ui" => b'v',
        "in" => b'b',
        "iao" => b'n',
        "ian" => b'm',
        _ => return None,
    };
    Some([initial, final_key])
}

/// Fixed-size alternatives for one source character, not all pronunciations of
/// a word. Duplicate tones/readings naturally collapse into the same bits.
/// It is safe to memoize this immutable value by Unicode scalar in a bounded
/// per-index lexicon later; it is independent of paths, IDs, and filename case.
#[derive(Clone, Debug, Default)]
pub struct Pronunciations {
    codes: [u64; CODE_WORDS],
    ordinary_initials: u32,
    xiaohe_initials: u32,
}

impl Pronunciations {
    pub fn for_char(ch: char) -> Option<Self> {
        let readings = ch.to_pinyin_multi()?;
        let mut result = Self::default();
        for reading in readings {
            let plain = reading.plain();
            if let Some(first) = plain.bytes().next().filter(u8::is_ascii_lowercase) {
                result.ordinary_initials |= 1 << (first - b'a');
            }
            if let Some(code) = xiaohe_code(plain) {
                result.insert_code(code);
                // The published Rime Xiaohe scheme also derives jqxy+v from
                // jqxy+u. Preserve both accepted keys for the same reading;
                // actual ASCII source characters still obey case_sensitive.
                if matches!(plain, "ju" | "qu" | "xu" | "yu") {
                    result.insert_code([code[0], b'v']);
                }
            }
        }
        Some(result)
    }

    fn insert_code(&mut self, code: [u8; 2]) {
        let index = code_index(code);
        self.codes[index / 64] |= 1 << (index % 64);
        self.xiaohe_initials |= 1 << (code[0] - b'a');
    }

    fn contains_code(&self, code: [u8; 2]) -> bool {
        let index = code_index(code);
        self.codes[index / 64] & (1 << (index % 64)) != 0
    }
}

fn code_index(code: [u8; 2]) -> usize {
    usize::from(code[0] - b'a') * ALPHABET + usize::from(code[1] - b'a')
}

/// Query-local transition positions, shared by all workers. Progress p is bit
/// p, including progress zero, so an ASCII query of at most 63 bytes fits.
#[derive(Clone, Debug)]
struct AsciiBitPattern {
    raw: [u64; 128],
    initials: [u64; ALPHABET],
    pairs: [u64; ALPHABET * ALPHABET],
    accept: u64,
    case_sensitive: bool,
}

impl AsciiBitPattern {
    fn new(text: &str, case_sensitive: bool) -> Option<Self> {
        if !text.is_ascii()
            || !(1..=63).contains(&text.len())
            || !text.bytes().any(|byte| byte.is_ascii_alphabetic())
        {
            return None;
        }
        let mut result = Self {
            raw: [0; 128],
            initials: [0; ALPHABET],
            pairs: [0; ALPHABET * ALPHABET],
            accept: 1u64 << text.len(),
            case_sensitive,
        };
        for (position, byte) in text.bytes().enumerate() {
            let bit = 1u64 << position;
            result.raw[usize::from(byte)] |= bit;
            if !case_sensitive {
                result.raw[usize::from(byte.to_ascii_lowercase())] |= bit;
                result.raw[usize::from(byte.to_ascii_uppercase())] |= bit;
            }
            if byte.is_ascii_alphabetic() {
                result.initials[usize::from(byte.to_ascii_lowercase() - b'a')] |= bit;
            }
        }
        for (position, pair) in text.as_bytes().windows(2).enumerate() {
            if pair[0].is_ascii_alphabetic() && pair[1].is_ascii_alphabetic() {
                let code = [pair[0].to_ascii_lowercase(), pair[1].to_ascii_lowercase()];
                result.pairs[code_index(code)] |= 1u64 << position;
            }
        }
        Some(result)
    }

    fn raw_mask(&self, ch: char) -> u64 {
        if ch.is_ascii() {
            self.raw[ch as usize]
        } else if !self.case_sensitive {
            // The existing full-Unicode oracle verifies these are the only
            // non-ASCII simple-fold equivalents of ASCII in locked regex.
            match ch {
                'K' => self.raw[usize::from(b'k')],
                'ſ' => self.raw[usize::from(b's')],
                _ => 0,
            }
        } else {
            0
        }
    }

    fn initial_mask(&self, mut bits: u32) -> u64 {
        let mut positions = 0;
        while bits != 0 {
            if let Some(mask) = self.initials.get(bits.trailing_zeros() as usize) {
                positions |= *mask;
            }
            bits &= bits - 1;
        }
        positions
    }

    fn pronunciation_masks(&self, readings: &Pronunciations) -> (u64, u64, u64) {
        let mut full = 0;
        for (word, &codes) in readings.codes.iter().enumerate() {
            let mut codes = codes;
            while codes != 0 {
                let code = word * 64 + codes.trailing_zeros() as usize;
                if let Some(mask) = self.pairs.get(code) {
                    full |= *mask;
                }
                codes &= codes - 1;
            }
        }
        (
            full,
            self.initial_mask(readings.ordinary_initials),
            self.initial_mask(readings.xiaohe_initials),
        )
    }

    fn is_match(&self, source: &str) -> bool {
        if source.is_ascii() {
            return false;
        }
        let (mut raw, mut full, mut ordinary, mut xiaohe) = (0u64, 0u64, 0u64, 0u64);
        for ch in source.chars() {
            let raw_mask = self.raw_mask(ch);
            let (full_mask, ordinary_mask, xiaohe_mask) = if ch.is_ascii() {
                (0, 0, 0)
            } else if let Some(readings) = Pronunciations::for_char(ch) {
                self.pronunciation_masks(&readings)
            } else {
                (0, 0, 0)
            };
            let start = raw | 1;
            // All right-hand sides read old states. Converted channels only
            // read themselves and the common raw-only state, never each other.
            (raw, full, ordinary, xiaohe) = (
                (start & raw_mask) << 1,
                ((full & raw_mask) << 1) | (((start | full) & full_mask) << 2),
                ((ordinary & raw_mask) << 1) | (((start | ordinary) & ordinary_mask) << 1),
                ((xiaohe & raw_mask) << 1) | (((start | xiaohe) & xiaohe_mask) << 1),
            );
            // Full syllables jump two positions in one source-character step.
            // Position masks exclude the accept bit, so m=63 needs no <<64.
            if (full | ordinary | xiaohe) & self.accept != 0 {
                return true;
            }
        }
        false
    }
}

#[derive(Clone, Debug)]
struct QueryUnit {
    literal: char,
    key: Option<u8>,
    folded_literal: Option<Arc<Regex>>,
}

impl QueryUnit {
    fn raw_matches(&self, source: char, case_sensitive: bool) -> bool {
        if source == self.literal {
            return true;
        }
        if case_sensitive {
            return false;
        }
        if source.is_ascii() && self.literal.is_ascii() {
            return source.eq_ignore_ascii_case(&self.literal);
        }
        // A caseless source scalar (including Han) cannot be a different member
        // of a Unicode case-fold class. Avoid running a regex for every Han.
        if source.to_lowercase().eq(source.to_uppercase()) {
            return false;
        }
        self.folded_literal.as_ref().is_some_and(|regex| {
            let mut buffer = [0; 4];
            regex.is_match(source.encode_utf8(&mut buffer))
        })
    }
}

/// Prepared once per plain literal term. No wildcard/regex/ext/path-prefix
/// parsing occurs here; the query parser decides which terms may use it.
#[derive(Clone, Debug)]
pub struct PhoneticPattern {
    units: Vec<QueryUnit>,
    case_sensitive: bool,
    can_substitute: bool,
    ascii_bits: Option<Arc<AsciiBitPattern>>,
}

impl PhoneticPattern {
    pub fn new(text: &str, case_sensitive: bool) -> Result<Self> {
        let mut units = Vec::with_capacity(text.chars().count());
        let mut folded_literals: HashMap<char, Arc<Regex>> = HashMap::new();
        for literal in text.chars() {
            let folded_literal = if !case_sensitive
                && !literal.to_lowercase().eq(literal.to_uppercase())
                // The only non-ASCII simple-fold equivalents of ASCII in the
                // existing regex-syntax version are K/Kelvin and S/long-s.
                && (!literal.is_ascii() || matches!(literal, 'k' | 'K' | 's' | 'S'))
            {
                let folded = if let Some(existing) = folded_literals.get(&literal) {
                    existing.clone()
                } else {
                    let prepared = Arc::new(
                        Regex::new(&format!(
                            r"\A(?i:{})\z",
                            regex::escape(&literal.to_string())
                        ))
                        .context("无法准备中文拼音检索条件")?,
                    );
                    folded_literals.insert(literal, prepared.clone());
                    prepared
                };
                Some(folded)
            } else {
                None
            };
            units.push(QueryUnit {
                literal,
                key: literal
                    .is_ascii_alphabetic()
                    .then_some((literal as u8).to_ascii_lowercase()),
                folded_literal,
            });
        }
        let can_substitute = units.iter().any(|unit| unit.key.is_some());
        Ok(Self {
            units,
            case_sensitive,
            can_substitute,
            ascii_bits: AsciiBitPattern::new(text, case_sensitive).map(Arc::new),
        })
    }

    /// Complete source-character/syllable boundaries are required on both
    /// ends. Thus chen=if does not match the single final key f or cross-boundary
    /// fi; single-key c/i work through the two explicit initial channels.
    ///
    /// Short ASCII terms use bit progress states. Long/Unicode terms and custom
    /// callbacks retain the original Vec NFA without sharing its state logic.
    pub fn is_match(&self, source: &str, scratch: &mut PhoneticScratch) -> bool {
        if let Some(pattern) = &self.ascii_bits {
            return pattern.is_match(source);
        }
        self.is_match_with(source, scratch, Pronunciations::for_char)
    }

    /// The lookup callback must return the same complete alternatives as
    /// Pronunciations::for_char; allocation/cache misses may fall back to it.
    /// This leaves cache construction and its actual memory accounting with
    /// Index rather than keeping an unbounded process-global dictionary.
    pub fn is_match_with<F>(
        &self,
        source: &str,
        scratch: &mut PhoneticScratch,
        mut lookup: F,
    ) -> bool
    where
        F: FnMut(char) -> Option<Pronunciations>,
    {
        if !self.can_substitute || source.is_ascii() {
            return false;
        }
        for state in &mut scratch.channels {
            state.reset(self.units.len());
        }
        for ch in source.chars() {
            let readings = if ch.is_ascii() { None } else { lookup(ch) };
            for (mode, state) in scratch.channels.iter_mut().enumerate() {
                if state.advance(self, ch, readings.as_ref(), mode) {
                    return true;
                }
            }
        }
        false
    }
}

/// At most O(query character count) states, independent of the number of
/// pronunciation combinations. Reuse one scratch per worker, never per entry.
#[derive(Default)]
pub struct PhoneticScratch {
    channels: [StateSet; 3],
}

#[derive(Default)]
struct StateSet {
    current_flags: Vec<u8>,
    next_flags: Vec<u8>,
    current_offsets: Vec<usize>,
    next_offsets: Vec<usize>,
}

impl StateSet {
    fn reset(&mut self, query_length: usize) {
        for offset in self.current_offsets.drain(..) {
            self.current_flags[offset] = 0;
        }
        for offset in self.next_offsets.drain(..) {
            self.next_flags[offset] = 0;
        }
        self.current_flags.resize(query_length + 1, 0);
        self.next_flags.resize(query_length + 1, 0);
    }

    fn emit(&mut self, offset: usize, flags: u8) {
        if self.next_flags[offset] == 0 {
            self.next_offsets.push(offset);
        }
        self.next_flags[offset] |= flags;
    }

    fn advance(
        &mut self,
        pattern: &PhoneticPattern,
        source: char,
        readings: Option<&Pronunciations>,
        mode: usize,
    ) -> bool {
        // New matches begin only at a source character boundary, never at the
        // second key of a Han syllable or halfway through its UTF-8 encoding.
        if self.current_flags[0] == 0 {
            self.current_offsets.push(0);
        }
        self.current_flags[0] |= RAW;
        for i in 0..self.current_offsets.len() {
            let offset = self.current_offsets[i];
            let flags = self.current_flags[offset];
            let Some(unit) = pattern.units.get(offset) else {
                continue;
            };
            if unit.raw_matches(source, pattern.case_sensitive) {
                self.emit(offset + 1, flags);
            }
            let Some(readings) = readings else {
                continue;
            };
            match mode {
                0 => {
                    if let (Some(first), Some(second)) = (
                        unit.key,
                        pattern.units.get(offset + 1).and_then(|next| next.key),
                    ) && readings.contains_code([first, second])
                    {
                        self.emit(offset + 2, CONVERTED);
                    }
                }
                1 | 2 => {
                    let initials = if mode == 1 {
                        readings.ordinary_initials
                    } else {
                        readings.xiaohe_initials
                    };
                    if unit
                        .key
                        .is_some_and(|key| initials & (1 << (key - b'a')) != 0)
                    {
                        self.emit(offset + 1, CONVERTED);
                    }
                }
                _ => unreachable!("fixed three-channel phonetic matcher"),
            }
        }
        let found = self.next_flags[pattern.units.len()] & CONVERTED != 0;
        for offset in self.current_offsets.drain(..) {
            self.current_flags[offset] = 0;
        }
        std::mem::swap(&mut self.current_flags, &mut self.next_flags);
        std::mem::swap(&mut self.current_offsets, &mut self.next_offsets);
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn short_words(alphabet: &[&str], depth: usize) -> Vec<String> {
        let mut words = vec![String::new()];
        let mut frontier = vec![String::new()];
        for _ in 0..depth {
            let mut next = Vec::new();
            for prefix in frontier {
                for token in alphabet {
                    next.push(prefix.clone() + token);
                }
            }
            words.extend(next.iter().cloned());
            frontier = next;
        }
        words
    }

    fn next_random(state: &mut u64) -> usize {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state as usize
    }

    #[test]
    fn ascii_bit_states_equal_legacy_nfa_for_exhaustive_short_inputs() {
        let queries = short_words(&["i", "f", "c", "_"], 3);
        let sources = short_words(&["陈", "i", "f", "_"], 4);
        let mut fast_scratch = PhoneticScratch::default();
        let mut oracle_scratch = PhoneticScratch::default();
        for sensitive in [true, false] {
            for query in &queries {
                let pattern = PhoneticPattern::new(query, sensitive).unwrap();
                for source in &sources {
                    assert_eq!(
                        pattern.is_match(source, &mut fast_scratch),
                        pattern.is_match_with(
                            source,
                            &mut oracle_scratch,
                            Pronunciations::for_char
                        ),
                        "query={query:?} source={source:?} sensitive={sensitive}"
                    );
                }
            }
        }
    }

    #[test]
    fn ascii_bit_states_randomized_and_independent_transcription_goldens() {
        let mut seed = 0x8c21_97de_5a13_6b4fu64;
        let first_alphabet = b"ifcIvVqQseSkKaAzZ";
        let query_alphabet = b"ifcIvVqQseSkKaA09_-. ";
        let sources = [
            "陈", "趁", "重", "行", "女", "吕", "居", "阿", "昂", "可", "Σ", "K", "ſ", "🙂", "I",
            "f", "C", "k", "s", "0", "9", "_", ".", "-", " ",
        ];
        let mut fast_scratch = PhoneticScratch::default();
        let mut oracle_scratch = PhoneticScratch::default();
        for sample in 0..3000 {
            let length = 1 + next_random(&mut seed) % 18;
            let mut query =
                char::from(first_alphabet[next_random(&mut seed) % first_alphabet.len()])
                    .to_string();
            for _ in 1..length {
                query.push(char::from(
                    query_alphabet[next_random(&mut seed) % query_alphabet.len()],
                ));
            }
            let mut source = String::new();
            for _ in 0..next_random(&mut seed) % 15 {
                source.push_str(sources[next_random(&mut seed) % sources.len()]);
            }
            let pattern = PhoneticPattern::new(&query, sample % 2 == 0).unwrap();
            assert!(pattern.ascii_bits.is_some());
            assert_eq!(
                pattern.is_match(&source, &mut fast_scratch),
                pattern.is_match_with(&source, &mut oracle_scratch, Pronunciations::for_char),
                "sample={sample} query={query:?} source={source:?}"
            );
        }

        // Independent, explicit spellings generate positive cases as well as
        // the mostly-negative random strings; no production mapping is used.
        let han = [
            ("陈", ["if", "c", "i"]),
            ("趁", ["if", "c", "i"]),
            ("重", ["is", "c", "i"]),
            ("张", ["vh", "z", "v"]),
            ("居", ["jv", "j", "j"]),
            ("女", ["nv", "n", "n"]),
            ("吕", ["lv", "l", "l"]),
            ("阿", ["aa", "a", "a"]),
        ];
        let ascii = ["R", "e", "p", "7", "_", "-", "."];
        for mode in 0..3 {
            for sample in 0..256 {
                let sensitive = sample % 2 == 0;
                let mut source = String::from("🙂.陈");
                let mut query = han[0].1[mode].to_owned();
                for _ in 0..7 {
                    if next_random(&mut seed).is_multiple_of(2) {
                        let (ch, spellings) = han[next_random(&mut seed) % han.len()];
                        source.push_str(ch);
                        let spelling = spellings[mode];
                        if next_random(&mut seed).is_multiple_of(2) {
                            query.push_str(&spelling.to_ascii_uppercase());
                        } else {
                            query.push_str(spelling);
                        }
                    } else {
                        let text = ascii[next_random(&mut seed) % ascii.len()];
                        source.push_str(text);
                        if !sensitive && next_random(&mut seed).is_multiple_of(2) {
                            query.push_str(&text.to_ascii_lowercase());
                        } else {
                            query.push_str(text);
                        }
                    }
                }
                source.push_str(".🙂");
                let pattern = PhoneticPattern::new(&query, sensitive).unwrap();
                assert!(pattern.ascii_bits.is_some());
                assert!(
                    pattern.is_match(&source, &mut fast_scratch),
                    "mode={mode} {query:?} / {source:?}"
                );
                assert!(
                    pattern.is_match_with(&source, &mut oracle_scratch, Pronunciations::for_char),
                    "oracle mode={mode} {query:?} / {source:?}"
                );
            }
        }
    }

    #[test]
    fn ascii_bit_accept_bit_63_fallbacks_and_custom_callbacks_remain_independent() {
        let cases = [
            ("c".to_owned(), "陈".to_owned(), true, true, true),
            ("if".to_owned(), "陈".to_owned(), true, true, true),
            (
                format!("{}if", "A".repeat(61)),
                format!("{}陈", "A".repeat(61)),
                true,
                true,
                true,
            ),
            (
                format!("if{}", "A".repeat(61)),
                format!("陈{}", "A".repeat(61)),
                true,
                true,
                true,
            ),
            (
                format!("A{}", "if".repeat(31)),
                format!("A{}", "陈".repeat(31)),
                true,
                true,
                true,
            ),
            ("c".repeat(63), "陈".repeat(63), true, true, true),
            ("i".repeat(63), "陈".repeat(63), true, true, true),
            (
                format!("{}f", "A".repeat(62)),
                format!("{}陈", "A".repeat(62)),
                true,
                true,
                false,
            ),
            (
                format!("{}fi", "A".repeat(61)),
                format!("{}陈", "A".repeat(61)),
                true,
                true,
                false,
            ),
            (
                format!("{}if", "k".repeat(61)),
                format!("{}陈", "K".repeat(61)),
                false,
                true,
                true,
            ),
            (
                format!("{}if", "s".repeat(61)),
                format!("{}陈", "ſ".repeat(61)),
                false,
                true,
                true,
            ),
            (
                format!("{}if", "k".repeat(61)),
                format!("{}陈", "K".repeat(61)),
                true,
                true,
                false,
            ),
            (
                format!("{}if", "A".repeat(62)),
                format!("{}陈", "A".repeat(62)),
                true,
                false,
                true,
            ),
            ("c".repeat(64), "陈".repeat(64), true, false, true),
            ("陈if".to_owned(), "陈趁".to_owned(), true, false, true),
            ("if-if09".to_owned(), "陈-陈09".to_owned(), true, true, true),
            ("ifif".to_owned(), "陈🙂陈".to_owned(), false, true, false),
            ("09_.".to_owned(), "陈09_.".to_owned(), false, false, false),
        ];
        let mut scratch = PhoneticScratch::default();
        let mut oracle = PhoneticScratch::default();
        for _ in 0..3 {
            for (query, source, sensitive, fast, expected) in &cases {
                let pattern = PhoneticPattern::new(query, *sensitive).unwrap();
                assert_eq!(pattern.ascii_bits.is_some(), *fast, "{query:?}");
                assert_eq!(
                    pattern.is_match(source, &mut scratch),
                    *expected,
                    "{query:?} / {source:?}"
                );
                assert_eq!(
                    pattern.is_match_with(source, &mut oracle, Pronunciations::for_char),
                    *expected,
                    "legacy {query:?} / {source:?}"
                );
            }
        }
        let pattern = PhoneticPattern::new("ifif", true).unwrap();
        assert!(pattern.is_match("陈陈", &mut scratch));
        let mut calls = 0;
        assert!(pattern.is_match_with("陈陈", &mut scratch, |ch| {
            calls += 1;
            Pronunciations::for_char(ch)
        }));
        assert_eq!(calls, 2);
        assert!(!pattern.is_match_with("陈陈", &mut scratch, |_| None));
        assert!(pattern.is_match("陈陈", &mut scratch));
    }

    fn matches(query: &str, source: &str, sensitive: bool) -> bool {
        PhoneticPattern::new(query, sensitive)
            .unwrap()
            .is_match(source, &mut PhoneticScratch::default())
    }

    #[test]
    fn official_keymap_and_zero_initial_golden() {
        for (plain, code) in [
            ("chen", "if"),
            ("chun", "iy"),
            ("zhang", "vh"),
            ("shuang", "ul"),
            ("liu", "lq"),
            ("xiong", "xs"),
            ("lü", "lv"),
            ("nü", "nv"),
            ("lüe", "lt"),
            ("jue", "jt"),
            ("yuan", "yr"),
            ("a", "aa"),
            ("e", "ee"),
            ("o", "oo"),
            ("ai", "ai"),
            ("en", "en"),
            ("er", "er"),
            ("ang", "ah"),
            ("eng", "eg"),
        ] {
            assert_eq!(
                xiaohe_code(plain).as_ref().map(|x| &x[..]),
                Some(code.as_bytes()),
                "{plain}"
            );
        }
        for unknown in ["", "m", "n", "ng", "hm", "hng", "ê", "garbage"] {
            assert_eq!(xiaohe_code(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn requested_examples_and_complete_syllable_boundaries() {
        for source in ["陈", "趁", "辰", "陈.txt", "目录/陈.txt"] {
            assert!(matches("if", source, false), "{source}");
        }
        for query in ["ifif", "cc", "ii", "陈if", "if趁"] {
            assert!(matches(query, "陈趁", false), "{query}");
        }
        assert!(matches("c", "陈", false));
        assert!(matches("i", "陈", false));
        assert!(!matches("f", "陈", false));
        assert!(!matches("fi", "陈陈", false));
        assert!(!matches("ifc", "陈陈", false)); // no full/initial mixing
        assert!(!matches("ci", "陈陈", false)); // no initial-channel mixing
        assert!(!matches("ifif", "陈_陈", false));
    }

    #[test]
    fn all_dictionary_readings_without_word_context_guessing() {
        for query in ["vs", "is", "ts", "z", "c", "t", "v", "i"] {
            assert!(matches(query, "重", false), "{query}");
        }
        for query in ["xk", "hh", "hg", "x", "h"] {
            assert!(matches(query, "行", false), "{query}");
        }
        assert!(matches("lv", "吕", false));
        assert!(matches("nv", "女", false));
        assert!(matches("aa", "阿", false));
        assert!(matches("ee", "阿", false));
        for (source, canonical, compatible) in [
            ("居", "ju", "jv"),
            ("区", "qu", "qv"),
            ("虚", "xu", "xv"),
            ("于", "yu", "yv"),
        ] {
            assert!(matches(canonical, source, false));
            assert!(matches(compatible, source, false));
        }
    }

    #[test]
    fn mixed_ascii_preserves_actual_case_and_separators() {
        assert!(matches("ifReport_2026", "陈Report_2026.txt", true));
        assert!(matches("IFReport_2026", "陈Report_2026.txt", true));
        assert!(!matches("ifreport_2026", "陈Report_2026.txt", true));
        assert!(matches("ifreport_2026", "陈Report_2026.txt", false));
        assert!(!matches("ifReport2026", "陈Report_2026.txt", false));
        assert!(!matches("ifreport", "ifReport.txt", true)); // raw matcher owns ASCII
        assert!(!matches("ifreport", "ifReport.txt", false));
        assert!(matches("σif", "Σ陈", false));
        assert!(!matches("σif", "Σ陈", true));
        assert!(matches("sif", "ſ陈", false));
        assert!(matches("kif", "K陈", false));
        assert!(!matches("sif", "ſ陈", true));
    }

    #[test]
    fn paths_unknown_scalars_and_reused_scratch_do_not_drop_boundaries() {
        assert!(matches(r"if\vh", r"C:\陈\张.txt", false));
        assert!(!matches("ifvh", r"C:\陈\张.txt", false));
        assert!(matches("if🙂vh", "陈🙂张", false));
        assert!(!matches("ifvh", "陈🙂张", false));
        let pattern = PhoneticPattern::new("ifif", false).unwrap();
        let mut scratch = PhoneticScratch::default();
        for _ in 0..4 {
            assert!(pattern.is_match("陈陈", &mut scratch));
            assert!(!pattern.is_match("陈_陈", &mut scratch));
            assert!(!pattern.is_match("ASCII", &mut scratch));
            assert!(pattern.is_match("陈辰", &mut scratch));
        }
        assert!(!matches("", "陈", false));
    }

    #[test]
    fn bounded_state_matcher_agrees_with_independent_short_fixture_oracle() {
        // Explicit alternatives, not the implementation's mapping routine.
        // Enumerate three tiny words only in the test oracle; production never
        // expands the Cartesian product of polyphonic source characters.
        let channels: [&[&[&str]]; 3] = [
            &[&["陈", "if"], &["重", "vs", "is", "ts"], &["A"]],
            &[&["陈", "c"], &["重", "z", "c", "t"], &["A"]],
            &[&["陈", "i"], &["重", "v", "i", "t"], &["A"]],
        ];
        let source = "陈重A";
        let queries = [
            "ifvs", "ifis", "ifts", "cz", "cc", "ct", "iv", "ii", "it", "vsA", "陈vs", "if重", "f",
            "fi", "ifv", "cv", "ifa", "ifisA", "isA", "陈重A",
        ];
        for query in queries {
            let mut expected = false;
            for channel in channels {
                for start in 0..channel.len() {
                    for end in start + 1..=channel.len() {
                        let mut expansions = vec![(String::new(), false)];
                        for options in &channel[start..end] {
                            let mut next = Vec::new();
                            for (prefix, converted) in expansions {
                                for (which, alternative) in options.iter().enumerate() {
                                    next.push((
                                        prefix.clone() + alternative,
                                        converted || which != 0,
                                    ));
                                }
                            }
                            expansions = next;
                        }
                        expected |= expansions
                            .iter()
                            .any(|(text, converted)| *converted && text == query);
                    }
                }
            }
            assert_eq!(matches(query, source, true), expected, "{query}");
        }
    }

    #[test]
    fn many_polyphones_keep_state_space_bounded_and_cache_miss_equivalent() {
        let source = "重".repeat(128);
        let pattern = PhoneticPattern::new(&"is".repeat(32), true).unwrap();
        let mut scratch = PhoneticScratch::default();
        assert!(pattern.is_match(&source, &mut scratch));
        for channel in &scratch.channels {
            assert!(channel.current_offsets.len() <= pattern.units.len() + 1);
            assert!(channel.next_offsets.len() <= pattern.units.len() + 1);
        }
        let precomputed = Pronunciations::for_char('重').unwrap();
        assert!(pattern.is_match_with(&source, &mut scratch, |ch| {
            if ch == '重' {
                Some(precomputed.clone())
            } else {
                Pronunciations::for_char(ch)
            }
        }));
    }
}

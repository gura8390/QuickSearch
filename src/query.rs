//! A documented subset of Everything search syntax over our independent index.
//! `modified` is Unix time in seconds. Directory sizes are not synthesized.
use crate::{
    engine::{ATTR_APPLICATION_ENTRY, Index},
    phonetic::{PhoneticPattern, PhoneticScratch},
};
use anyhow::{Context, Result, anyhow, bail};
use chrono::{Datelike, Duration, Local, NaiveDate, TimeZone};
use memchr::{memchr2, memmem};
use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::{cmp::Ordering, sync::Arc, time::Instant};

const DIRECTORY: u16 = 0x10;
const DELETED: u16 = 0x8000;
const MAX_QUERY_BYTES: usize = 64 * 1024;
const MAX_GROUP_DEPTH: usize = 64;
const MAX_CONTENT_FILE_BYTES: u64 = 2 * 1024 * 1024;
const CONTENT_ONLY_ENTRY_LIMIT: usize = 100_000;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum SortOrder {
    #[default]
    Name,
    Preferred,
    Path,
    Size,
    Modified,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchOptions {
    pub case_sensitive: bool,
    pub match_path: bool,
    pub regex: bool,
    /// Optional extra pronunciation matches for ordinary literal terms. API
    /// defaults stay literal; the GUI explicitly passes its enabled setting.
    pub phonetic: bool,
    pub files_only: bool,
    pub folders_only: bool,
    pub sort: SortOrder,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
    /// Immutable IDs; a complete empty name-sorted result may share the index's
    /// clean order. Serialized JSON remains the same array of integer IDs.
    pub ids: Arc<Vec<u32>>,
    pub total: usize,
    pub elapsed_ms: f64,
}

/// A directory predicate that every result of the parsed query must satisfy.
#[derive(Clone, Debug)]
pub struct ExactParentScope(Arc<Matcher>);

impl ExactParentScope {
    pub fn matches(&self, directory: &str) -> bool {
        self.0.matches_parent(directory)
    }
}

/// Conditions that can affect a previously computed search after notification.
#[derive(Clone, Debug)]
pub enum SearchRefreshScope {
    /// Date ranges also depend on the current date or local time zone.
    Dynamic,
    AnyParent,
    ExactParent(ExactParentScope),
}

/// Fix the worker count for an explicit benchmark-server process before its
/// first query. GUI callers retain the production pool policy by not calling
/// this API. Configuration does not create or warm the pool.
pub fn configure_benchmark_workers(workers: usize) -> Result<()> {
    crate::parallel::configure_benchmark_workers(workers)
}

/// Fix both benchmark-only limits atomically before the first query. The old
/// workers-only API is equivalent to this function with scan_cap=6; callers
/// select one configuration API rather than configuring the two separately.
pub fn configure_benchmark_parallel(workers: usize, scan_cap: usize) -> Result<()> {
    crate::parallel::configure_benchmark_parallel(workers, scan_cap)
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct BenchmarkParallelState {
    pub requested_workers: Option<usize>,
    pub requested_scan_cap: Option<usize>,
    pub actual_pool_workers: Option<usize>,
    /// Effective scan-task maximum, or zero before an actual pool exists.
    pub scan_cap: usize,
}

/// Read-only diagnostics. This never configures, creates or warms a pool.
pub fn benchmark_parallel_state() -> BenchmarkParallelState {
    let (requested_workers, requested_scan_cap, actual_pool_workers, scan_cap) =
        crate::parallel::benchmark_parallel_state();
    BenchmarkParallelState {
        requested_workers,
        requested_scan_cap,
        actual_pool_workers,
        scan_cap,
    }
}

#[derive(Debug)]
// This bounded AST is allocated once per query, not per indexed file. Keeping
// its matchers inline avoids another pointer lookup in the per-file hot loop.
#[allow(clippy::large_enum_variant)]
enum Expr {
    All,
    Term(Term),
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
}

#[derive(Debug)]
enum Term {
    Text(Target, Matcher),
    Extensions(Vec<Matcher>),
    AsciiExtension { suffix: String, sensitive: bool },
    IsDirectory(bool),
    Size(NumberRange),
    Modified(NumberRange),
    Content(Matcher),
    ParentMatches(Vec<bool>),
    PreparedPath { parents: Vec<u8>, name: Matcher },
}

#[derive(Debug, Clone, Copy)]
enum Target {
    Name,
    FullPath,
    Parent,
}

#[derive(Debug, Clone)]
// Finder owns a prepared searcher. Its few per-query instances deliberately
// stay inline; boxing would trade a small AST saving for a per-file lookup.
#[allow(clippy::large_enum_variant)]
enum Matcher {
    Literal {
        text: String,
        sensitive: bool,
        whole: bool,
        ascii: bool,
        ascii_folding_only: bool,
        fixed_utf8: bool,
        finder: memmem::Finder<'static>,
        unicode: Option<Regex>,
        phonetic: Option<Arc<PhoneticPattern>>,
    },
    Pattern(Regex),
}

impl Matcher {
    fn literal(text: &str, sensitive: bool, whole: bool) -> Result<Self> {
        let ascii = text.is_ascii();
        // In regex-syntax's Unicode simple folding, only ASCII K/S have
        // non-ASCII equivalents (Kelvin and long s). Other ASCII needles can
        // be compared directly against UTF-8 bytes, including negative hits.
        let ascii_folding_only = ascii
            && !text
                .bytes()
                .any(|ch| matches!(ch, b'K' | b'S' | b'k' | b's'));
        let fixed_utf8 = text
            .chars()
            .all(|ch| ch.to_lowercase().eq(ch.to_uppercase()));
        let unicode = if sensitive || fixed_utf8 || ascii_folding_only {
            None
        } else {
            let escaped = regex::escape(text);
            Some(build_regex(
                &if whole {
                    format!("\\A(?:{escaped})\\z")
                } else {
                    escaped
                },
                false,
            )?)
        };
        Ok(Self::Literal {
            text: text.to_owned(),
            sensitive,
            whole,
            ascii,
            ascii_folding_only,
            fixed_utf8,
            finder: memmem::Finder::new(text.as_bytes()).into_owned(),
            unicode,
            phonetic: None,
        })
    }

    fn enable_phonetic(&mut self, text: &str, sensitive: bool) -> Result<()> {
        if let Self::Literal { phonetic, .. } = self {
            *phonetic = Some(Arc::new(PhoneticPattern::new(text, sensitive)?));
        }
        Ok(())
    }

    fn matches_with_phonetic(&self, haystack: &str, scratch: &mut PhoneticScratch) -> bool {
        // Keep every old raw match, including Unicode simple-fold aliases.
        self.matches(haystack)
            || match self {
                Self::Literal {
                    phonetic: Some(pattern),
                    ..
                } => pattern.is_match(haystack, scratch),
                _ => false,
            }
    }

    fn matches_parent(&self, directory: &str) -> bool {
        self.matches(directory.trim_end_matches(['\\', '/']))
    }

    fn wildcard(text: &str, sensitive: bool) -> Result<Self> {
        if !text.contains(['*', '?']) {
            return Self::literal(text, sensitive, false);
        }
        let mut pattern = String::from("\\A(?:");
        for ch in text.chars() {
            match ch {
                '*' => pattern.push_str(".*"),
                '?' => pattern.push('.'),
                _ => pattern.push_str(&regex::escape(&ch.to_string())),
            }
        }
        pattern.push_str(")\\z");
        Ok(Self::Pattern(build_regex(&pattern, sensitive)?))
    }

    fn matches(&self, haystack: &str) -> bool {
        match self {
            Self::Pattern(regex) => regex.is_match(haystack),
            Self::Literal {
                text,
                sensitive,
                whole,
                ascii,
                ascii_folding_only,
                fixed_utf8,
                finder,
                unicode,
                ..
            } => {
                if *sensitive || *fixed_utf8 {
                    if *whole {
                        haystack == text
                    } else {
                        finder.find(haystack.as_bytes()).is_some()
                    }
                } else if *ascii_folding_only || (*ascii && haystack.is_ascii()) {
                    if *whole {
                        haystack.eq_ignore_ascii_case(text)
                    } else {
                        ascii_contains(haystack.as_bytes(), text.as_bytes())
                    }
                } else {
                    // Often the ASCII substring is present in the ASCII part
                    // of a Unicode name. Only pay for Unicode folding when the
                    // inexpensive byte check did not match it.
                    (*ascii
                        && if *whole {
                            haystack.eq_ignore_ascii_case(text)
                        } else {
                            ascii_contains(haystack.as_bytes(), text.as_bytes())
                        })
                        || unicode
                            .as_ref()
                            .is_some_and(|regex| regex.is_match(haystack))
                }
            }
        }
    }
}

fn build_regex(pattern: &str, sensitive: bool) -> Result<Regex> {
    RegexBuilder::new(pattern)
        .case_insensitive(!sensitive)
        .dot_matches_new_line(true)
        .size_limit(8 * 1024 * 1024)
        .build()
        .map_err(|error| anyhow!("正则表达式无效或过于复杂：{error}"))
}

fn ascii_contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    let first = needle[0];
    let mut offset = 0;
    while offset <= haystack.len() - needle.len() {
        let Some(relative) = memchr2(
            first.to_ascii_lowercase(),
            first.to_ascii_uppercase(),
            &haystack[offset..],
        ) else {
            return false;
        };
        offset += relative;
        if offset + needle.len() > haystack.len() {
            return false;
        }
        if haystack[offset..offset + needle.len()].eq_ignore_ascii_case(needle) {
            return true;
        }
        offset += 1;
    }
    false
}

#[derive(Debug, Clone, Copy)]
struct NumberRange {
    lower: Option<(u64, bool)>,
    upper: Option<(u64, bool)>,
}

impl NumberRange {
    fn matches(self, value: u64) -> bool {
        self.lower
            .is_none_or(|(bound, inclusive)| value > bound || (inclusive && value == bound))
            && self
                .upper
                .is_none_or(|(bound, inclusive)| value < bound || (inclusive && value == bound))
    }
}

#[derive(Debug, PartialEq)]
enum Token {
    Word(String, bool),
    Or,
    Not,
    Open,
    Close,
}

fn lex(text: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_whitespace() {
            continue;
        }
        match ch {
            '|' => {
                tokens.push(Token::Or);
                continue;
            }
            '!' => {
                tokens.push(Token::Not);
                continue;
            }
            '<' => {
                tokens.push(Token::Open);
                continue;
            }
            '>' => {
                tokens.push(Token::Close);
                continue;
            }
            _ => {}
        }
        let mut word = String::new();
        let mut quoted = false;
        let literal_prefix = ch == '"';
        if ch == '"' {
            quoted = true;
        } else {
            word.push(ch);
        }
        while let Some(&next) = chars.peek() {
            if next == '"' {
                quoted = !quoted;
                chars.next();
                continue;
            }
            if !quoted {
                if next.is_whitespace() || next == '|' || next == '!' {
                    break;
                }
                if next == '<' || next == '>' {
                    // Comparison symbols belong to supported numeric/date predicates.
                    let field = word
                        .split_once(':')
                        .map(|(key, _)| key.to_ascii_lowercase());
                    let is_comparison = word.ends_with(':')
                        && field.as_deref().is_some_and(|key| {
                            matches!(key, "size" | "dm" | "date-modified" | "datemodified")
                        });
                    if !is_comparison {
                        break;
                    }
                }
            }
            word.push(chars.next().expect("peeked character"));
        }
        if quoted {
            bail!("搜索条件的双引号没有闭合。");
        }
        if word.is_empty() {
            bail!("搜索条件中存在空引号，请输入要匹配的文字。");
        }
        tokens.push(Token::Word(word, literal_prefix));
    }
    Ok(tokens)
}

struct Parser<'a> {
    tokens: Vec<Token>,
    cursor: usize,
    options: &'a SearchOptions,
}

impl Parser<'_> {
    fn parse(&mut self) -> Result<Expr> {
        if self.tokens.is_empty() {
            return Ok(Expr::All);
        }
        let expression = self.parse_and(0)?;
        if self.cursor != self.tokens.len() {
            bail!("搜索条件中有多余的右尖括号或无法识别的操作符。");
        }
        Ok(expression)
    }

    fn parse_or(&mut self, depth: usize) -> Result<Expr> {
        let mut parts = vec![self.parse_unary(depth)?];
        while self.tokens.get(self.cursor) == Some(&Token::Or) {
            self.cursor += 1;
            parts.push(self.parse_unary(depth)?);
        }
        Ok(if parts.len() == 1 {
            parts.pop().unwrap()
        } else {
            Expr::Or(parts)
        })
    }

    fn parse_and(&mut self, depth: usize) -> Result<Expr> {
        let mut parts = Vec::new();
        while let Some(token) = self.tokens.get(self.cursor) {
            if matches!(token, Token::Or | Token::Close) {
                break;
            }
            parts.push(self.parse_or(depth)?);
        }
        if parts.is_empty() {
            bail!("操作符或分组旁缺少搜索条件。");
        }
        Ok(if parts.len() == 1 {
            parts.pop().unwrap()
        } else {
            Expr::And(parts)
        })
    }

    fn parse_unary(&mut self, depth: usize) -> Result<Expr> {
        if depth >= MAX_GROUP_DEPTH {
            bail!("搜索条件的嵌套层数过多，最多支持 {MAX_GROUP_DEPTH} 层。");
        }
        if self.tokens.get(self.cursor) == Some(&Token::Not) {
            self.cursor += 1;
            return Ok(Expr::Not(Box::new(self.parse_unary(depth + 1)?)));
        }
        if self.tokens.get(self.cursor) == Some(&Token::Open) {
            self.cursor += 1;
            let inner = self.parse_and(depth + 1)?;
            if self.tokens.get(self.cursor) != Some(&Token::Close) {
                bail!("搜索分组的尖括号没有闭合。");
            }
            self.cursor += 1;
            return Ok(inner);
        }
        let Some(Token::Word(word, literal_prefix)) = self.tokens.get(self.cursor) else {
            bail!("搜索操作符后缺少搜索条件。");
        };
        let term = if *literal_prefix {
            parse_literal(word, self.options, None)?
        } else {
            parse_term(word, self.options, None)?
        };
        self.cursor += 1;
        Ok(term)
    }
}

fn parse_term(word: &str, options: &SearchOptions, forced: Option<Target>) -> Result<Expr> {
    parse_term_depth(word, options, forced, 0)
}

fn parse_term_depth(
    word: &str,
    options: &SearchOptions,
    forced: Option<Target>,
    depth: usize,
) -> Result<Expr> {
    if depth >= MAX_GROUP_DEPTH {
        bail!("搜索修饰符嵌套过多，最多支持 {MAX_GROUP_DEPTH} 层。");
    }
    let default_target = forced.unwrap_or(if options.match_path {
        Target::FullPath
    } else {
        Target::Name
    });
    if let Some((field, value)) = word.split_once(':') {
        let key = field.to_ascii_lowercase();
        match key.as_str() {
            "file" | "folder" => {
                let kind = Expr::Term(Term::IsDirectory(key == "folder"));
                return if value.is_empty() {
                    Ok(kind)
                } else {
                    Ok(Expr::And(vec![
                        kind,
                        parse_term_depth(value, options, forced, depth + 1)?,
                    ]))
                };
            }
            "ext" => {
                if value.is_empty() {
                    bail!("ext: 后需要扩展名，例如 ext:rs;txt。");
                }
                let extensions = value
                    .split(';')
                    .map(|extension| {
                        let extension = extension.trim_start_matches('.');
                        if extension.is_empty() || extension.contains(['\\', '/', ':', '*', '?']) {
                            bail!("扩展名无效：{extension}；请用分号分隔完整扩展名。");
                        }
                        Matcher::literal(extension, options.case_sensitive, true)
                    })
                    .collect::<Result<Vec<_>>>()?;
                if let [
                    Matcher::Literal {
                        text,
                        ascii: true,
                        ascii_folding_only,
                        sensitive,
                        ..
                    },
                ] = extensions.as_slice()
                    && (*sensitive || *ascii_folding_only)
                    && !text.contains('.')
                {
                    return Ok(Expr::Term(Term::AsciiExtension {
                        suffix: format!(".{text}"),
                        sensitive: *sensitive,
                    }));
                }
                return Ok(Expr::Term(Term::Extensions(extensions)));
            }
            "path" | "name" => {
                if value.is_empty() {
                    bail!("{field}: 后需要匹配文字。");
                }
                return parse_term_depth(
                    value,
                    options,
                    Some(if key == "path" {
                        Target::FullPath
                    } else {
                        Target::Name
                    }),
                    depth + 1,
                );
            }
            "parent" => {
                if value.is_empty() {
                    bail!("parent: 后需要直接父文件夹的完整路径。");
                }
                let normalized = value.replace('/', "\\");
                let normalized = normalized.trim_end_matches('\\');
                return Ok(Expr::Term(Term::Text(
                    Target::Parent,
                    Matcher::literal(normalized, options.case_sensitive, true)?,
                )));
            }
            "size" => return Ok(Expr::Term(Term::Size(parse_size_range(value)?))),
            "content" | "内容" | "正文" => {
                if value.is_empty() {
                    bail!("{field}: 后需要文件内容关键词，例如 content:预算。");
                }
                return Ok(Expr::Term(Term::Content(Matcher::wildcard(
                    value,
                    options.case_sensitive,
                )?)));
            }
            "dm" | "date-modified" | "datemodified" => {
                return Ok(Expr::Term(Term::Modified(parse_date_range(value)?)));
            }
            "regex" => {
                if value.is_empty() {
                    bail!("regex: 后需要正则表达式。");
                }
                return Ok(Expr::Term(Term::Text(
                    default_target,
                    Matcher::Pattern(build_regex(value, options.case_sensitive)?),
                )));
            }
            "case" | "nocase" => {
                if value.is_empty() {
                    bail!("{field}: 后需要搜索条件。");
                }
                let mut changed = options.clone();
                changed.case_sensitive = key == "case";
                return parse_term_depth(value, &changed, forced, depth + 1);
            }
            _ => {
                let drive = field.len() == 1 && field.as_bytes()[0].is_ascii_alphabetic();
                if !drive {
                    bail!(
                        "尚不支持搜索语法“{field}:”。可用 content:、ext:、file:、folder:、path:、parent:、size:、dm:、regex:。"
                    );
                }
            }
        }
    }
    parse_literal(word, options, forced)
}

fn parse_literal(word: &str, options: &SearchOptions, forced: Option<Target>) -> Result<Expr> {
    let default_target = forced.unwrap_or(if options.match_path {
        Target::FullPath
    } else {
        Target::Name
    });
    let is_path = forced.is_none()
        && (word.contains(['\\', '/'])
            || (word.len() >= 2
                && word.as_bytes()[0].is_ascii_alphabetic()
                && word.as_bytes()[1] == b':'));
    let target = if is_path {
        Target::FullPath
    } else {
        default_target
    };
    let normalized;
    let value = if matches!(target, Target::FullPath | Target::Parent) {
        normalized = word.replace('/', "\\");
        &normalized
    } else {
        word
    };
    let mut matcher = Matcher::wildcard(value, options.case_sensitive)?;
    // Explicit path syntax, regexes, globs, and extension predicates retain
    // their raw interpretation. Only a plain term, optionally scoped to the
    // whole path by the GUI match_path option, gains pronunciation matches.
    if options.phonetic
        && word.bytes().any(|ch| ch.is_ascii_alphabetic())
        && !word.contains(['*', '?', '\\', '/', ':'])
        && !matches!(forced, Some(Target::FullPath | Target::Parent))
    {
        matcher.enable_phonetic(value, options.case_sensitive)?;
    }
    Ok(Expr::Term(Term::Text(target, matcher)))
}

fn split_comparison(value: &str) -> (&str, &str) {
    for prefix in [">=", "<=", ">", "<", "="] {
        if let Some(rest) = value.strip_prefix(prefix) {
            return (prefix, rest);
        }
    }
    ("=", value)
}

fn comparison_range(operator: &str, start: u64, end_exclusive: Option<u64>) -> NumberRange {
    match operator {
        ">" => NumberRange {
            lower: Some((end_exclusive.unwrap_or(start.saturating_add(1)), true)),
            upper: None,
        },
        ">=" => NumberRange {
            lower: Some((start, true)),
            upper: None,
        },
        "<" => NumberRange {
            lower: None,
            upper: Some((start, false)),
        },
        "<=" => NumberRange {
            lower: None,
            upper: Some((end_exclusive.unwrap_or(start), end_exclusive.is_none())),
        },
        _ => NumberRange {
            lower: Some((start, true)),
            upper: Some((end_exclusive.unwrap_or(start), end_exclusive.is_none())),
        },
    }
}

fn parse_size_range(value: &str) -> Result<NumberRange> {
    if let Some((left, right)) = value.split_once("..") {
        let lower = if left.is_empty() {
            None
        } else {
            Some((size_span(left)?.0, true))
        };
        let upper = if right.is_empty() {
            None
        } else {
            Some((size_span(right)?.1, true))
        };
        if lower.is_none() && upper.is_none() {
            bail!("大小范围至少需要一个边界。");
        }
        if lower.zip(upper).is_some_and(|((a, _), (b, _))| a > b) {
            bail!("大小范围的起点不能大于终点。");
        }
        return Ok(NumberRange { lower, upper });
    }
    let (operator, number) = split_comparison(value);
    let (minimum, maximum) = size_span(number)?;
    Ok(match operator {
        ">" => NumberRange {
            lower: Some((maximum, false)),
            upper: None,
        },
        ">=" => NumberRange {
            lower: Some((minimum, true)),
            upper: None,
        },
        "<" => NumberRange {
            lower: None,
            upper: Some((minimum, false)),
        },
        "<=" => NumberRange {
            lower: None,
            upper: Some((maximum, true)),
        },
        _ => NumberRange {
            lower: Some((minimum, true)),
            upper: Some((maximum, true)),
        },
    })
}

fn size_span(text: &str) -> Result<(u64, u64)> {
    let bytes = parse_size(text)?;
    let token = text.trim();
    let suffix = token
        .find(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .map(|offset| &token[offset..])
        .unwrap_or("");
    if suffix.is_empty() || suffix.eq_ignore_ascii_case("b") {
        return Ok((bytes, bytes));
    }
    if bytes == 0 {
        bail!("带 KB、MB 等单位的大小需大于 0；查找空文件请使用 size:0 或 size:0b。");
    }
    // Everything 1.4 compares unit-qualified sizes in rounded-up KiB buckets,
    // even if the input unit is MB or has decimals. Explicit bytes stay exact.
    let maximum = bytes.checked_add(1023).context("文件大小超出支持范围。")? / 1024 * 1024;
    Ok((maximum - 1023, maximum))
}

fn parse_size(text: &str) -> Result<u64> {
    let text = text.trim().to_ascii_lowercase();
    let split = text
        .find(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .unwrap_or(text.len());
    let (number, suffix) = text.split_at(split);
    if number.is_empty() {
        bail!("文件大小无效：{text}；例如 size:>10mb。");
    }
    let multiplier: f64 = match suffix {
        "" | "b" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024.0_f64.powi(4),
        _ => bail!("文件大小单位无效：{suffix}；支持 B、KB、MB、GB、TB（每级 1024）。"),
    };
    // Preserve all bits for integer byte counts, rather than round through f64.
    if multiplier == 1.0 && !number.contains('.') {
        return number.parse().context("文件大小超出支持范围。");
    }
    let value = number.parse::<f64>().context("文件大小格式无效。")? * multiplier;
    if !value.is_finite() || value < 0.0 || value >= u64::MAX as f64 {
        bail!("文件大小超出支持范围。");
    }
    Ok(value as u64)
}

fn local_midnight(date: NaiveDate) -> Result<u64> {
    let midnight = date.and_hms_opt(0, 0, 0).context("日期无效。")?;
    let timestamp = Local
        .from_local_datetime(&midnight)
        .earliest()
        .context("该日期的本地午夜不存在，请更换日期。")
        .map(|datetime| datetime.timestamp())?;
    u64::try_from(timestamp).context("日期早于 1970 年，目前不支持。")
}

fn date_span(text: &str) -> Result<(u64, u64)> {
    let today = Local::now().date_naive();
    let normalized = text.to_ascii_lowercase();
    let (start, end) = match normalized.as_str() {
        "today" | "今天" => (today, today.checked_add_signed(Duration::days(1))),
        "yesterday" | "昨天" => (
            today
                .checked_sub_signed(Duration::days(1))
                .context("日期超出范围。")?,
            Some(today),
        ),
        "thismonth" | "本月" => {
            let first = today.with_day(1).unwrap();
            let (year, month) = if first.month() == 12 {
                (first.year() + 1, 1)
            } else {
                (first.year(), first.month() + 1)
            };
            (first, NaiveDate::from_ymd_opt(year, month, 1))
        }
        "thisyear" | "今年" => (
            NaiveDate::from_ymd_opt(today.year(), 1, 1).unwrap(),
            NaiveDate::from_ymd_opt(today.year() + 1, 1, 1),
        ),
        _ => {
            let date = NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|_| {
                anyhow!(
                    "日期无效：{text}；支持 today、yesterday、thismonth、thisyear 或 YYYY-MM-DD。"
                )
            })?;
            (date, date.checked_add_signed(Duration::days(1)))
        }
    };
    Ok((
        local_midnight(start)?,
        local_midnight(end.context("日期超出范围。")?)?,
    ))
}

fn parse_date_range(value: &str) -> Result<NumberRange> {
    if let Some((left, right)) = value.split_once("..") {
        let lower = if left.is_empty() {
            None
        } else {
            Some((date_span(left)?.0, true))
        };
        let upper = if right.is_empty() {
            None
        } else {
            Some((date_span(right)?.1, false))
        };
        if lower.is_none() && upper.is_none() {
            bail!("日期范围至少需要一个边界。");
        }
        if lower.zip(upper).is_some_and(|((a, _), (b, _))| a >= b) {
            bail!("日期范围的起点不能晚于终点。");
        }
        return Ok(NumberRange { lower, upper });
    }
    let (operator, date) = split_comparison(value);
    let (start, end) = date_span(date)?;
    Ok(comparison_range(operator, start, Some(end)))
}

fn prepare_directory_predicates(
    expression: &mut Expr,
    index: &Index,
    budget: &mut usize,
) -> Result<()> {
    match expression {
        Expr::And(items) | Expr::Or(items) => {
            for item in items {
                prepare_directory_predicates(item, index, budget)?;
            }
        }
        Expr::Not(inner) => prepare_directory_predicates(inner, index, budget)?,
        Expr::Term(term) => {
            if index.directories.len() > *budget {
                return Ok(());
            }
            match term {
                Term::Text(Target::Parent, matcher) => {
                    let parents = index
                        .directories
                        .iter()
                        .map(|parent| matcher.matches_parent(parent))
                        .collect();
                    *budget -= index.directories.len();
                    *term = Term::ParentMatches(parents);
                }
                Term::Text(Target::FullPath, matcher @ Matcher::Literal { whole: false, .. }) => {
                    let Matcher::Literal {
                        text, sensitive, ..
                    } = matcher
                    else {
                        unreachable!()
                    };
                    let (parents, name) = if let Some((left, right)) = text.rsplit_once('\\') {
                        let suffix =
                            build_regex(&format!("(?:{})\\z", regex::escape(left)), *sensitive)?;
                        let prefix = Matcher::Pattern(build_regex(
                            &format!("\\A(?:{})", regex::escape(right)),
                            *sensitive,
                        )?);
                        let flags = index
                            .directories
                            .iter()
                            .map(|parent| {
                                if matcher.matches(parent) {
                                    1
                                } else if !parent.is_empty()
                                    && !parent.ends_with('/')
                                    && suffix.is_match(parent.strip_suffix('\\').unwrap_or(parent))
                                {
                                    2
                                } else {
                                    0
                                }
                            })
                            .collect();
                        (flags, prefix)
                    } else {
                        let mut phonetic_scratch = PhoneticScratch::default();
                        let flags = index
                            .directories
                            .iter()
                            .map(|parent| {
                                if matcher.matches_with_phonetic(parent, &mut phonetic_scratch) {
                                    1
                                } else {
                                    2
                                }
                            })
                            .collect();
                        (flags, matcher.clone())
                    };
                    *budget -= index.directories.len();
                    *term = Term::PreparedPath { parents, name };
                }
                _ => {}
            }
        }
        Expr::All => {}
    }
    Ok(())
}

fn required_parent(expression: &Expr) -> Option<&Matcher> {
    match expression {
        Expr::Term(Term::Text(Target::Parent, matcher @ Matcher::Literal { whole: true, .. })) => {
            Some(matcher)
        }
        Expr::And(items) => items.iter().find_map(required_parent),
        _ => None,
    }
}

fn has_modified_predicate(expression: &Expr) -> bool {
    match expression {
        Expr::Term(Term::Modified(_)) => true,
        Expr::And(items) | Expr::Or(items) => items.iter().any(has_modified_predicate),
        Expr::Not(inner) => has_modified_predicate(inner),
        _ => false,
    }
}

struct Candidate<'a> {
    index: &'a Index,
    names: &'a str,
    id: usize,
    full_path: &'a mut String,
    has_path: bool,
}

impl Candidate<'_> {
    fn path(&mut self) -> &str {
        if !self.has_path {
            self.full_path.clear();
            let parent = self.index.parent_path(self.id);
            self.full_path.push_str(parent);
            if !parent.is_empty() && !parent.ends_with(['\\', '/']) {
                self.full_path.push('\\');
            }
            self.full_path
                .push_str(entry_name(self.index, self.names, self.id));
            self.has_path = true;
        }
        self.full_path
    }

    fn matches(&mut self, expression: &Expr, phonetic_scratch: &mut PhoneticScratch) -> bool {
        match expression {
            Expr::All => true,
            Expr::And(items) => {
                items
                    .iter()
                    .filter(|item| !contains_content(item))
                    .all(|item| self.matches(item, phonetic_scratch))
                    && items
                        .iter()
                        .filter(|item| contains_content(item))
                        .all(|item| self.matches(item, phonetic_scratch))
            }
            Expr::Or(items) => items
                .iter()
                .any(|item| self.matches(item, phonetic_scratch)),
            Expr::Not(inner) => !self.matches(inner, phonetic_scratch),
            Expr::Term(term) => match term {
                Term::Text(Target::Name, matcher) => matcher.matches_with_phonetic(
                    entry_name(self.index, self.names, self.id),
                    phonetic_scratch,
                ),
                Term::Text(Target::FullPath, matcher) => {
                    matcher.matches_with_phonetic(self.path(), phonetic_scratch)
                }
                Term::Text(Target::Parent, matcher) => {
                    matcher.matches_parent(self.index.parent_path(self.id))
                }
                Term::Extensions(extensions) => entry_name(self.index, self.names, self.id)
                    .rsplit_once('.')
                    .is_some_and(|(_, extension)| {
                        extensions.iter().any(|matcher| matcher.matches(extension))
                    }),
                Term::AsciiExtension { suffix, sensitive } => {
                    let name = entry_name(self.index, self.names, self.id).as_bytes();
                    let suffix = suffix.as_bytes();
                    if *sensitive {
                        name.ends_with(suffix)
                    } else {
                        name[name.len().saturating_sub(suffix.len())..].eq_ignore_ascii_case(suffix)
                    }
                }
                Term::IsDirectory(expected) => {
                    (self.index.entries[self.id].attributes & DIRECTORY != 0) == *expected
                }
                Term::Size(range) => {
                    self.index.entries[self.id].attributes & DIRECTORY == 0
            && range.matches(self.index.entry_size(self.id))
                }
                Term::Modified(range) => {
                    range.matches(u64::from(self.index.entries[self.id].modified))
                }
                Term::Content(matcher) => {
                    if self.index.entries[self.id].attributes & DIRECTORY != 0 {
                        false
                    } else {
                        content_matches(self.path(), matcher)
                    }
                }
                Term::ParentMatches(parents) => {
                    parents[self.index.entries[self.id].parent as usize]
                }
                Term::PreparedPath { parents, name } => {
                    let flags = parents[self.index.entries[self.id].parent as usize];
                    flags & 1 != 0
                        || (flags & 2 != 0
                            && name.matches_with_phonetic(
                                entry_name(self.index, self.names, self.id),
                                phonetic_scratch,
                            ))
                }
            },
        }
    }
}

fn contains_content(expression: &Expr) -> bool {
    match expression {
        Expr::Term(Term::Content(_)) => true,
        Expr::And(items) | Expr::Or(items) => items.iter().any(contains_content),
        Expr::Not(inner) => contains_content(inner),
        Expr::All | Expr::Term(_) => false,
    }
}

fn has_selective_content_prefilter(expression: &Expr) -> bool {
    let Expr::And(items) = expression else {
        return false;
    };
    items.iter().any(contains_content)
        && items.iter().any(|item| match item {
            Expr::Term(Term::Text(
                Target::Name | Target::FullPath,
                Matcher::Literal { text, .. },
            )) => text.len() >= 3,
            Expr::Term(Term::Text(Target::Parent, Matcher::Literal { .. })) => true,
            Expr::And(inner) => inner.iter().any(|item| match item {
                Expr::Term(Term::Text(
                    Target::Name | Target::FullPath,
                    Matcher::Literal { text, .. },
                )) => text.len() >= 3,
                Expr::Term(Term::Text(Target::Parent, Matcher::Literal { .. })) => true,
                _ => false,
            }),
            _ => false,
        })
}

fn validate_content_scope(index: &Index, expression: &Expr) -> Result<()> {
    if contains_content(expression)
        && !has_selective_content_prefilter(expression)
        && index.entries.len() > CONTENT_ONLY_ENTRY_LIMIT
    {
        bail!(
            "内容搜索范围过大（{} 条）；请同时提供至少 3 个字符的文件名或路径关键词，例如 “report content:预算”。",
            index.entries.len()
        );
    }
    Ok(())
}

fn decode_content(bytes: &[u8]) -> Option<String> {
    if bytes.starts_with(&[0xff, 0xfe]) {
        let units = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        return String::from_utf16(&units).ok();
    }
    if bytes.starts_with(&[0xfe, 0xff]) {
        let units = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        return String::from_utf16(&units).ok();
    }
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    String::from_utf8(bytes.to_vec()).ok()
}

fn content_matches(path: &str, matcher: &Matcher) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_CONTENT_FILE_BYTES {
        return false;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    decode_content(&bytes).is_some_and(|text| matcher.matches(&text))
}

fn insensitive_cmp(left: &str, right: &str) -> Ordering {
    let left_bytes = left.as_bytes();
    let right_bytes = right.as_bytes();
    let common_limit = left_bytes.len().min(right_bytes.len());
    let mut prefix = 0;
    // Identical UTF-8 prefixes also have identical lowercase expansions. Skip
    // full 8-byte slices safely; the existing fallback below still backs up
    // to a character boundary if a later difference splits a code point.
    while common_limit - prefix >= 8
        && left_bytes[prefix..prefix + 8] == right_bytes[prefix..prefix + 8]
    {
        prefix += 8;
    }
    for offset in prefix..common_limit {
        let (a, b) = (left_bytes[offset], right_bytes[offset]);
        if a == b {
            continue;
        }
        if a.is_ascii() && b.is_ascii() {
            let ordering = a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase());
            if ordering.is_ne() {
                return ordering;
            }
            continue;
        }
        // Equal UTF-8 bytes and equal ASCII folds above can be skipped without
        // decoding. A difference inside a multibyte character must back up to
        // its boundary before applying the Unicode lowercase iterator.
        let mut boundary = offset;
        while !left.is_char_boundary(boundary) || !right.is_char_boundary(boundary) {
            boundary -= 1;
        }
        return left[boundary..]
            .chars()
            .flat_map(char::to_lowercase)
            .cmp(right[boundary..].chars().flat_map(char::to_lowercase));
    }
    left_bytes.len().cmp(&right_bytes.len())
}

fn entry_name<'a>(index: &Index, names: &'a str, id: usize) -> &'a str {
    let entry = &index.entries[id];
    let start = entry.name_start as usize;
    &names[start..start + entry.name_len as usize]
}

fn name_parts(name: &str, attributes: u16) -> (&str, &str) {
    if attributes & (DIRECTORY | ATTR_APPLICATION_ENTRY) == 0
        && let Some((stem, extension)) = name.rsplit_once('.')
        && !stem.is_empty()
        && !extension.is_empty()
    {
        (stem, extension)
    } else {
        (name, "")
    }
}

pub(crate) fn result_sort_group(index: &Index, id: usize) -> usize {
    let attributes = index.entries[id].attributes;
    if attributes & DIRECTORY != 0 {
        return 3;
    }
    if attributes & ATTR_APPLICATION_ENTRY != 0 {
        return 0;
    }
    let extension = index.name(id).rsplit_once('.').map_or("", |(_, ext)| ext);
    let mut lower = [0; 8];
    let Some(lower) = lower.get_mut(..extension.len()) else {
        return 2;
    };
    lower.copy_from_slice(extension.as_bytes());
    lower.make_ascii_lowercase();
    match &*lower {
        b"exe" => 0,
        b"pdf" | b"doc" | b"docx" | b"docm" | b"rtf" | b"odt" | b"xls" | b"xlsx" | b"xlsm"
        | b"ods" | b"csv" | b"ppt" | b"pptx" | b"odp" | b"txt" | b"log" | b"md" | b"markdown"
        | b"epub" | b"wps" | b"et" | b"dps" => 1,
        _ => 2,
    }
}

fn natural_unicode_cmp(left: &str, right: &str) -> Ordering {
    let mut left = left.chars().flat_map(char::to_lowercase).peekable();
    let mut right = right.chars().flat_map(char::to_lowercase).peekable();
    loop {
        match (left.peek().copied(), right.peek().copied()) {
            (Some(a), Some(b)) if a.is_ascii_digit() && b.is_ascii_digit() => {
                while left.next_if_eq(&'0').is_some() {}
                while right.next_if_eq(&'0').is_some() {}
                let mut digits = Ordering::Equal;
                loop {
                    let a = left.peek().filter(|c| c.is_ascii_digit());
                    let b = right.peek().filter(|c| c.is_ascii_digit());
                    match (a, b) {
                        (Some(a), Some(b)) => {
                            digits = digits.then(a.cmp(b));
                            left.next();
                            right.next();
                        }
                        (Some(_), None) => return Ordering::Greater,
                        (None, Some(_)) => return Ordering::Less,
                        (None, None) => break,
                    }
                }
                if digits.is_ne() {
                    return digits;
                }
            }
            (Some(a), Some(b)) if a == b => {
                left.next();
                right.next();
            }
            (a, b) => return a.cmp(&b),
        }
    }
}

fn significant_digits(text: &str) -> (&str, &str) {
    let end = text
        .bytes()
        .position(|byte| !byte.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, tail) = text.split_at(end);
    (digits.trim_start_matches('0'), tail)
}

fn natural_cmp(mut left: &str, mut right: &str) -> Ordering {
    if left == right {
        return Ordering::Equal;
    }
    'runs: loop {
        for (offset, (&a, &b)) in left.as_bytes().iter().zip(right.as_bytes()).enumerate() {
            if a.is_ascii_digit() && b.is_ascii_digit() {
                let (a, a_tail) = significant_digits(&left[offset..]);
                let (b, b_tail) = significant_digits(&right[offset..]);
                let order = a.len().cmp(&b.len()).then_with(|| a.cmp(b));
                if order.is_ne() {
                    return order;
                }
                (left, right) = (a_tail, b_tail);
                continue 'runs;
            }
            if !a.is_ascii() || !b.is_ascii() {
                return natural_unicode_cmp(&left[offset..], &right[offset..]);
            }
            let order = a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase());
            if order.is_ne() {
                return order;
            }
        }
        return left.len().cmp(&right.len());
    }
}

fn compare_names(index: &Index, names: &str, a: usize, b: usize) -> Ordering {
    let (left, right) = (&index.entries[a], &index.entries[b]);
    let (left_name, right_name) = (entry_name(index, names, a), entry_name(index, names, b));
    let (left_stem, _) = name_parts(left_name, left.attributes);
    let (right_stem, _) = name_parts(right_name, right.attributes);
    natural_cmp(left_stem, right_stem)
        .then_with(|| right.modified.cmp(&left.modified))
        .then_with(|| insensitive_cmp(left_name, right_name))
}

fn path_chars<'a>(index: &'a Index, names: &'a str, id: usize) -> impl Iterator<Item = char> + 'a {
    let parent = index.parent_path(id);
    let separator = if !parent.is_empty() && !parent.ends_with(['\\', '/']) {
        Some('\\')
    } else {
        None
    };
    parent
        .chars()
        .chain(separator)
        .chain(entry_name(index, names, id).chars())
}

fn compare_ids(index: &Index, names: &str, left: u32, right: u32, sort: SortOrder) -> Ordering {
    let (a, b) = (left as usize, right as usize);
    if sort == SortOrder::Preferred {
        let group_order = result_sort_group(index, a).cmp(&result_sort_group(index, b));
        if group_order.is_ne() {
            return group_order;
        }
    }
    let ordering = match sort {
        SortOrder::Name | SortOrder::Preferred => {
            let (left_entry, right_entry) = (&index.entries[a], &index.entries[b]);
            if left_entry.name_start == right_entry.name_start
                && left_entry.name_len == right_entry.name_len
                && (left_entry.attributes ^ right_entry.attributes)
                    & (DIRECTORY | ATTR_APPLICATION_ENTRY)
                    == 0
            {
                // Identical names with the same stem rules tie on name.
                // The complete order still compares newest, parent and ID.
                return right_entry
                    .modified
                    .cmp(&left_entry.modified)
                    .then_with(|| insensitive_cmp(index.parent_path(a), index.parent_path(b)))
                    .then_with(|| left.cmp(&right));
            }
            compare_names(index, names, a, b)
        }
        SortOrder::Path => path_chars(index, names, a)
            .flat_map(char::to_lowercase)
            .cmp(path_chars(index, names, b).flat_map(char::to_lowercase)),
        SortOrder::Size => index.entry_size(a).cmp(&index.entry_size(b)),
        SortOrder::Modified => index.entries[a].modified.cmp(&index.entries[b].modified),
    };
    ordering
        .then_with(|| {
            if matches!(sort, SortOrder::Name | SortOrder::Preferred) {
                Ordering::Equal
            } else {
                insensitive_cmp(entry_name(index, names, a), entry_name(index, names, b))
            }
        })
        .then_with(|| insensitive_cmp(index.parent_path(a), index.parent_path(b)))
        .then_with(|| entry_name(index, names, a).cmp(entry_name(index, names, b)))
        .then_with(|| left.cmp(&right))
}

// Shared with the isolated engine cache; deliberately identical to the
// reference Name order, including all deterministic tie breakers.
pub(crate) fn compare_name_ids(index: &Index, left: u32, right: u32) -> Ordering {
    compare_ids(index, index.names.as_str(), left, right, SortOrder::Name)
}

// Each numeric token starts at '0' relative to non-digits, then stores
// significant length followed by significant digits. Truncation can only
// make keys collide. A long run saturates length and ends the key early.
pub(crate) fn name_prefix_key(name: &str, attributes: u16) -> u64 {
    stem_prefix_key(name_parts(name, attributes).0)
}

fn stem_prefix_key(name: &str) -> u64 {
    let mut prefix = [0u8; 8];
    let head = &name.as_bytes()[..name.len().min(prefix.len())];
    let mut used = 0;
    if head.is_ascii() {
        used = head
            .iter()
            .position(u8::is_ascii_digit)
            .unwrap_or(head.len());
        prefix[..used].copy_from_slice(&head[..used]);
        prefix.make_ascii_lowercase();
        if used == head.len() {
            return u64::from_be_bytes(prefix);
        }
    }
    let mut remaining = &name[used..];
    while used < prefix.len() && !remaining.is_empty() {
        if remaining.as_bytes()[0].is_ascii_digit() {
            prefix[used] = b'0';
            used += 1;
            if used == prefix.len() {
                break;
            }
            let (digits, tail) = significant_digits(remaining);
            prefix[used] = (digits.len() + 1).min(u8::MAX as usize) as u8;
            used += 1;
            if digits.len() >= (u8::MAX - 1) as usize {
                break;
            }
            let take = digits.len().min(prefix.len() - used);
            prefix[used..used + take].copy_from_slice(&digits.as_bytes()[..take]);
            used += take;
            remaining = tail;
        } else {
            let mut chars = remaining.chars();
            let ch = chars.next().expect("剩余名称非空");
            remaining = chars.as_str();
            for folded in ch.to_lowercase() {
                let mut bytes = [0u8; 4];
                let folded = folded.encode_utf8(&mut bytes).as_bytes();
                let take = folded.len().min(prefix.len() - used);
                prefix[used..used + take].copy_from_slice(&folded[..take]);
                used += take;
                if used == prefix.len() {
                    break;
                }
            }
        }
    }
    u64::from_be_bytes(prefix)
}

pub(crate) fn compare_name_ids_keyed(
    index: &Index,
    keys: Option<&[u64]>,
    left: u32,
    right: u32,
) -> Ordering {
    if let Some(keys) = keys {
        let order = keys[left as usize].cmp(&keys[right as usize]);
        if order.is_ne() {
            return order;
        }
    }
    compare_name_ids(index, left, right)
}

fn query_name_prefix_keys(index: &Index, sort: SortOrder) -> Option<&[u64]> {
    match sort {
        SortOrder::Name => index.name_prefix_keys(),
        SortOrder::Preferred => index.existing_name_prefix_keys(),
        _ => None,
    }
}

pub(crate) fn compare_ordered_name_ids(
    index: &Index,
    keys: Option<&[u64]>,
    left: u32,
    right: u32,
    sort: SortOrder,
) -> Ordering {
    if sort == SortOrder::Preferred {
        let group_order =
            result_sort_group(index, left as usize).cmp(&result_sort_group(index, right as usize));
        if group_order.is_ne() {
            return group_order;
        }
    }
    compare_name_ids_keyed(index, keys, left, right)
}

// A bounded maximum heap of result IDs. The largest selected item is the root;
// scanning counts every match but retains at most `limit` IDs.
fn heap_sift_down(heap: &mut [u32], start: usize, compare: &impl Fn(u32, u32) -> Ordering) {
    let mut parent = start;
    loop {
        let left = parent * 2 + 1;
        if left >= heap.len() {
            break;
        }
        let right = left + 1;
        let child = if right < heap.len() && compare(heap[right], heap[left]).is_gt() {
            right
        } else {
            left
        };
        if !compare(heap[child], heap[parent]).is_gt() {
            break;
        }
        heap.swap(parent, child);
        parent = child;
    }
}

fn parse_expression(index: &Index, text: &str, options: &SearchOptions) -> Result<Expr> {
    if text.len() > MAX_QUERY_BYTES {
        bail!("搜索条件过长，最多支持 {MAX_QUERY_BYTES} 字节。");
    }
    if index.entries.len() > u32::MAX as usize {
        bail!("索引条目数量超出当前版本的支持范围。");
    }
    if text.trim().is_empty() {
        Ok(Expr::All)
    } else if options.regex {
        Ok(Expr::Term(Term::Text(
            if options.match_path {
                Target::FullPath
            } else {
                Target::Name
            },
            Matcher::Pattern(build_regex(text, options.case_sensitive)?),
        )))
    } else {
        Parser {
            tokens: lex(text)?,
            cursor: 0,
            options,
        }
        .parse()
    }
}

/// Searches live entries, counts every match, and returns the first `limit`
/// results in ascending order. `usize::MAX` requests all matching results.
pub fn search_reference(
    index: &Index,
    text: &str,
    options: &SearchOptions,
    limit: usize,
) -> Result<SearchResult> {
    let started = Instant::now();
    let expression = parse_expression(index, text, options)?;
    search_reference_parsed(index, expression, options, limit, started)
}

fn search_reference_parsed(
    index: &Index,
    mut expression: Expr,
    options: &SearchOptions,
    limit: usize,
    started: Instant,
) -> Result<SearchResult> {
    validate_content_scope(index, &expression)?;
    // Parent-only conditions depend on the shared directory, not every child.
    // Limit these per-query tables to 16 MiB; oversized expressions safely use
    // the original matcher instead. Regex and wildcard path terms stay general.
    prepare_directory_predicates(&mut expression, index, &mut (16 * 1024 * 1024))?;
    let cap = limit.min(index.entries.len());
    let bounded = cap < index.entries.len();
    let mut ids = Vec::with_capacity(cap.min(4096));
    let mut total = 0usize;
    let mut scratch = String::new();
    let mut phonetic_scratch = PhoneticScratch::default();
    // String guarantees the shared arena's UTF-8 validity. The loader verifies
    // disk bytes once; all per-entry bounds/character-boundary checks below
    // remain in place, including for externally modified public entries.
    let names = index.names.as_str();
    let compare = |a, b| compare_ids(index, names, a, b, options.sort);
    if !(options.files_only && options.folders_only) {
        for (id, entry) in index.entries.iter().enumerate() {
            if entry.attributes & DELETED != 0 {
                continue;
            }
            let start = entry.name_start as usize;
            let end = start
                .checked_add(entry.name_len as usize)
                .context("索引文件名边界溢出。")?;
            if names.get(start..end).is_none() || entry.parent as usize >= index.directories.len() {
                bail!("索引文件名或父目录边界损坏。");
            }
            let directory = entry.attributes & DIRECTORY != 0;
            if (options.files_only && directory) || (options.folders_only && !directory) {
                continue;
            }
            let mut candidate = Candidate {
                index,
                names,
                id,
                full_path: &mut scratch,
                has_path: false,
            };
            if !candidate.matches(&expression, &mut phonetic_scratch) {
                continue;
            }
            total += 1;
            if cap == 0 {
                continue;
            }
            let id = id as u32;
            if ids.len() < cap {
                ids.push(id);
                if bounded && ids.len() == cap {
                    for root in (0..ids.len() / 2).rev() {
                        heap_sift_down(&mut ids, root, &compare);
                    }
                }
            } else if compare(id, ids[0]).is_lt() {
                ids[0] = id;
                heap_sift_down(&mut ids, 0, &compare);
            }
        }
    }
    ids.sort_unstable_by(|a, b| compare(*a, *b));
    Ok(SearchResult {
        ids: Arc::new(ids),
        total,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Isolated prototype: retain sparse sorting; stream dense matches through
/// a lazily built Name order. Cold construction is inside this elapsed time.
pub fn search(
    index: &Index,
    text: &str,
    options: &SearchOptions,
    limit: usize,
) -> Result<SearchResult> {
    search_with_parent_scope(index, text, options, limit).map(|(result, _)| result)
}

/// Search and return the conservative condition for future live refreshes.
pub fn search_with_parent_scope(
    index: &Index,
    text: &str,
    options: &SearchOptions,
    limit: usize,
) -> Result<(SearchResult, SearchRefreshScope)> {
    search_with_exe_scope(index, text, options, ExeScope::Any, limit)
}

#[derive(Clone, Copy)]
pub enum ExeScope {
    Any,
    Only,
    Exclude,
}

/// The visible EXE/other-file categories constrain the parsed expression.
/// They do not change user text, operator precedence or regex interpretation.
pub fn search_with_exe_scope(
    index: &Index,
    text: &str,
    options: &SearchOptions,
    scope: ExeScope,
    limit: usize,
) -> Result<(SearchResult, SearchRefreshScope)> {
    // Pool creation is deliberately inside the first request's timing. Nothing
    // is sorted or warmed during database loading or the ready handshake.
    let started = Instant::now();
    let expression = parse_expression(index, text, options)?;
    let mut options = options.clone();
    let expression = with_exe_scope(expression, &mut options, scope);
    validate_content_scope(index, &expression)?;
    let parent = required_parent(&expression);
    let refresh_scope = if has_modified_predicate(&expression) {
        SearchRefreshScope::Dynamic
    } else if let Some(parent) = parent {
        SearchRefreshScope::ExactParent(ExactParentScope(Arc::new(parent.clone())))
    } else {
        SearchRefreshScope::AnyParent
    };
    if let Some(parent) = parent
        && let Some(result) =
            search_exact_parent(index, &expression, parent, &options, limit, started)?
    {
        return Ok((result, refresh_scope));
    }
    let result = search_general(index, expression, &options, limit, started)?;
    Ok((result, refresh_scope))
}

fn with_exe_scope(expression: Expr, options: &mut SearchOptions, scope: ExeScope) -> Expr {
    if matches!(scope, ExeScope::Any) {
        return expression;
    }
    options.files_only = true;
    let exe = Expr::Term(Term::AsciiExtension {
        suffix: ".exe".into(),
        sensitive: false,
    });
    let filter = if matches!(scope, ExeScope::Only) {
        exe
    } else {
        Expr::Not(Box::new(exe))
    };
    if matches!(expression, Expr::All) {
        filter
    } else {
        Expr::And(vec![filter, expression])
    }
}

/// Compare complete matching row values in bounded pre/post notification views.
/// This reuses the ordinary parser and matcher without scanning the main index
/// or building result-sort caches.
pub fn refresh_changes_affect_query(
    snapshots: &crate::engine::RefreshSnapshots,
    text: &str,
    options: &SearchOptions,
    scope: ExeScope,
) -> Result<bool> {
    anyhow::ensure!(
        snapshots.before.entries.len() == snapshots.before_ids.len()
            && snapshots.after.entries.len() == snapshots.after_ids.len(),
        "文件变化候选身份不完整"
    );
    let expression = parse_expression(&snapshots.before, text, options)?;
    let mut options = options.clone();
    let expression = with_exe_scope(expression, &mut options, scope);
    validate_content_scope(&snapshots.before, &expression)?;
    if has_modified_predicate(&expression) {
        return Ok(true);
    }
    let before = refresh_matching_rows(
        &snapshots.before,
        &snapshots.before_ids,
        &expression,
        &options,
    );
    let after = refresh_matching_rows(
        &snapshots.after,
        &snapshots.after_ids,
        &expression,
        &options,
    );
    Ok(before != after)
}

fn refresh_matching_rows<'a>(
    index: &'a Index,
    original_ids: &[u32],
    expression: &Expr,
    options: &SearchOptions,
) -> Vec<(u32, &'a str, &'a str, u16, u64, u64)> {
    let mut rows = Vec::new();
    let mut full_path = String::new();
    let mut phonetic = PhoneticScratch::default();
    for (id, entry) in index.entries.iter().enumerate() {
        if entry.attributes & DELETED != 0
            || (options.files_only && entry.attributes & DIRECTORY != 0)
            || (options.folders_only && entry.attributes & DIRECTORY == 0)
        {
            continue;
        }
        let mut candidate = Candidate {
            index,
            names: &index.names,
            id,
            full_path: &mut full_path,
            has_path: false,
        };
        if candidate.matches(expression, &mut phonetic) {
            rows.push((
                original_ids[id],
                index.parent_path(id),
                index.name(id),
                entry.attributes,
                index.entry_size(id),
                u64::from(entry.modified),
            ));
        }
    }
    rows.sort_unstable();
    rows
}

fn search_exact_parent(
    index: &Index,
    expression: &Expr,
    matcher: &Matcher,
    options: &SearchOptions,
    limit: usize,
    started: Instant,
) -> Result<Option<SearchResult>> {
    // Larger scopes or long incremental tails use the existing parallel scan.
    const CANDIDATE_LIMIT: usize = 32_768;
    let sorted = index.sorted_entry_count();
    if sorted == 0 {
        return Ok(None);
    }
    let tail = sorted..index.entries.len();
    let Some(mut budget) = CANDIDATE_LIMIT.checked_sub(tail.len()) else {
        return Ok(None);
    };
    let mut ranges = Vec::new();
    // Match stored directory strings with query semantics, including any
    // Unicode case aliases. The filesystem's identity rules differ.
    for (parent, directory) in index.directories.iter().enumerate() {
        if matcher.matches_parent(directory) {
            let range = index.parent_range(parent as u32);
            if !range.is_empty() {
                let Some(remaining) = budget.checked_sub(range.len()) else {
                    return Ok(None);
                };
                budget = remaining;
                ranges.push(range);
            }
        }
    }
    let mut ids = Vec::new();
    let mut total = 0;
    let mut scratch = String::new();
    let mut phonetic_scratch = PhoneticScratch::default();
    if !(options.files_only && options.folders_only) {
        // Base ranges are disjoint. The unsorted tail can contain children of
        // both new and existing parents; all candidates run the full AST.
        for id in ranges.into_iter().chain(std::iter::once(tail)).flatten() {
            let Some(mut candidate) = checked_candidate(index, id, options, &mut scratch)? else {
                continue;
            };
            if candidate.matches(expression, &mut phonetic_scratch) {
                total += 1;
                if limit != 0 {
                    ids.push(id as u32);
                }
            }
        }
    }
    let compare = |a: &u32, b: &u32| compare_ids(index, index.names.as_str(), *a, *b, options.sort);
    if ids.len() > limit {
        ids.select_nth_unstable_by(limit, compare);
        ids.truncate(limit);
    }
    ids.sort_unstable_by(compare);
    Ok(Some(SearchResult {
        ids: Arc::new(ids),
        total,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    }))
}

fn search_general(
    index: &Index,
    mut expression: Expr,
    options: &SearchOptions,
    limit: usize,
    started: Instant,
) -> Result<SearchResult> {
    let live = (index.stats.files + index.stats.folders) as usize;
    if complete_empty_name_result(&expression, options, limit, live)
        && let Some(ids) = index.reconcile_verified_wake_order(options.sort)?
    {
        return Ok(SearchResult {
            ids,
            total: live,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        });
    }
    if let Some(pool) = crate::parallel::pool(index.entries.len()) {
        if options.sort == SortOrder::Name
            && (1..=MAX_TYPED_PREFIX).contains(&limit)
            && limit < index.entries.len()
            && let Some(kind) = bounded_type(&expression, options)
        {
            let prefix = match index
                .typed_name_prefix()
                .filter(|cached| cached.limit >= limit)
            {
                Some(cached) => cached,
                None => {
                    let prefix = Arc::new(pool.install(|| build_typed_name_prefix(index, limit))?);
                    index.publish_typed_name_prefix(Arc::clone(&prefix));
                    prefix
                }
            };
            return Ok(prefix.result(kind, limit, started));
        }
        return pool.install(|| search_parallel(index, expression, options, limit, started));
    }
    const SPARSE_LIMIT: usize = 4096;
    if !matches!(options.sort, SortOrder::Name | SortOrder::Preferred)
        || limit == 0
        || index.entries.len() < 8192
        || (options.sort == SortOrder::Preferred
            && !complete_empty_name_result(&expression, options, limit, live)
            && !index.has_complete_order(options.sort))
    {
        return search_reference_parsed(index, expression, options, limit, started);
    }
    prepare_directory_predicates(&mut expression, index, &mut (16 * 1024 * 1024))?;
    let names = index.names.as_str();
    let compare = |keys, a, b| compare_ordered_name_ids(index, keys, a, b, options.sort);
    let mut sparse = Vec::with_capacity(SPARSE_LIMIT);
    let mut bitmap: Option<Vec<u64>> = None;
    let mut total = 0usize;
    let mut scratch = String::new();
    let mut phonetic_scratch = PhoneticScratch::default();
    if !(options.files_only && options.folders_only) {
        for (id, entry) in index.entries.iter().enumerate() {
            if entry.attributes & DELETED != 0 {
                continue;
            }
            let start = entry.name_start as usize;
            let end = start
                .checked_add(entry.name_len as usize)
                .context("索引文件名边界溢出。")?;
            if names.get(start..end).is_none() || entry.parent as usize >= index.directories.len() {
                bail!("索引文件名或父目录边界损坏。");
            }
            let directory = entry.attributes & DIRECTORY != 0;
            if (options.files_only && directory) || (options.folders_only && !directory) {
                continue;
            }
            let mut candidate = Candidate {
                index,
                names,
                id,
                full_path: &mut scratch,
                has_path: false,
            };
            if !candidate.matches(&expression, &mut phonetic_scratch) {
                continue;
            }
            total += 1;
            if let Some(words) = bitmap.as_mut() {
                words[id / 64] |= 1u64 << (id % 64);
            } else if sparse.len() < SPARSE_LIMIT {
                sparse.push(id as u32);
            } else {
                let mut words = vec![0u64; index.entries.len().div_ceil(64)];
                for previous in sparse.drain(..) {
                    words[previous as usize / 64] |= 1u64 << (previous % 64);
                }
                words[id / 64] |= 1u64 << (id % 64);
                bitmap = Some(words);
            }
        }
    }
    let ids = if let Some(words) = bitmap {
        let order = index.complete_order_snapshot(options.sort)?;
        let keys = index.existing_name_prefix_keys();
        let matched = |id: u32| {
            words
                .get(id as usize / 64)
                .is_some_and(|word| word & (1u64 << (id % 64)) != 0)
                && index
                    .entries
                    .get(id as usize)
                    .is_some_and(|entry| entry.attributes & DELETED == 0)
        };
        if let Some(ids) =
            shared_complete_name_result(&expression, options, limit, total, &order, &matched)
        {
            return Ok(SearchResult {
                ids,
                total,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            });
        }
        let mut dirty: Vec<u32> = order
            .dirty_ids
            .iter()
            .copied()
            .filter(|id| matched(*id))
            .collect();
        dirty.sort_unstable_by(|a, b| compare(keys, *a, *b));
        dirty.dedup();
        let mut base = order
            .base
            .iter()
            .copied()
            .filter(|id| !order.is_dirty(*id) && matched(*id))
            .peekable();
        let mut delta = dirty.into_iter().peekable();
        let wanted = total.min(limit);
        let mut result = Vec::with_capacity(wanted);
        while result.len() < wanted {
            let next = match (base.peek(), delta.peek()) {
                (Some(a), Some(b)) if compare(keys, *a, *b).is_le() => base.next(),
                (Some(_), Some(_)) => delta.next(),
                (Some(_), None) => base.next(),
                (None, Some(_)) => delta.next(),
                (None, None) => break,
            };
            if let Some(id) = next {
                result.push(id);
            }
        }
        if result.len() != wanted {
            bail!("实验名称缓存与匹配结果数量不符，请重新建立索引。");
        }
        let result = Arc::new(result);
        if complete_empty_name_result(&expression, options, limit, total) && result.len() == total {
            // The merged IDs already are in the exact requested order. This
            // optional cache commit shares their allocation, never copies it.
            // Allocation failure or a racing cache change leaves a correct
            // result usable and keeps the previous cache intact.
            let _ = index.publish_complete_name_order(&result, &order);
        }
        result
    } else {
        let keys = index.existing_name_prefix_keys();
        sparse.sort_unstable_by(|a, b| compare(keys, *a, *b));
        sparse.truncate(limit);
        Arc::new(sparse)
    };
    Ok(SearchResult {
        ids,
        total,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

fn search_parallel(
    index: &Index,
    mut expression: Expr,
    options: &SearchOptions,
    limit: usize,
    started: Instant,
) -> Result<SearchResult> {
    prepare_directory_predicates(&mut expression, index, &mut (16 * 1024 * 1024))?;
    if options.files_only && options.folders_only {
        return Ok(SearchResult {
            ids: Arc::new(Vec::new()),
            total: 0,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        });
    }
    let cap = limit.min(index.entries.len());
    if complete_empty_name_result(&expression, options, cap, index.entries.len())
        && !index.has_complete_order(options.sort)
    {
        // Every live entry matches. Validate the source before the cold sort,
        // then share its new immutable order without a redundant bitmap and
        // random walk over the sorted IDs.
        let chunk_len = index
            .entries
            .len()
            .div_ceil(crate::parallel::scan_tasks_for(index.entries.len()));
        let total = index
            .entries
            .par_chunks(chunk_len)
            .map(|chunk| {
                let mut total = 0;
                for entry in chunk {
                    if entry.attributes & DELETED == 0 {
                        check_live_entry(index, entry)?;
                        total += 1;
                    }
                }
                Ok::<_, anyhow::Error>(total)
            })
            .try_reduce(|| 0usize, |left, right| Ok(left + right))?;
        let order = index.complete_order_snapshot(options.sort)?;
        if order.dirty_ids.is_empty() && order.base.len() == total {
            return Ok(SearchResult {
                ids: order.base,
                total,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            });
        }
    }
    // Only this optimized path prepares an optional candidate upper bound.
    // Building the table is inside the real request's elapsed time; empty,
    // complex and explicitly scoped terms do not touch its lazy constructor.
    let name_filter = prepare_name_filter(index, &expression);
    // A cold bounded request needs only K results, not an N-entry sorted
    // index. Each disjoint chunk keeps its exact top K; their union contains
    // the global top K under the same total ordering as search_reference.
    let (ids, total) = if !matches!(options.sort, SortOrder::Name | SortOrder::Preferred)
        || cap == 0
        || ((cap < index.entries.len() || options.sort == SortOrder::Preferred)
            && !index.has_complete_order(options.sort))
    {
        let (ids, total) = parallel_top_k(index, &expression, options, cap, name_filter)?;
        (Arc::new(ids), total)
    } else {
        parallel_name_order(index, &expression, options, cap, name_filter)?
    };
    Ok(SearchResult {
        ids,
        total,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

#[derive(Clone, Copy)]
struct NameFilter<'a> {
    grams: &'a crate::name_gram::NameGram,
    required: u32,
}

fn simple_name_gram_mask(expression: &Expr) -> Option<u32> {
    let Expr::Term(Term::Text(
        Target::Name,
        Matcher::Literal {
            text,
            ascii: true,
            whole: false,
            ..
        },
    )) = expression
    else {
        return None;
    };
    // The single table's gram width owns the minimum length; do not duplicate
    // a threshold here when switching the experiment from three bytes to two.
    crate::name_gram::query_mask(text)
}

fn prepare_name_filter<'a>(index: &'a Index, expression: &Expr) -> Option<NameFilter<'a>> {
    let (grams, required) = if let Expr::Term(Term::AsciiExtension { suffix, .. }) = expression {
        (
            index.existing_name_gram()?,
            crate::name_gram::query_mask(suffix)?,
        )
    } else {
        let required = simple_name_gram_mask(expression)?;
        (index.name_gram_snapshot()?, required)
    };
    // A missing/unsupported cache is merely an optimization miss. Keep the
    // complete original scan rather than risking a stale range or lost IDs.
    if grams.len() != index.entries.len() {
        return None;
    }
    Some(NameFilter { grams, required })
}

fn checked_candidate<'a>(
    index: &'a Index,
    id: usize,
    options: &SearchOptions,
    scratch: &'a mut String,
) -> Result<Option<Candidate<'a>>> {
    let entry = &index.entries[id];
    if entry.attributes & DELETED != 0 {
        return Ok(None);
    }
    check_live_entry(index, entry)?;
    let directory = entry.attributes & DIRECTORY != 0;
    if (options.files_only && directory) || (options.folders_only && !directory) {
        return Ok(None);
    }
    Ok(Some(Candidate {
        index,
        names: index.names.as_str(),
        id,
        full_path: scratch,
        has_path: false,
    }))
}

#[inline]
fn check_live_entry(index: &Index, entry: &crate::engine::Entry) -> Result<()> {
    let start = entry.name_start as usize;
    let end = start
        .checked_add(entry.name_len as usize)
        .context("索引文件名边界溢出。")?;
    if index.names.get(start..end).is_none() || entry.parent as usize >= index.directories.len() {
        bail!("索引文件名或父目录边界损坏。");
    }
    Ok(())
}

const MAX_TYPED_PREFIX: usize = 1024;

enum BoundedType {
    All,
    Directory(bool),
}

fn bounded_type(expression: &Expr, options: &SearchOptions) -> Option<BoundedType> {
    let selected = match (options.files_only, options.folders_only) {
        (false, false) => None,
        (true, false) => Some(false),
        (false, true) => Some(true),
        (true, true) => return None,
    };
    match expression {
        Expr::All => Some(selected.map_or(BoundedType::All, BoundedType::Directory)),
        Expr::Term(Term::IsDirectory(dir)) if selected.is_none_or(|s| s == *dir) => {
            Some(BoundedType::Directory(*dir))
        }
        _ => None,
    }
}

/// A single validated scan yields the exact bounded Name prefixes of each
/// type. The union of the two prefixes contains the global prefix. Small
/// shared results are invalidated when a live entry or its ordering changes.
#[derive(Debug)]
pub(crate) struct TypedNamePrefix {
    pub(crate) limit: usize,
    by_kind: [Arc<Vec<u32>>; 2],
    all: Arc<Vec<u32>>,
    totals: [usize; 2],
}

impl TypedNamePrefix {
    pub(crate) fn capacity_bytes(&self) -> usize {
        (self.all.capacity() + self.by_kind.iter().map(|ids| ids.capacity()).sum::<usize>()) * 4
    }

    fn result(&self, kind: BoundedType, limit: usize, started: Instant) -> SearchResult {
        let (ids, total) = match kind {
            BoundedType::All => (&self.all, self.totals.iter().sum()),
            BoundedType::Directory(dir) => {
                let slot = usize::from(dir);
                (&self.by_kind[slot], self.totals[slot])
            }
        };
        SearchResult {
            ids: if ids.len() <= limit {
                Arc::clone(ids)
            } else {
                Arc::new(ids[..limit].to_vec())
            },
            total,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        }
    }
}

#[inline]
fn add_top_k(
    ids: &mut Vec<u32>,
    id: u32,
    cap: usize,
    bounded: bool,
    compare: &impl Fn(u32, u32) -> Ordering,
) {
    if ids.len() < cap {
        ids.push(id);
        if bounded && ids.len() == cap {
            heapify(ids, compare);
        }
    } else if compare(id, ids[0]).is_lt() {
        ids[0] = id;
        heap_sift_down(ids, 0, compare);
    }
}

fn heapify(ids: &mut [u32], compare: &impl Fn(u32, u32) -> Ordering) {
    for root in (0..ids.len() / 2).rev() {
        heap_sift_down(ids, root, compare);
    }
}

// Each chunk keeps the exact first K candidates, and each local min-heap
// exposes its next candidate. The head heap tracks one row per nonempty
// chunk, so the coordinator compares only entries needed to emit K rows.
fn merge_top_k_heaps(
    mut chunks: Vec<(Vec<u32>, usize)>,
    wanted: usize,
    compare: impl Fn(u32, u32) -> Ordering,
) -> Vec<u32> {
    let mut heads: Vec<u32> = chunks
        .iter()
        .enumerate()
        .filter_map(|(slot, (ids, _))| (!ids.is_empty()).then_some(slot as u32))
        .collect();
    let reverse = |a, b| compare(b, a);
    let by_head = |chunks: &[(Vec<u32>, usize)], a: u32, b: u32| {
        reverse(chunks[a as usize].0[0], chunks[b as usize].0[0])
    };
    heapify(&mut heads, &|a, b| by_head(&chunks, a, b));
    let mut output = Vec::with_capacity(wanted);
    while output.len() < wanted {
        let Some(&slot) = heads.first() else {
            break;
        };
        let local = &mut chunks[slot as usize].0;
        output.push(local.swap_remove(0));
        if output.len() == wanted {
            break;
        }
        if local.is_empty() {
            heads.swap_remove(0);
        } else {
            heap_sift_down(local, 0, &reverse);
        }
        if !heads.is_empty() {
            heap_sift_down(&mut heads, 0, &|a, b| by_head(&chunks, a, b));
        }
    }
    output
}

fn finalize_top_k(ids: &mut Vec<u32>, cap: usize, compare: impl Fn(u32, u32) -> Ordering + Sync) {
    if ids.len() > cap {
        ids.select_nth_unstable_by(cap, |a, b| compare(*a, *b));
        ids.truncate(cap);
    }
    crate::parallel::sort_unstable_by(ids, |a, b| compare(*a, *b));
}

fn build_typed_name_prefix(index: &Index, limit: usize) -> Result<TypedNamePrefix> {
    let keys = index.name_prefix_keys();
    let compare = |a, b| compare_name_ids_keyed(index, keys, a, b);
    let chunk_len = index
        .entries
        .len()
        .div_ceil(crate::parallel::scan_tasks_for(index.entries.len()));
    let chunks: Result<Vec<_>> = index
        .entries
        .par_chunks(chunk_len)
        .enumerate()
        .map(|(chunk, entries)| {
            let cap = limit.min(entries.len());
            let mut ids = [Vec::with_capacity(cap), Vec::with_capacity(cap)];
            let mut totals = [0usize; 2];
            for (offset, entry) in entries.iter().enumerate() {
                if entry.attributes & DELETED != 0 {
                    continue;
                }
                check_live_entry(index, entry)?;
                let kind = usize::from(entry.is_dir());
                totals[kind] += 1;
                add_top_k(
                    &mut ids[kind],
                    (chunk * chunk_len + offset) as u32,
                    cap,
                    cap < entries.len(),
                    &compare,
                );
            }
            Ok((ids, totals))
        })
        .collect();
    let mut totals = [0usize; 2];
    let mut groups = [Vec::new(), Vec::new()];
    for (mut ids, counts) in chunks? {
        for i in 0..2 {
            groups[i].append(&mut ids[i]);
            totals[i] += counts[i];
        }
    }
    // Store compact output only. The chunk heaps are temporary allocations.
    let by_kind = groups.map(|mut ids| {
        finalize_top_k(&mut ids, limit, compare);
        Arc::new(ids.as_slice().to_vec())
    });
    let mut all: Vec<_> = by_kind.iter().flat_map(|ids| ids.iter().copied()).collect();
    finalize_top_k(&mut all, limit, compare);
    Ok(TypedNamePrefix {
        limit,
        by_kind,
        all: Arc::new(all.as_slice().to_vec()),
        totals,
    })
}

fn parallel_top_k(
    index: &Index,
    expression: &Expr,
    options: &SearchOptions,
    cap: usize,
    name_filter: Option<NameFilter<'_>>,
) -> Result<(Vec<u32>, usize)> {
    const MAX_MERGE_TOP_K: usize = 1024;
    // Limit matching tasks, not process threads: key construction and sorting
    // still use the dedicated pool's full worker allowance.
    let chunk_len = index
        .entries
        .len()
        .div_ceil(crate::parallel::scan_tasks_for(index.entries.len()));
    let merge_heaps = options.sort == SortOrder::Name
        && (1..=MAX_MERGE_TOP_K).contains(&cap)
        && cap < index.entries.len()
        && index.entries.len().div_ceil(chunk_len) >= 8;
    let name_sort = matches!(options.sort, SortOrder::Name | SortOrder::Preferred);
    let keys = if cap != 0 {
        query_name_prefix_keys(index, options.sort)
    } else {
        None
    };
    let compare = |a, b| {
        if name_sort {
            compare_ordered_name_ids(index, keys, a, b, options.sort)
        } else {
            compare_ids(index, index.names.as_str(), a, b, options.sort)
        }
    };
    let chunks: Result<Vec<_>> = index
        .entries
        .par_chunks(chunk_len)
        .enumerate()
        .map(|(chunk, entries)| {
            let chunk_cap = cap.min(entries.len());
            let bounded = chunk_cap < entries.len();
            let mut ids = Vec::with_capacity(chunk_cap.min(4096));
            let mut total = 0usize;
            let mut scratch = String::new();
            let mut phonetic_scratch = PhoneticScratch::default();
            let begin = chunk * chunk_len;
            let end = begin + entries.len();
            let mut visit = |id| -> Result<()> {
                let Some(mut candidate) = checked_candidate(index, id, options, &mut scratch)?
                else {
                    return Ok(());
                };
                if !candidate.matches(expression, &mut phonetic_scratch) {
                    return Ok(());
                }
                total += 1;
                if chunk_cap == 0 {
                    return Ok(());
                }
                let id = id as u32;
                add_top_k(&mut ids, id, chunk_cap, bounded, &compare);
                Ok(())
            };
            if let Some(filter) = name_filter {
                filter
                    .grams
                    .candidates(filter.required, begin..end)
                    .try_for_each(&mut visit)?;
            } else {
                // Preserve a plain Range loop for every ineligible term.
                (begin..end).try_for_each(visit)?;
            }
            if merge_heaps {
                heapify(&mut ids, &|a, b| compare(b, a));
            }
            Ok((ids, total))
        })
        .collect();
    let chunks = chunks?;
    let total = chunks.iter().map(|(_, count)| count).sum();
    if merge_heaps {
        return Ok((merge_top_k_heaps(chunks, cap.min(total), compare), total));
    }
    let retained = chunks.iter().map(|(ids, _)| ids.len()).sum();
    let mut ids = Vec::with_capacity(retained);
    for (mut local, _) in chunks {
        ids.append(&mut local);
    }
    finalize_top_k(&mut ids, cap, compare);
    Ok((ids, total))
}

fn parallel_name_order(
    index: &Index,
    expression: &Expr,
    options: &SearchOptions,
    cap: usize,
    name_filter: Option<NameFilter<'_>>,
) -> Result<(Arc<Vec<u32>>, usize)> {
    let mut words = vec![0u64; index.entries.len().div_ceil(64)];
    let chunk_words = words
        .len()
        .div_ceil(crate::parallel::scan_tasks_for(index.entries.len()));
    let total: Result<usize> = words
        .par_chunks_mut(chunk_words)
        .enumerate()
        .map(|(chunk, words)| {
            let begin = chunk * chunk_words * 64;
            let end = (begin + words.len() * 64).min(index.entries.len());
            let mut total = 0usize;
            let mut scratch = String::new();
            let mut phonetic_scratch = PhoneticScratch::default();
            let mut visit = |id| -> Result<()> {
                let Some(mut candidate) = checked_candidate(index, id, options, &mut scratch)?
                else {
                    return Ok(());
                };
                if candidate.matches(expression, &mut phonetic_scratch) {
                    let local = id - begin;
                    words[local / 64] |= 1u64 << (local % 64);
                    total += 1;
                }
                Ok(())
            };
            if let Some(filter) = name_filter {
                let gram_block = crate::name_gram::BLOCK;
                let block_count = (end - begin).div_ceil(gram_block);
                for offset in 0..block_count {
                    let block = begin / gram_block + offset;
                    // One plane intersection per 32 IDs, never per entry.
                    let mut candidates = filter.grams.candidate_mask(block, filter.required);
                    while candidates != 0 {
                        let id = block * gram_block + candidates.trailing_zeros() as usize;
                        if id >= end {
                            break;
                        }
                        visit(id)?;
                        candidates &= candidates - 1;
                    }
                }
            } else {
                (begin..end).try_for_each(visit)?;
            }
            Ok(total)
        })
        .try_reduce(|| 0usize, |a, b| Ok(a + b));
    let total = total?;
    if total <= 4096 {
        let mut ids = Vec::with_capacity(total.min(cap));
        for (offset, &word) in words.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                ids.push((offset * 64 + bits.trailing_zeros() as usize) as u32);
                bits &= bits - 1;
            }
        }
        // A zero- or one-row result needs no comparisons. Avoid building a
        // prefix for every indexed name just to display this first result.
        if ids.len() > 1 {
            let keys = query_name_prefix_keys(index, options.sort);
            ids.sort_unstable_by(|a, b| {
                compare_ordered_name_ids(index, keys, *a, *b, options.sort)
            });
        }
        ids.truncate(cap);
        return Ok((Arc::new(ids), total));
    }
    let order = index.complete_order_snapshot(options.sort)?;
    let keys = query_name_prefix_keys(index, options.sort);
    let compare = |a, b| compare_ordered_name_ids(index, keys, a, b, options.sort);
    // checked_candidate sets these bits only for live, validated IDs; the
    // shared Index cannot change during the sorted pass.
    let matched = |id: u32| {
        words
            .get(id as usize / 64)
            .is_some_and(|word| word & (1u64 << (id % 64)) != 0)
    };
    if let Some(ids) =
        shared_complete_name_result(expression, options, cap, total, &order, &matched)
    {
        return Ok((ids, total));
    }
    let mut dirty: Vec<_> = order
        .dirty_ids
        .iter()
        .copied()
        .filter(|id| matched(*id))
        .collect();
    crate::parallel::sort_unstable_by(&mut dirty, |a, b| compare(*a, *b));
    dirty.dedup();
    let mut base = order
        .base
        .iter()
        .copied()
        .filter(|id| !order.is_dirty(*id) && matched(*id))
        .peekable();
    let mut delta = dirty.into_iter().peekable();
    let wanted = total.min(cap);
    let mut ids = Vec::with_capacity(wanted);
    while ids.len() < wanted {
        let next = match (base.peek(), delta.peek()) {
            (Some(a), Some(b)) if compare(*a, *b).is_le() => base.next(),
            (Some(_), Some(_)) => delta.next(),
            (Some(_), None) => base.next(),
            (None, Some(_)) => delta.next(),
            (None, None) => break,
        };
        if let Some(id) = next {
            ids.push(id);
        }
    }
    if ids.len() != wanted {
        bail!("名称顺序缓存与匹配结果数量不符，请重新建立索引。");
    }
    let ids = Arc::new(ids);
    if complete_empty_name_result(expression, options, cap, total) && ids.len() == total {
        let _ = index.publish_complete_name_order(&ids, &order);
    }
    Ok((ids, total))
}

fn complete_empty_name_result(
    expression: &Expr,
    options: &SearchOptions,
    cap: usize,
    total: usize,
) -> bool {
    matches!(expression, Expr::All)
        && matches!(options.sort, SortOrder::Name | SortOrder::Preferred)
        && !options.files_only
        && !options.folders_only
        && cap >= total
}

/// The normal result Vec and a clean full order contain the same IDs for
/// an unfiltered empty query. Keep the full bitmap/live validation, then share
/// only the immutable base allocation. Do not retain the snapshot's dirty
/// buffers: a long-lived UI reference to them would make watch updates copy.
fn shared_complete_name_result(
    expression: &Expr,
    options: &SearchOptions,
    cap: usize,
    total: usize,
    order: &crate::engine::NameOrderSnapshot,
    matched: &impl Fn(u32) -> bool,
) -> Option<Arc<Vec<u32>>> {
    if !complete_empty_name_result(expression, options, cap, total)
        || !order.dirty_ids.is_empty()
        || order.base.len() != total
        || !order
            .base
            .iter()
            .all(|&id| !order.is_dirty(id) && matched(id))
    {
        return None;
    }
    Some(Arc::clone(&order.base))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_snapshot_matching_preserves_unicode_phonetic_regex_and_filters() {
        let snapshot = |name: &str, attributes, size| {
            let mut index = Index::empty();
            index.directories =
                crate::directory_pool::DirectoryPool::from_strings(vec![r"C:\中文目录".into()])
                    .unwrap();
            index.names = name.into();
            index.entries.push(crate::engine::Entry {
                name_start: 0,
                name_len: name.len() as u16,
                parent: 0,
                attributes,
                size,
                modified: 1,
            });
            index
        };
        let affects =
            |before: &Index, after: &Index, text: &str, options: &SearchOptions, scope| {
                let copy = |index: &Index| {
                    Index::from_parts(
                        index.entries.clone(),
                        index.names.clone(),
                        vec![r"C:\中文目录".into()],
                        crate::engine::IndexStats {
                            files: u64::from(!index.entries[0].is_dir()),
                            folders: u64::from(index.entries[0].is_dir()),
                            ..Default::default()
                        },
                    )
                    .unwrap()
                };
                refresh_changes_affect_query(
                    &crate::engine::RefreshSnapshots {
                        before: copy(before),
                        after: copy(after),
                        before_ids: vec![11],
                        after_ids: vec![11],
                    },
                    text,
                    options,
                    scope,
                )
            };
        let before = snapshot("陈目标.txt", 0, 2);
        let after = snapshot("陈目标.txt", 0, 8);
        let options = SearchOptions {
            phonetic: true,
            ..Default::default()
        };
        for (text, wanted) in [
            ("目标", true),
            ("other", false),
            ("if", true),
            ("<目标|other> ext:txt", true),
            ("!ext:txt 目标", false),
            ("目标 size:>4", true),
            ("parent:C:\\中文目录 目标", true),
        ] {
            assert_eq!(
                affects(&before, &after, text, &options, ExeScope::Any).unwrap(),
                wanted,
                "{text}"
            );
        }
        assert!(
            !affects(
                &before,
                &after,
                "if",
                &SearchOptions::default(),
                ExeScope::Any
            )
            .unwrap()
        );
        let regex = SearchOptions {
            regex: true,
            ..options.clone()
        };
        assert!(affects(&before, &after, "^陈.*txt$", &regex, ExeScope::Any).unwrap());
        assert!(!affects(&before, &after, "^other", &regex, ExeScope::Any).unwrap());
        assert!(!affects(&before, &after, "目标", &options, ExeScope::Only).unwrap());
        assert!(affects(&before, &after, "目标", &options, ExeScope::Exclude).unwrap());
        let folder = snapshot("陈目标.txt", DIRECTORY, 8);
        assert!(
            affects(
                &before,
                &folder,
                "目标",
                &SearchOptions {
                    folders_only: true,
                    ..options.clone()
                },
                ExeScope::Any
            )
            .unwrap()
        );
        assert!(
            affects(
                &before,
                &folder,
                "目标",
                &SearchOptions {
                    files_only: true,
                    ..options.clone()
                },
                ExeScope::Any
            )
            .unwrap()
        );
        assert!(affects(&before, &before, "dm:today", &options, ExeScope::Any).unwrap());
        let replacement = crate::engine::RefreshSnapshots {
            before: snapshot("陈目标.txt", 0, 2),
            after: snapshot("陈目标.txt", 0, 2),
            before_ids: vec![11],
            after_ids: vec![29],
        };
        assert!(
            refresh_changes_affect_query(&replacement, "目标", &options, ExeScope::Any).unwrap()
        );
    }

    #[test]
    fn exe_category_intersects_or_regex_and_file_type() {
        let mut index = Index::empty();
        index.directories =
            crate::directory_pool::DirectoryPool::from_strings(vec!["root".into()]).unwrap();
        for (name, attributes) in [
            ("目标.EXE", 0),
            ("目标.txt", 0),
            ("目标.exe", DIRECTORY),
            ("关联.exe", 0),
            ("关联.txt", 0),
        ] {
            let name_start = index.names.len() as u32;
            index.names.push_str(name);
            index.entries.push(crate::engine::Entry {
                name_start,
                name_len: name.len() as u16,
                parent: 0,
                attributes,
                size: 0,
                modified: 0,
            });
        }
        let collect = |text, options: &SearchOptions, scope| {
            let (results, _) =
                search_with_exe_scope(&index, text, options, scope, usize::MAX).unwrap();
            let mut ids = results.ids.as_ref().clone();
            ids.sort_unstable();
            ids
        };
        let options = SearchOptions {
            case_sensitive: true,
            ..Default::default()
        };
        assert_eq!(collect("目标|关联", &options, ExeScope::Only), [0, 3]);
        assert_eq!(collect("目标|关联", &options, ExeScope::Exclude), [1, 4]);
        assert!(collect("folder:", &options, ExeScope::Only).is_empty());
        let options = SearchOptions {
            regex: true,
            ..options
        };
        assert_eq!(collect("^目标", &options, ExeScope::Only), [0]);
    }

    #[test]
    fn prefix_fast_path_matches_folded_numeric_tokens() {
        fn folded_reference(name: &str) -> u64 {
            let folded: String = name.chars().flat_map(char::to_lowercase).collect();
            let mut bytes = Vec::new();
            let mut remaining = folded.as_bytes();
            while let Some(&first) = remaining.first() {
                if first.is_ascii_digit() {
                    let len = remaining
                        .iter()
                        .take_while(|byte| byte.is_ascii_digit())
                        .count();
                    let run = &remaining[..len];
                    let start = run.iter().position(|&digit| digit != b'0').unwrap_or(len);
                    let digits = &run[start..];
                    bytes.push(b'0');
                    let marker = u8::try_from(digits.len() + 1).unwrap_or(u8::MAX);
                    bytes.push(marker);
                    if marker == u8::MAX {
                        break;
                    }
                    bytes.extend_from_slice(digits);
                    remaining = &remaining[len..];
                } else {
                    bytes.push(first);
                    remaining = &remaining[1..];
                }
            }
            bytes.resize(8, 0);
            u64::from_be_bytes(bytes.try_into().unwrap())
        }

        let check = |name: &str| {
            assert_eq!(stem_prefix_key(name), folded_reference(name), "{name:?}");
        };
        // Every ASCII byte (including NUL/control/DEL) at every key position,
        // plus every shorter padded prefix. The key helper accepts &str;
        // filename validation remains at its existing independent boundary.
        for position in 0..8 {
            for byte in 0u8..=127 {
                let mut bytes = *b"ABCDEFGH";
                bytes[position] = byte;
                let name = std::str::from_utf8(&bytes).unwrap();
                for len in 0..=8 {
                    check(&name[..len]);
                }
            }
        }
        // Unicode before/at/crossing byte eight stays on the original path.
        // Unicode after eight ASCII bytes cannot affect the encoded key.
        let ascii = "ABCDEFGHI";
        for ch in [
            'İ', 'ı', 'K', 'ſ', 'é', 'Σ', 'ß', 'ẞ', '文', '𐐀', '😀', '\u{0307}',
        ] {
            for len in 0..=9 {
                check(&format!("{}{ch}TAIL", &ascii[..len]));
            }
        }
        for name in [
            "",
            "I",
            "i",
            "K",
            "k",
            "S",
            "s",
            "IKS",
            "IİıKKSſ",
            "ABCDEFGé",
            "ABCDEFİZ",
            "ABCDEFGİZ",
            "ABCDEFG😀",
            "ABCDEFGHİ",
            "ABCDEFGHé",
            "ABCDEFGH😀",
            "abcdefghİ",
            "\0",
            "a\0B",
            "ab\u{001f}CD",
            "abcdefg\u{007f}",
        ] {
            check(name);
        }
        check(&format!("ABCDEFGH{}", "İé😀".repeat(64)));
        assert_eq!(
            stem_prefix_key("IKS"),
            u64::from_be_bytes([b'i', b'k', b's', 0, 0, 0, 0, 0])
        );
        assert_eq!(
            stem_prefix_key("ABCDEFGHİ"),
            u64::from_be_bytes(*b"abcdefgh")
        );
    }

    #[test]
    fn top_k_heap_merge_preserves_order_when_chunks_run_out() {
        for descending in [false, true] {
            let compare = |a: u32, b: u32| if descending { b.cmp(&a) } else { a.cmp(&b) };
            let mut all = vec![7, 9, 3, 8, 2, 1, 4, 6, 5];
            all.sort_unstable_by(|&a, &b| compare(a, b));
            for wanted in [0, 1, 3, 7, 9] {
                let mut chunks = vec![
                    (vec![7, 9, 3], 3),
                    (vec![], 0),
                    (vec![8], 1),
                    (vec![2, 1, 4, 6], 4),
                    (vec![5], 1),
                ];
                for (ids, _) in &mut chunks {
                    heapify(ids, &|a, b| compare(b, a));
                }
                assert_eq!(merge_top_k_heaps(chunks, wanted, compare), all[..wanted]);
            }
        }
    }

    fn gram_fixture() -> Index {
        use crate::engine::Entry;
        let mut index = Index::empty();
        index.names = "filler.txt".into();
        index.directories =
            crate::directory_pool::DirectoryPool::from_strings(vec![r"C:\fixture".into()]).unwrap();
        index.entries = (0..50_017)
            .map(|_| Entry {
                name_start: 0,
                name_len: 10,
                parent: 0,
                attributes: 0,
                size: 1,
                modified: 1,
            })
            .collect();
        index.stats.files = index.entries.len() as u64;
        index
    }

    fn assert_matches_reference(
        index: &Index,
        text: &str,
        options: &SearchOptions,
        limit: usize,
    ) -> SearchResult {
        let actual = search(index, text, options, limit).unwrap();
        let expected = search_reference(index, text, options, limit).unwrap();
        assert_eq!(actual.total, expected.total, "{text}/{limit}");
        assert_eq!(actual.ids, expected.ids, "{text}/{limit}");
        actual
    }

    #[test]
    fn exact_parent_scope_preserves_unicode_aliases_live_entries_and_sorting() {
        use crate::engine::Entry;

        fn entry(names: &mut String, name: &str, parent: u32, attributes: u16, size: u32) -> Entry {
            let name_start = names.len() as u32;
            names.push_str(name);
            Entry {
                name_start,
                name_len: name.len() as u16,
                parent,
                attributes,
                size,
                modified: 100 - size,
            }
        }

        let mut names = String::new();
        let filler = entry(&mut names, "filler.txt", 3, 0, 1);
        let mut entries = vec![filler; 50_017];
        entries.extend([
            entry(&mut names, "zeta.txt", 0, 0, 7),
            entry(&mut names, "Alpha.txt", 1, 0, 21),
            entry(&mut names, "nested.txt", 2, 0, 11),
            entry(&mut names, "gone.txt", 0, DELETED, 22),
            entry(&mut names, "fake.txt", 0, DIRECTORY, 0),
        ]);
        let mut index = Index::from_parts(
            entries,
            names,
            [r"C:\Kent", r"c:\Kent\", r"C:\Kent\child", r"D:\other"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            crate::engine::IndexStats {
                files: 50_020,
                folders: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let new_alias = index.directories.push(r"C:\KENT").unwrap();
        index.entries.extend([
            entry(&mut index.names, "beta.txt", 0, 0, 2),
            entry(&mut index.names, "new.txt", new_alias, 0, 9),
            entry(&mut index.names, "unrelated.txt", 3, 0, 8),
            entry(&mut index.names, "tail-gone.txt", 0, DELETED, 11),
        ]);

        let text = r"parent:C:/Kent/ file: regex:[.]txt$";
        let default_options = SearchOptions::default();
        let expression = parse_expression(&index, text, &default_options).unwrap();
        let parent = required_parent(&expression).unwrap();
        assert!(parent.matches_parent(r"c:\Kent\"));
        assert!(!parent.matches_parent(r"C:\Kent\child"));
        let direct = search_exact_parent(
            &index,
            &expression,
            parent,
            &default_options,
            usize::MAX,
            Instant::now(),
        )
        .unwrap()
        .expect("a narrow parent uses its contiguous base and incremental tail");
        assert_eq!(direct.total, 4);

        for sort in [
            SortOrder::Name,
            SortOrder::Path,
            SortOrder::Size,
            SortOrder::Modified,
        ] {
            for limit in [0, 1, 3, usize::MAX] {
                let result = assert_matches_reference(
                    &index,
                    text,
                    &SearchOptions {
                        sort,
                        ..Default::default()
                    },
                    limit,
                );
                assert_eq!(result.total, 4);
            }
        }
        for (text, scoped, total) in [
            (r"case:parent:C:\Kent file:", true, 2),
            (r"parent:C:\Kent <file:|folder:>", true, 5),
            (r"<parent:C:\Kent|parent:C:\Kent\child>", false, 6),
            (r"!parent:C:\Kent", false, 50_019),
        ] {
            let (actual, scope) =
                search_with_parent_scope(&index, text, &default_options, 1).unwrap();
            let reference = search_reference(&index, text, &default_options, 1).unwrap();
            assert_eq!(actual.total, total, "{text}");
            assert_eq!(actual.total, reference.total, "{text}");
            assert_eq!(actual.ids, reference.ids, "{text}");
            assert_eq!(
                matches!(scope, SearchRefreshScope::ExactParent(_)),
                scoped,
                "{text}"
            );
        }
        let text = r"parent:C:\Kent <!dm:today|size:0>";
        let (actual, scope) = search_with_parent_scope(&index, text, &default_options, 1).unwrap();
        let reference = search_reference(&index, text, &default_options, 1).unwrap();
        assert_eq!(actual.total, reference.total);
        assert_eq!(actual.ids, reference.ids);
        assert!(matches!(scope, SearchRefreshScope::Dynamic));

        let text = r"parent:D:\other";
        let expression = parse_expression(&index, text, &default_options).unwrap();
        let parent = required_parent(&expression).unwrap();
        assert!(
            search_exact_parent(
                &index,
                &expression,
                parent,
                &default_options,
                1,
                Instant::now(),
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            assert_matches_reference(&index, text, &default_options, 1).total,
            50_018
        );
        assert!(!index.has_complete_order(SortOrder::Name));
    }

    fn assert_shares_name_base(index: &Index, result: &SearchResult) {
        let snapshot = index.name_order_snapshot().unwrap();
        assert!(Arc::ptr_eq(&result.ids, &snapshot.base));
        // Only this short-lived snapshot and the cache own these buffers.
        // A GUI result must not force future dirty-buffer updates to use COW.
        assert_eq!(Arc::strong_count(&snapshot.dirty_ids), 2);
        assert_eq!(Arc::strong_count(&snapshot.dirty_words), 2);
    }

    #[test]
    fn complete_empty_results_share_clean_order_with_preexisting_tombstones() {
        for count in [8193, 50_017] {
            let mut index = gram_fixture();
            index.entries.truncate(count);
            for id in [0, count / 2, count - 1] {
                index.entries[id].attributes |= DELETED;
            }
            index.stats.files = (count - 3) as u64;
            // Empty queries retain Expr::All semantics for these switches.
            let options = SearchOptions {
                case_sensitive: true,
                match_path: true,
                regex: true,
                phonetic: true,
                ..Default::default()
            };
            for text in ["", " \t\r\n"] {
                let result = assert_matches_reference(&index, text, &options, usize::MAX);
                assert_eq!(result.total, count - 3);
                assert_shares_name_base(&index, &result);
                let cloned = result.clone();
                assert!(Arc::ptr_eq(&result.ids, &cloned.ids));
                let reference = search_reference(&index, text, &options, usize::MAX).unwrap();
                assert!(!Arc::ptr_eq(&result.ids, &reference.ids));
            }
        }
    }

    #[test]
    fn bounded_nonempty_type_filtered_and_other_sorts_keep_independent_results() {
        let index = gram_fixture();
        let options = SearchOptions {
            phonetic: true,
            ..Default::default()
        };
        let full = assert_matches_reference(&index, "", &options, usize::MAX);
        assert_shares_name_base(&index, &full);
        for limit in [0, 1, 1000] {
            let result = assert_matches_reference(&index, "", &options, limit);
            assert!(!Arc::ptr_eq(&result.ids, &full.ids));
        }
        for text in ["filler", "*", "!absent"] {
            let result = assert_matches_reference(&index, text, &options, usize::MAX);
            assert_eq!(result.total, full.total);
            assert!(!Arc::ptr_eq(&result.ids, &full.ids));
        }
        for sort in [SortOrder::Path, SortOrder::Size, SortOrder::Modified] {
            let result = assert_matches_reference(
                &index,
                "",
                &SearchOptions {
                    sort,
                    ..options.clone()
                },
                usize::MAX,
            );
            assert!(!Arc::ptr_eq(&result.ids, &full.ids));
        }
        for (files_only, folders_only) in [(true, false), (false, true), (true, true)] {
            let result = assert_matches_reference(
                &index,
                "",
                &SearchOptions {
                    files_only,
                    folders_only,
                    ..options.clone()
                },
                usize::MAX,
            );
            assert!(!Arc::ptr_eq(&result.ids, &full.ids));
        }
    }

    #[test]
    fn shared_type_prefix_survives_live_folder_move_and_type_change() {
        use crate::engine::{Entry, IndexStats, ScanOptions};

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().to_owned();
        let old = root.join("a-folder");
        let new = root.join("b-folder");
        let ordinary_file = root.join("filler.txt");
        std::fs::create_dir(&old).unwrap();
        std::fs::write(&ordinary_file, b"filler").unwrap();
        let options = ScanOptions {
            roots: vec![root.clone()],
            excluded: Vec::new(),
            include_hidden: true,
        };
        let filler = Entry {
            name_start: 0,
            name_len: 10,
            parent: 0,
            attributes: 0,
            size: 5,
            modified: 1,
        };
        let count = crate::parallel::MIN_PARALLEL_ENTRIES;
        let mut entries = vec![filler; count];
        entries.push(Entry {
            name_start: 10,
            name_len: 8,
            attributes: DIRECTORY,
            size: 0,
            ..filler
        });
        let mut index = Index::from_parts(
            entries,
            "filler.txta-folder".to_owned(),
            vec![root.to_string_lossy().into_owned()],
            IndexStats {
                files: count as u64,
                folders: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let options_search = SearchOptions::default();
        let all = assert_matches_reference(&index, "", &options_search, 3);
        let first = assert_matches_reference(&index, "folder:", &options_search, 3);
        let second = search(&index, "folder:", &options_search, 3).unwrap();
        assert_eq!(first.total, 1);
        assert!(Arc::ptr_eq(&first.ids, &second.ids));
        assert_eq!(index.name(first.ids[0] as usize), "a-folder");
        assert_eq!(all.total, count + 1);
        assert!(!index.has_complete_order(SortOrder::Name));
        assert!(index.name_order_stats().typed_prefix_capacity_bytes <= MAX_TYPED_PREFIX * 12);

        std::fs::write(&ordinary_file, b"metadata changes only").unwrap();
        index.refresh_paths(&[ordinary_file], &options).unwrap();
        let metadata_only = search(&index, "", &options_search, 3).unwrap();
        assert!(!Arc::ptr_eq(&all.ids, &metadata_only.ids));
        assert_matches_reference(&index, "", &options_search, 3);
        assert!(index.entries().iter().any(|entry| entry.size == 21));

        std::fs::rename(&old, &new).unwrap();
        std::fs::write(&old, b"now a file").unwrap();
        index.refresh_paths(&[old, new], &options).unwrap();
        assert_eq!(index.name_order_stats().typed_prefix_capacity_bytes, 0);
        let changed = assert_matches_reference(&index, "folder:", &options_search, 3);
        assert_eq!(changed.total, 1);
        assert_eq!(index.name(changed.ids[0] as usize), "b-folder");
        let files = assert_matches_reference(&index, "file:", &options_search, 3);
        assert_eq!(files.total, count + 1);
        assert_eq!(index.name(files.ids[0] as usize), "a-folder");
    }

    #[test]
    fn ascii_extension_matches_only_the_final_dotted_suffix() {
        use crate::engine::{Entry, IndexStats};
        let names = [
            "陈.TxT",
            ".txt",
            "doc.txt.bak",
            "xtxt",
            "目录.txt",
            "old.K",
            "old.K",
        ];
        let mut arena = String::new();
        let mut entries = Vec::new();
        for (i, name) in names.iter().enumerate() {
            entries.push(Entry {
                name_start: arena.len() as u32,
                name_len: name.len() as u16,
                parent: 0,
                attributes: if i == 4 { DIRECTORY } else { 0 },
                size: 0,
                modified: 0,
            });
            arena.push_str(name);
        }
        let index = Index::from_parts(
            entries,
            arena,
            vec![r"C:\fixture".to_owned()],
            IndexStats {
                files: 6,
                folders: 1,
                ..Default::default()
            },
        )
        .unwrap();
        for (text, case_sensitive, expected) in [
            ("ext:.TXT", false, vec![".txt", "目录.txt", "陈.TxT"]),
            ("ext:txt", true, vec![".txt", "目录.txt"]),
            ("ext:txt.bak", false, vec![]),
            ("ext:k", false, vec!["old.K", "old.K"]),
        ] {
            let result = search(
                &index,
                text,
                &SearchOptions {
                    case_sensitive,
                    ..Default::default()
                },
                100,
            )
            .unwrap();
            let actual: Vec<_> = result
                .ids
                .iter()
                .map(|id| index.name(*id as usize))
                .collect();
            assert_eq!(actual, expected, "{text}");
        }
    }

    #[test]
    fn shared_results_still_validate_the_whole_index_before_reusing_ids() {
        for invalid_parent in [false, true] {
            let mut index = gram_fixture();
            let options = SearchOptions::default();
            let previous = search(&index, "", &options, usize::MAX).unwrap();
            assert_shares_name_base(&index, &previous);
            let last = index.entries.last_mut().unwrap();
            if invalid_parent {
                last.parent = u32::MAX;
            } else {
                last.name_len = u16::MAX;
            }
            assert!(search_reference(&index, "", &options, usize::MAX).is_err());
            assert!(search(&index, "", &options, usize::MAX).is_err());
        }
    }

    #[test]
    fn shared_id_ownership_preserves_the_serialized_result_shape() {
        let result = SearchResult {
            ids: Arc::new(vec![7, 2]),
            total: 9,
            elapsed_ms: 1.25,
        };
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            serde_json::json!({"ids":[7,2],"total":9,"elapsed_ms":1.25})
        );
    }

    #[test]
    fn shared_order_survives_real_incremental_changes_and_replacement() {
        use crate::engine::{Entry, IndexStats, ScanOptions};
        use crate::watch::{Change, ChangeKind};

        for filler_count in [8190, 50_014] {
            let fixture = tempfile::tempdir().unwrap();
            let root = fixture.path();
            let old_dir = root.join("old-dir");
            std::fs::create_dir(&old_dir).unwrap();
            std::fs::write(old_dir.join("child.txt"), b"child").unwrap();
            let original_file = root.join("original.txt");
            std::fs::write(&original_file, b"old").unwrap();
            let original_time = std::fs::metadata(&original_file)
                .unwrap()
                .modified()
                .unwrap();
            let original_seconds = original_time
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let mut names = String::new();
            let mut entries = Vec::new();
            let mut push = |name: &str, parent, attributes, size| {
                let start = names.len() as u32;
                names.push_str(name);
                entries.push(Entry {
                    name_start: start,
                    name_len: name.len() as u16,
                    parent,
                    attributes,
                    size,
                    modified: if name == "original.txt" {
                        original_seconds as u32
                    } else {
                        1
                    },
                });
            };
            for id in 0..filler_count {
                push(&format!("filler-{id:05}.txt"), 0, 0, 1);
            }
            push("original.txt", 0, 0, 3);
            push("old-dir", 0, DIRECTORY, 0);
            push("child.txt", 1, 0, 5);
            let mut index = Index::from_parts(
                entries,
                names,
                vec![
                    root.to_str().unwrap().to_owned(),
                    old_dir.to_str().unwrap().to_owned(),
                ],
                IndexStats {
                    files: filler_count as u64 + 2,
                    folders: 1,
                    ..Default::default()
                },
            )
            .unwrap();
            let scan = ScanOptions {
                roots: vec![root.to_owned()],
                excluded: Vec::new(),
                include_hidden: true,
            };
            let options = SearchOptions {
                phonetic: true,
                ..Default::default()
            };
            let initial = assert_matches_reference(&index, "", &options, usize::MAX);
            assert_shares_name_base(&index, &initial);
            let old_ids = initial.ids.as_ref().clone();
            let old_weak = Arc::downgrade(&initial.ids);
            let original_id = initial
                .ids
                .iter()
                .copied()
                .find(|&id| index.full_path(id as usize) == original_file)
                .unwrap() as usize;

            std::fs::write(&original_file, b"changed metadata").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&original_file)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(original_time))
                .unwrap();
            index
                .refresh_changes(
                    &[Change {
                        path: original_file.clone(),
                        kind: ChangeKind::Modified,
                    }],
                    &scan,
                )
                .unwrap();
            assert_eq!(
                index.entry_size(original_id),
                b"changed metadata".len() as u64
            );
            let metadata = assert_matches_reference(&index, "", &options, usize::MAX);
            assert!(Arc::ptr_eq(&metadata.ids, &initial.ids));
            assert_shares_name_base(&index, &metadata);
            drop(metadata);

            let appended_file = root.join("appended.txt");
            std::fs::write(&appended_file, b"new").unwrap();
            index
                .refresh_paths(std::slice::from_ref(&appended_file), &scan)
                .unwrap();
            // A limited or nonempty query must not promote its result to a full
            // empty Name cache, even when its expression happens to match all.
            assert_matches_reference(&index, "", &options, 1);
            assert_matches_reference(&index, "*", &options, usize::MAX);
            let dirty = index.name_order_snapshot().unwrap();
            assert!(!dirty.dirty_ids.is_empty());
            assert!(Arc::ptr_eq(&dirty.base, &initial.ids));
            drop(dirty);
            let appended = assert_matches_reference(&index, "", &options, usize::MAX);
            assert!(!Arc::ptr_eq(&appended.ids, &initial.ids));
            assert_shares_name_base(&index, &appended);
            assert_eq!(index.name_order_stats().dirty_len, 0);
            assert_eq!(initial.ids.as_slice(), old_ids.as_slice());

            let renamed_file = root.join("renamed.txt");
            std::fs::rename(&original_file, &renamed_file).unwrap();
            std::fs::remove_file(&appended_file).unwrap();
            let new_dir = root.join("renamed-dir");
            std::fs::rename(&old_dir, &new_dir).unwrap();
            index
                .refresh_paths(
                    &[
                        original_file,
                        renamed_file.clone(),
                        appended_file.clone(),
                        old_dir,
                        new_dir.clone(),
                    ],
                    &scan,
                )
                .unwrap();
            let changed = assert_matches_reference(&index, "", &options, usize::MAX);
            let snapshot = index.name_order_snapshot().unwrap();
            assert!(snapshot.dirty_ids.is_empty());
            assert!(Arc::ptr_eq(&changed.ids, &snapshot.base));
            drop(snapshot);
            assert_shares_name_base(&index, &changed);
            assert_eq!(initial.ids.as_slice(), old_ids.as_slice());
            assert!(
                changed
                    .ids
                    .iter()
                    .any(|&id| index.full_path(id as usize) == renamed_file)
            );
            assert!(
                changed
                    .ids
                    .iter()
                    .any(|&id| index.full_path(id as usize) == new_dir.join("child.txt"))
            );
            assert!(
                changed
                    .ids
                    .iter()
                    .all(|&id| index.full_path(id as usize) != appended_file)
            );

            // A fresh published Index revision may reorder its entries, but its
            // replacement cache must never mutate an older GUI's ID allocation.
            index.merge(Index::empty()).unwrap();
            let replacement = assert_matches_reference(&index, "", &options, usize::MAX);
            assert_shares_name_base(&index, &replacement);
            assert!(!Arc::ptr_eq(&replacement.ids, &initial.ids));
            assert_eq!(initial.ids.as_slice(), old_ids.as_slice());
            drop(initial);
            assert!(old_weak.upgrade().is_none());
        }
    }

    #[test]
    fn gram_eligibility_is_narrow_lazy_and_reference_never_prepares_it() {
        for text in [
            "ab",
            "fi",
            "if",
            "cc",
            "ii",
            "foo",
            "case:FOO",
            "nocase:Foo",
            "\"foo bar\"",
            "name:foo",
        ] {
            assert!(
                simple_name_gram_mask(&expression(text).unwrap()).is_some(),
                "{text}"
            );
        }
        for text in [
            "a",
            "中文",
            "foo|bar",
            "foo bar",
            "!foo",
            "foo*",
            "ext:foo",
            "path:foo",
            "regex:foo",
            "size:>0",
            "file:foo",
        ] {
            assert!(
                simple_name_gram_mask(&expression(text).unwrap()).is_none(),
                "{text}"
            );
        }
        assert!(simple_name_gram_mask(&Expr::All).is_none());
        let index = gram_fixture();
        let options = SearchOptions::default();
        assert_eq!(
            search_reference(&index, "filler", &options, 0)
                .unwrap()
                .total,
            index.entries.len()
        );
        assert_eq!(index.name_order_stats().gram_len, 0);
        for text in [
            "",
            "f",
            "中文",
            "filler|other",
            "filler !other",
            "filler*",
            "regex:filler",
            "path:filler",
            "ext:txt",
        ] {
            search(&index, text, &options, 0).unwrap();
            assert_eq!(index.name_order_stats().gram_capacity_bytes, 0, "{text}");
        }
        for options in [
            SearchOptions {
                match_path: true,
                ..Default::default()
            },
            SearchOptions {
                regex: true,
                ..Default::default()
            },
            SearchOptions {
                files_only: true,
                folders_only: true,
                ..Default::default()
            },
        ] {
            search(&index, "filler", &options, 0).unwrap();
            assert_eq!(
                index.name_order_stats().gram_capacity_bytes,
                0,
                "{options:?}"
            );
        }
        let result = search(&index, "fi", &options, 0).unwrap();
        assert_eq!(result.total, index.entries.len());
        assert!(result.ids.is_empty());
        let stats = index.name_order_stats();
        assert_eq!(stats.gram_len, index.entries.len());
        assert!(stats.gram_capacity_bytes > 0 && stats.gram_capacity_bytes <= 32 * 1024 * 1024);
    }

    #[test]
    fn gram_prefilter_cannot_hide_invalid_name_or_parent_boundaries() {
        for invalid in 0..3 {
            let mut index = gram_fixture();
            let last = index.entries.len() - 1;
            match invalid {
                0 => index.entries[last].name_start = u32::MAX,
                1 => index.entries[last].parent = u32::MAX,
                2 => {
                    index.names.push('陈');
                    index.entries[last].name_start = 11; // inside its UTF-8 scalar
                    index.entries[last].name_len = 1;
                }
                _ => unreachable!(),
            }
            let options = SearchOptions::default();
            assert!(search_reference(&index, "never-present-marker", &options, 0).is_err());
            assert!(
                search(&index, "never-present-marker", &options, 0).is_err(),
                "invalid={invalid}"
            );
            assert_eq!(index.name_order_stats().gram_len, index.entries.len());
        }
    }

    #[test]
    fn phonetic_parent_preparation_matches_full_path_fallback_exactly() {
        use crate::engine::{Entry, IndexStats};
        let directories: Vec<String> = [
            r"C:\陈\Report",
            r"D:\趁",
            r"E:\ASCII",
            r"F:\重\行",
            r"C:\Σ陈",
            r"C:\ſ陈",
            r"C:\K陈",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let mut entries = Vec::new();
        let mut names = String::new();
        let mut stats = IndexStats::default();
        for parent in 0..directories.len() {
            for name in [
                "张Report.txt",
                "陈Report.txt",
                "ASCII.txt",
                "报告.txt",
                "ifif.txt",
                "陈趁.txt",
            ] {
                entries.push(Entry {
                    name_start: names.len() as u32,
                    name_len: name.len() as u16,
                    parent: parent as u32,
                    attributes: 0,
                    size: 1,
                    modified: 1,
                });
                names.push_str(name);
                stats.files += 1;
            }
        }
        let index = Index::from_parts(entries, names, directories, stats).unwrap();
        let options = SearchOptions {
            phonetic: true,
            match_path: true,
            ..Default::default()
        };
        for text in [
            "if",
            "cc",
            "ii",
            "vs",
            "xk",
            "σif",
            "sif",
            "kif",
            "ifReport",
            "case:ifreport",
            "if !ext:rs",
            "regex:if",
            "path:if",
            r"if\Report",
        ] {
            let parse = || {
                Parser {
                    tokens: lex(text).unwrap(),
                    cursor: 0,
                    options: &options,
                }
                .parse()
                .unwrap()
            };
            let unprepared = parse();
            let mut prepared = parse();
            let mut fallback = parse();
            let mut full_budget = usize::MAX;
            let mut zero_budget = 0;
            prepare_directory_predicates(&mut prepared, &index, &mut full_budget).unwrap();
            prepare_directory_predicates(&mut fallback, &index, &mut zero_budget).unwrap();
            for id in 0..index.entries.len() {
                let mut path = String::new();
                let mut scratch = PhoneticScratch::default();
                let mut candidate = Candidate {
                    index: &index,
                    names: index.names.as_str(),
                    id,
                    full_path: &mut path,
                    has_path: false,
                };
                let expected = candidate.matches(&unprepared, &mut scratch);
                for expression in [&prepared, &fallback] {
                    assert_eq!(
                        candidate.matches(expression, &mut scratch),
                        expected,
                        "{text}: {}",
                        index.full_path(id).display()
                    );
                }
            }
        }
    }

    #[test]
    fn shared_name_comparison_preserves_all_sort_keys_and_stable_ties() {
        use crate::engine::{Entry, IndexStats};
        // Use canonical keys rather than calling insensitive_cmp or the
        // optimized comparator from the oracle. Per-character lowercase is
        // intentional: whole-string lowercase has contextual Greek sigma.
        let folded = |text: &str| {
            text.chars()
                .flat_map(char::to_lowercase)
                .collect::<String>()
        };
        let mut names = String::new();
        let mut entries = Vec::new();
        let long = "共同前缀_ABCDEFGHIJKLMNOPQRSTUVWXYZ_".repeat(4);
        let spellings = [
            "same.txt".to_owned(),
            "SAME.txt".into(),
            "same.txt".into(),
            "same.txt".into(),
            "K.txt".into(),
            "K.txt".into(),
            "k.txt".into(),
            "İ.txt".into(),
            "i\u{0307}.txt".into(),
            "ſ.txt".into(),
            "S.txt".into(),
            "ß.txt".into(),
            "ẞ.txt".into(),
            "ΟΣ.txt".into(),
            "Οσ.txt".into(),
            "Ος.txt".into(),
            "𐐀.txt".into(),
            "𐐨.txt".into(),
            "中文甲.txt".into(),
            "中文乙.txt".into(),
            format!("{long}same.txt"),
            format!("{long}SAME.txt"),
            format!("{long}same.txt"),
        ];
        for spelling in &spellings {
            for parent in 0..3 {
                let id = entries.len();
                entries.push(Entry {
                    name_start: names.len() as u32,
                    name_len: spelling.len() as u16,
                    parent,
                    attributes: 0,
                    size: (id % 3) as u32,
                    modified: (id % 5) as u32,
                });
                names.push_str(spelling);
            }
        }
        let count = entries.len();
        let index = Index::from_parts(
            entries,
            names,
            vec![r"C:\Alpha".into(), r"C:\alpha".into(), r"D:\中文".into()],
            IndexStats {
                files: count as u64,
                ..Default::default()
            },
        )
        .unwrap();
        let name_keys: Vec<_> = (0..count).map(|id| folded(index.name(id))).collect();
        let parent_keys: Vec<_> = (0..count).map(|id| folded(index.parent_path(id))).collect();
        let path_keys: Vec<_> = (0..count)
            .map(|id| folded(&format!("{}\\{}", index.parent_path(id), index.name(id))))
            .collect();
        for sort in [
            SortOrder::Name,
            SortOrder::Path,
            SortOrder::Size,
            SortOrder::Modified,
        ] {
            for a in 0..count {
                for b in 0..count {
                    let primary = match sort {
                        SortOrder::Name | SortOrder::Preferred => {
                            name_keys[a].cmp(&name_keys[b]).then_with(|| {
                                index.entries[b].modified.cmp(&index.entries[a].modified)
                            })
                        }
                        SortOrder::Path => path_keys[a].cmp(&path_keys[b]),
                        SortOrder::Size => index.entries[a].size.cmp(&index.entries[b].size),
                        SortOrder::Modified => {
                            index.entries[a].modified.cmp(&index.entries[b].modified)
                        }
                    };
                    let expected = primary
                        .then_with(|| name_keys[a].cmp(&name_keys[b]))
                        .then_with(|| parent_keys[a].cmp(&parent_keys[b]))
                        .then_with(|| index.name(a).cmp(index.name(b)))
                        .then_with(|| a.cmp(&b));
                    assert_eq!(
                        compare_ids(&index, index.names.as_str(), a as u32, b as u32, sort),
                        expected,
                        "{sort:?}, ID{a} {:?} versus ID{b} {:?}",
                        index.name(a),
                        index.name(b)
                    );
                }
            }
        }
    }

    fn exact_shared_span_fixture(count: usize) -> Index {
        use crate::engine::{Entry, IndexStats};
        let mut names = String::new();
        let mut append = |name: &str| {
            let span = (names.len() as u32, name.len() as u32);
            names.push_str(name);
            span
        };
        let shared = append("shared.txt");
        let same_other_offset = append("shared.txt");
        let raw_case = append("Shared.txt");
        let long = append("abcdefgh-suffix");
        let short = (long.0, 8);
        let chinese = append("中文.txt");
        let accent_upper = append("É.txt");
        let accent_lower = append("é.txt");
        let prefix_z = append("abcdefghZ");
        let prefix_y = append("abcdefghy");
        let patterns = [
            (shared, 0),
            (shared, 1),
            (shared, 2),
            (shared, 3),
            (shared, 4),
            (shared, 5),
            (shared, 6),
            (shared, 7),
            (same_other_offset, 0),
            (raw_case, 1),
            (short, 8),
            (long, 9),
            (chinese, 6),
            (chinese, 7),
            (chinese, 2),
            (chinese, 3),
            (accent_upper, 0),
            (accent_lower, 1),
            (prefix_z, 0),
            (prefix_y, 1),
        ];
        let entries = (0..count)
            .map(|id| {
                let ((start, len), parent) = patterns[id % patterns.len()];
                Entry {
                    name_start: start,
                    name_len: len as u16,
                    parent,
                    attributes: 0,
                    size: (id % 7) as u32,
                    modified: (id % 11) as u32,
                }
            })
            .collect();
        Index::from_parts(
            entries,
            names,
            [
                r"C:\alpha",
                r"c:\ALPHA",
                r"C:\İ",
                "c:\\i\u{307}",
                r"C:\K",
                r"c:\k",
                r"C:\资料\甲",
                r"C:\资料\乙",
                r"Z:\末尾",
                r"A:\开头",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            IndexStats {
                files: count as u64,
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn exact_span_name_comparison_preserves_raw_ties_unicode_parents_and_lengths() {
        let index = exact_shared_span_fixture(40);
        let folded_names: Vec<_> = (0..index.entries.len())
            .map(|id| {
                index
                    .name(id)
                    .chars()
                    .flat_map(char::to_lowercase)
                    .collect::<String>()
            })
            .collect();
        let folded_parents: Vec<_> = (0..index.entries.len())
            .map(|id| {
                index
                    .parent_path(id)
                    .chars()
                    .flat_map(char::to_lowercase)
                    .collect::<String>()
            })
            .collect();
        let keys: Vec<_> = (0..index.entries.len())
            .map(|id| name_prefix_key(index.name(id), index.entries[id].attributes))
            .collect();
        for a in 0..index.entries.len() {
            for b in 0..index.entries.len() {
                // Independent canonical keys, without either optimized helper.
                let canonical = folded_names[a]
                    .cmp(&folded_names[b])
                    .then_with(|| index.entries[b].modified.cmp(&index.entries[a].modified))
                    .then_with(|| folded_parents[a].cmp(&folded_parents[b]))
                    .then_with(|| index.name(a).cmp(index.name(b)))
                    .then_with(|| a.cmp(&b));
                assert_eq!(compare_name_ids(&index, a as u32, b as u32), canonical);
                for prepared in [None, Some(keys.as_slice())] {
                    assert_eq!(
                        compare_name_ids_keyed(&index, prepared, a as u32, b as u32),
                        canonical,
                        "IDs {a}/{b}, names {:?}/{:?}, parents {:?}/{:?}",
                        index.name(a),
                        index.name(b),
                        index.parent_path(a),
                        index.parent_path(b)
                    );
                }
            }
        }
        let find = |name: &str, parent| {
            (0..index.entries.len())
                .find(|&id| index.name(id) == name && index.entries[id].parent == parent)
                .unwrap()
        };
        let lower = find("shared.txt", 0);
        let upper = find("Shared.txt", 1);
        assert!(lower < upper);
        assert_eq!(keys[lower], keys[upper]);
        assert!(compare_name_ids_keyed(&index, Some(&keys), upper as u32, lower as u32).is_lt());
        let short = find("abcdefgh", 8);
        let long = find("abcdefgh-suffix", 9);
        assert_eq!(
            index.entries[short].name_start,
            index.entries[long].name_start
        );
        assert_ne!(index.entries[short].name_len, index.entries[long].name_len);
        assert_eq!(keys[short], keys[long]);
        assert!(compare_name_ids_keyed(&index, Some(&keys), short as u32, long as u32).is_lt());
        let ordinary_i = find("shared.txt", 3);
        let dotted_i = find("shared.txt", 2);
        assert_eq!(
            index.entries[ordinary_i].name_start,
            index.entries[dotted_i].name_start
        );
        assert_eq!(folded_parents[ordinary_i], folded_parents[dotted_i]);
        assert_eq!(
            compare_name_ids_keyed(&index, Some(&keys), ordinary_i as u32, dotted_i as u32),
            index.entries[dotted_i]
                .modified
                .cmp(&index.entries[ordinary_i].modified)
        );
        let equal_names: Vec<_> = (0..index.entries.len())
            .filter(|&id| index.name(id) == "shared.txt" && index.entries[id].parent == 0)
            .collect();
        assert!(equal_names.iter().any(|&a| {
            equal_names
                .iter()
                .any(|&b| index.entries[a].name_start != index.entries[b].name_start)
        }));
        assert_eq!(stem_prefix_key("abcdefghZ"), stem_prefix_key("abcdefghy"));
        assert_eq!(
            stem_prefix_key("ABCDEFGHz"),
            u64::from_be_bytes(*b"abcdefgh")
        );
        assert_ne!(stem_prefix_key("abcdefgZ"), stem_prefix_key("abcdefgy"));
    }

    #[test]
    fn eight_byte_keys_and_shared_spans_preserve_cold_top_k_and_complete_order() {
        let index = exact_shared_span_fixture(50_017);
        let options = SearchOptions {
            phonetic: true,
            ..Default::default()
        };
        for limit in [0, 1, 1000] {
            assert_matches_reference(&index, "", &options, limit);
            assert_eq!(index.name_order_stats().builds, 0);
            assert_matches_reference(&index, "shared", &options, limit);
            assert_eq!(index.name_order_stats().builds, 0);
        }
        let all = assert_matches_reference(&index, "", &options, usize::MAX);
        assert_shares_name_base(&index, &all);
        for text in ["", "shared", "abcdefgh", "中文", "abcd"] {
            for limit in [0, 1, 1000, usize::MAX] {
                assert_matches_reference(&index, text, &options, limit);
            }
        }
    }

    #[test]
    fn utf8_lowercase_prefix_key_preserves_reference_order_and_all_ties() {
        use crate::engine::{Entry, IndexStats};
        let mut cases: Vec<String> = [
            "a",
            "A",
            "aa",
            "aaaaaaa",
            "aaaaaaaa",
            "aaaaaaaaa",
            "aaaaaaaÉ",
            "aaaaaaaé",
            "aaaaaé",
            "aaaaaê",
            "aaaa文",
            "aaaa斌",
            "aaaaaaaé",
            "aaaaaaaê",
            "aaaaaa文",
            "aaaaaa斌",
            "aaaaaaÉ",
            "aaaaaaê",
            "abcdefgh0",
            "abcdefgh1",
            "ABCDEFGH0",
            "İ",
            "i\u{307}",
            "İAAAAAAx",
            "i\u{307}aaaaaay",
            "0",
            "00",
            "000a",
            "01",
            "001a01",
            "1a2",
            "1a02",
            "1a10",
            "10",
            "0010",
            "9",
            "12345678901234",
            "12345678901235",
            "abcdef9",
            "abcdef99",
            "abcdef010",
            "abcdefgh00",
            "abcdefghi",
            "İ02a",
            "i\u{307}2a",
            "中0",
            "中010",
            "中11",
            "文2文3",
            "文2文10",
            "ΟΣ",
            "Οσ",
            "Ος",
            "Σ",
            "σ",
            "ς",
            "K",
            "K",
            "k",
            "ſ",
            "S",
            "ß",
            "ẞ",
            "𐐀",
            "𐐨",
            "中文报告甲",
            "中文报告乙",
            "😀😀a",
            "😀😀b",
            "same.txt",
            "same.txt",
            "same.txt",
            "SAME.txt",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        for len in [252, 253, 254, 255, 256, 1000] {
            cases.push(format!("a{}z", "9".repeat(len)));
            cases.push(format!("a{}z", "1".repeat(len)));
            cases.push(format!("a{}1z", "0".repeat(len)));
        }
        let alphabet = [
            'a', 'A', 'z', 'Z', 'İ', 'I', 'Σ', 'ς', 'σ', '𐐀', '𐐨', 'ß', 'ẞ', 'K', 'K', 'ſ', 'S',
            '文', '😀', '\u{307}', 'É', 'é', '0', '1', '8', '9',
        ];
        let mut state = 0x482c_13c1_ba89_62a7u64;
        for _ in 0..512 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let mut name = String::new();
            for _ in 0..(state as usize % 16 + 1) {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                name.push(alphabet[(state >> 32) as usize % alphabet.len()]);
            }
            cases.push(name);
        }
        let mut names = String::new();
        let mut entries = Vec::new();
        for (id, name) in cases.iter().enumerate() {
            entries.push(Entry {
                name_start: names.len() as u32,
                name_len: name.len() as u16,
                parent: (id % 3) as u32,
                attributes: 0,
                size: 0,
                modified: 0,
            });
            names.push_str(name);
        }
        let index = Index::from_parts(
            entries,
            names,
            vec![r"C:\Alpha".into(), r"C:\alpha".into(), r"D:\测试".into()],
            IndexStats {
                files: cases.len() as u64,
                ..Default::default()
            },
        )
        .unwrap();
        let keys: Vec<_> = (0..index.entries.len())
            .map(|id| name_prefix_key(index.name(id), index.entries[id].attributes))
            .collect();
        for left in 0..index.entries.len() {
            for right in 0..index.entries.len() {
                let left_stem = index
                    .name(left)
                    .strip_suffix(".txt")
                    .unwrap_or(index.name(left));
                let right_stem = index
                    .name(right)
                    .strip_suffix(".txt")
                    .unwrap_or(index.name(right));
                let expected_primary = natural_unicode_cmp(left_stem, right_stem);
                assert_eq!(natural_cmp(left_stem, right_stem), expected_primary);
                let prefix_order = keys[left].cmp(&keys[right]);
                if prefix_order.is_ne() {
                    assert_eq!(
                        prefix_order,
                        expected_primary,
                        "prefix {:?} {:?}",
                        index.name(left),
                        index.name(right)
                    );
                }
                assert_eq!(
                    compare_name_ids_keyed(&index, Some(&keys), left as u32, right as u32),
                    compare_name_ids(&index, left as u32, right as u32)
                );
            }
        }
        assert_eq!(stem_prefix_key("abcdefgh0"), stem_prefix_key("abcdefgh1"));
        assert_eq!(stem_prefix_key("aaaaaaaé"), stem_prefix_key("aaaaaaaê"));
        assert_eq!(stem_prefix_key("aaaaaa文"), stem_prefix_key("aaaaaa斌"));
        assert_eq!(stem_prefix_key("İ"), stem_prefix_key("i\u{307}"));
        assert_ne!(stem_prefix_key("ΟΣ"), stem_prefix_key("Ος"));
    }

    #[test]
    fn natural_numeric_runs_and_preferred_types_have_a_total_order() {
        let cases = [
            ("项目10.exe", 0, 100),
            ("项目2.exe", 0, 10),
            ("项目2.EXE", 0, 20),
            ("项目2.txt", 0, 99),
            ("项目1.url", 0, 100),
            ("项目10", DIRECTORY, 100),
            ("项目2", DIRECTORY, 99),
            (".EXE", 0, 0),
            (".PDF", 0, 0),
            (".gitignore", 0, 0),
        ];
        let mut index = Index::empty();
        index.directories =
            crate::directory_pool::DirectoryPool::from_strings(vec!["root".into()]).unwrap();
        for (name, attributes, modified) in cases {
            let name_start = index.names.len() as u32;
            index.names.push_str(name);
            index.entries.push(crate::engine::Entry {
                name_start,
                name_len: name.len() as u16,
                parent: 0,
                attributes,
                size: 0,
                modified,
            });
        }
        let options = SearchOptions {
            sort: SortOrder::Preferred,
            ..Default::default()
        };
        for (text, expected) in [
            ("项目", &[2, 1, 0, 3, 4, 6, 5][..]),
            ("", &[7, 2, 1, 0, 8, 3, 9, 4, 6, 5]),
            ("!absent", &[7, 2, 1, 0, 8, 3, 9, 4, 6, 5]),
            ("file: | folder:", &[7, 2, 1, 0, 8, 3, 9, 4, 6, 5]),
            ("file:", &[7, 2, 1, 0, 8, 3, 9, 4]),
            ("size:0", &[7, 2, 1, 0, 8, 3, 9, 4]),
            ("ext:exe", &[7, 2, 1, 0]),
            ("folder:", &[6, 5]),
        ] {
            for limit in [1, 4, usize::MAX] {
                let result = assert_matches_reference(&index, text, &options, limit);
                assert_eq!(
                    result.ids.as_slice(),
                    &expected[..limit.min(expected.len())],
                    "{text}"
                );
            }
        }
        let name = SearchOptions {
            sort: SortOrder::Name,
            ..options
        };
        assert_eq!(
            assert_matches_reference(&index, "", &name, usize::MAX)
                .ids
                .as_slice(),
            &[7, 9, 8, 4, 6, 3, 2, 1, 5, 0]
        );
        assert_eq!(natural_cmp("项目02", "项目2"), Ordering::Equal);
        assert!(natural_cmp("x1234567890123456789012345", "x999999999999999999999999").is_gt());
        assert!(natural_cmp("x11a", "x112").is_lt());
        assert!(stem_prefix_key("x11a") < stem_prefix_key("x112"));
        assert_eq!(name_parts(".gitignore", 0).0, ".gitignore");
        assert_eq!(name_parts("项目2.副本", DIRECTORY).0, "项目2.副本");
    }

    #[test]
    fn catalog_titles_keep_dots_in_natural_names_and_share_application_group() {
        let index = Index::from_application_entries(
            ["Tool 2.10", "Tool 2.2", "Tool 10.EXE", "Tool 20"]
                .into_iter()
                .enumerate()
                .map(|(id, name)| (name.to_owned(), format!("shell:AppsFolder\\\\{id}"))),
        )
        .unwrap();
        for id in 0..index.entries.len() {
            assert_eq!(result_sort_group(&index, id), 0);
        }
        for sort in [SortOrder::Name, SortOrder::Preferred] {
            let options = SearchOptions {
                sort,
                ..Default::default()
            };
            for text in ["", "file:", "Tool"] {
                assert_eq!(
                    assert_matches_reference(&index, text, &options, usize::MAX)
                        .ids
                        .as_slice(),
                    &[1, 0, 2, 3],
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn complete_parallel_cache_switches_between_name_and_preferred_orders() {
        let mut index = gram_fixture();
        let application = index.entries.len() as u32;
        for (name, attributes) in [("zz.exe", 0), ("ab.bin", 0), ("aa", DIRECTORY)] {
            let mut entry = index.entries[0];
            entry.name_start = index.names.len() as u32;
            entry.name_len = name.len() as u16;
            entry.attributes = attributes;
            index.names.push_str(name);
            index.entries.push(entry);
        }
        index.stats.files += 2;
        index.stats.folders += 1;
        let preferred = SearchOptions {
            sort: SortOrder::Preferred,
            ..Default::default()
        };
        let name = SearchOptions {
            sort: SortOrder::Name,
            ..Default::default()
        };

        for query in ["filler", "file:"] {
            assert_matches_reference(&index, query, &preferred, usize::MAX);
            assert!(!index.has_complete_order(SortOrder::Preferred));
        }
        let grouped = assert_matches_reference(&index, "", &preferred, usize::MAX);
        assert_eq!(grouped.ids[0], application);
        assert_eq!(grouped.ids.last(), Some(&(application + 2)));
        let order = index.complete_order_snapshot(SortOrder::Preferred).unwrap();
        assert!(Arc::ptr_eq(&grouped.ids, &order.base));
        assert_eq!(
            assert_matches_reference(&index, "file:", &preferred, 32).ids[0],
            application
        );

        let cross_type = assert_matches_reference(&index, "", &name, usize::MAX);
        assert_eq!(cross_type.ids[0], application + 2);
        assert_eq!(cross_type.ids.last(), Some(&application));

        let again = assert_matches_reference(&index, "", &preferred, usize::MAX);
        assert_eq!(again.ids, grouped.ids);
    }

    fn expression(text: &str) -> Result<Expr> {
        let options = SearchOptions::default();
        Parser {
            tokens: lex(text)?,
            cursor: 0,
            options: &options,
        }
        .parse()
    }

    #[test]
    fn ascii_and_unicode_matchers() {
        assert!(ascii_contains(b"myREADME.txt", b"readme"));
        assert!(!ascii_contains(b"read", b"readme"));
        assert!(
            Matcher::literal("文档", false, false)
                .unwrap()
                .matches("我的文档.txt")
        );
        assert!(
            Matcher::literal("äBC", false, false)
                .unwrap()
                .matches("Äbc.txt")
        );
        assert!(
            !Matcher::literal("äBC", true, false)
                .unwrap()
                .matches("Äbc.txt")
        );
        assert!(
            Matcher::literal("k", false, false)
                .unwrap()
                .matches("K.txt")
        );
        assert!(
            Matcher::literal("s", false, false)
                .unwrap()
                .matches("ſ.txt")
        );
        assert!(
            Matcher::literal("00012", false, false)
                .unwrap()
                .matches("中文_00012.txt")
        );
    }

    #[test]
    fn caseless_utf8_finder_preserves_regex_simple_case_folding() {
        let needles = [
            "中文",
            "文件_日本語",
            "123_目录",
            "😀",
            "̇",
            "Γ",
            "ä",
            "S",
            "K",
            "İ",
            "ſ",
            "ß",
            "K",
            "µ",
            "ͅ",
            "𐐀",
        ];
        let haystacks = [
            "中文文件_日本語",
            "123_目录😀",
            "a\u{0307}",
            "Γγ",
            "äÄ",
            "sSſ",
            "kKK",
            "İiIı",
            "ßẞSS",
            "µμΜ",
            "ͅιΙ",
            "𐐀𐐨",
            "无匹配",
        ];
        for needle in needles {
            for whole in [false, true] {
                let matcher = Matcher::literal(needle, false, whole).unwrap();
                let escaped = regex::escape(needle);
                let expected = build_regex(
                    &if whole {
                        format!("\\A(?:{escaped})\\z")
                    } else {
                        escaped
                    },
                    false,
                )
                .unwrap();
                for haystack in haystacks {
                    assert_eq!(
                        matcher.matches(haystack),
                        expected.is_match(haystack),
                        "{needle:?} / {haystack:?}; whole={whole}"
                    );
                }
                for haystack in [
                    needle.to_owned(),
                    needle.to_lowercase(),
                    needle.to_uppercase(),
                ] {
                    assert_eq!(
                        matcher.matches(&haystack),
                        expected.is_match(&haystack),
                        "{needle:?} / {haystack:?}; whole={whole}"
                    );
                }
            }
        }
    }

    #[test]
    fn ascii_needles_preserve_unicode_simple_folding_in_mixed_names() {
        let names = [
            "文件_report_ALPHA.txt",
            "日本語_项目_beta.rs",
            "ÄRGER_Δelta_SOURCE.json",
            "备份_bacKup.txt",
            "ſource_and_Kernel.txt",
            "İiIı_ßẞSS_µμΜ",
            "alpha\nreport\0file",
            "😀ͅ_𐐀𐐨_a\u{0307}",
            "没有匹配",
        ];
        for code in 0u8..=127 {
            let needle = char::from(code).to_string();
            for whole in [false, true] {
                let matcher = Matcher::literal(&needle, false, whole).unwrap();
                let escaped = regex::escape(&needle);
                let pattern = if whole {
                    format!("\\A(?:{escaped})\\z")
                } else {
                    escaped
                };
                let reference = build_regex(&pattern, false).unwrap();
                for name in names {
                    assert_eq!(
                        matcher.matches(name),
                        reference.is_match(name),
                        "ASCII {code}, whole={whole}, name={name:?}"
                    );
                }
                for name in [needle.clone(), needle.to_uppercase(), needle.to_lowercase()] {
                    assert_eq!(
                        matcher.matches(&name),
                        reference.is_match(&name),
                        "ASCII {code}, whole={whole}, name={name:?}"
                    );
                }
            }
        }
        for needle in ["report", "file", "alpha", "SOURCE", "backup", "kernel"] {
            let matcher = Matcher::literal(needle, false, false).unwrap();
            let reference = build_regex(&regex::escape(needle), false).unwrap();
            for name in names {
                assert_eq!(
                    matcher.matches(name),
                    reference.is_match(name),
                    "{needle:?} / {name:?}"
                );
            }
        }
    }

    #[test]
    fn locked_regex_ascii_case_aliases_are_exhaustively_verified() {
        // Guard the optimization's Unicode-table assumption on dependency
        // upgrades, rather than checking only a hand-picked name fixture.
        let ascii_letters = build_regex(r"\A[a-z]\z", false).unwrap();
        let mut aliases = Vec::new();
        let mut buffer = [0u8; 4];
        for code in 128..=0x10ffff {
            if let Some(ch) = char::from_u32(code)
                && ascii_letters.is_match(ch.encode_utf8(&mut buffer))
            {
                aliases.push(ch);
            }
        }
        assert_eq!(aliases, ['ſ', 'K']);
    }

    #[test]
    fn wildcard_matches_entire_name_and_unicode_character() {
        let matcher = Matcher::wildcard("报告?.txt", false).unwrap();
        assert!(matcher.matches("报告甲.TXT"));
        assert!(!matcher.matches("旧报告甲.txt"));
        assert!(!matcher.matches("报告甲乙.txt"));
        assert!(
            Matcher::wildcard("*.txt", false)
                .unwrap()
                .matches("a.b.txt")
        );
    }

    #[test]
    fn boolean_groups_quotes_and_comparisons_parse() {
        assert!(expression("<foo | bar> !baz ext:rs;txt").is_ok());
        assert!(expression("\"a b\" | \"a|b\"").is_ok());
        assert!(expression("size:>10mb dm:<=2026-11-08").is_ok());
        assert!(expression("<size:>=1kb | size:<10b>").is_ok());
        assert!(expression("C:\\Windows\\ file:").is_ok());
        assert!(expression("parent:\"C:\\Program Files\\\"").is_ok());
    }

    #[test]
    fn malformed_and_unsupported_conditions_are_errors() {
        for query in [
            "foo |",
            "| foo",
            "<foo",
            "foo>",
            "!",
            "\"foo",
            "ext:",
            "content:",
            "size:no",
            "size:1..0",
            "dm:2026-02-30",
            "dm:2026-12-01..2026-01-01",
            "regex:[",
        ] {
            let error = expression(query).unwrap_err().to_string();
            assert!(
                error
                    .chars()
                    .any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch)),
                "{query}: {error}"
            );
        }
    }

    #[test]
    fn size_units_comparisons_and_open_ranges() {
        assert_eq!(parse_size("1.5mb").unwrap(), 1_572_864);
        assert_eq!(parse_size("18446744073709551615").unwrap(), u64::MAX);
        assert!(
            !parse_size_range(">18446744073709551615")
                .unwrap()
                .matches(u64::MAX)
        );
        assert!(parse_size_range(">1kb").unwrap().matches(1025));
        assert!(!parse_size_range(">1kb").unwrap().matches(1024));
        assert!(parse_size_range("1kb..2kb").unwrap().matches(2048));
        assert!(parse_size_range("..1kb").unwrap().matches(0));
        assert!(parse_size_range("1kb..").unwrap().matches(10_000));
        assert!(parse_size("1XB").is_err());
        assert_eq!(parse_size("1.999999b").unwrap(), 1);
        let one_kib = parse_size_range("1kb").unwrap();
        assert!(!one_kib.matches(0));
        assert!(one_kib.matches(1));
        assert!(one_kib.matches(1024));
        assert!(!one_kib.matches(1025));
        assert!(!parse_size_range("<1kb").unwrap().matches(1));
        assert!(parse_size_range("<1kb").unwrap().matches(0));
        assert!(parse_size_range(">=1kb").unwrap().matches(1));
        assert!(parse_size_range("1kb..2kb").unwrap().matches(1));
        assert!(parse_size_range("1kb..2kb").unwrap().matches(2048));
        assert_eq!(size_span("1mb").unwrap(), (1_047_553, 1_048_576));
        assert_eq!(size_span("1.5kb").unwrap(), (1025, 2048));
        assert_eq!(size_span("1.0000001kb").unwrap(), (1, 1024));
        assert!(parse_size_range("0kb").is_err());
    }

    #[test]
    fn local_date_boundaries() {
        let (first, last) = date_span("2026-11-08").unwrap();
        let range = parse_date_range("2026-11-08").unwrap();
        assert!(range.matches(first));
        assert!(range.matches(last - 1));
        assert!(!range.matches(last));
        assert!(!parse_date_range(">2026-11-08").unwrap().matches(last - 1));
        assert!(parse_date_range(">2026-11-08").unwrap().matches(last));
        let (today, _) = date_span("today").unwrap();
        assert!(parse_date_range("today").unwrap().matches(today));
    }

    #[test]
    fn bounded_heap_keeps_smallest_ids() {
        let cmp = |a: u32, b: u32| a.cmp(&b);
        let mut heap = vec![4, 8, 6];
        for root in (0..heap.len() / 2).rev() {
            heap_sift_down(&mut heap, root, &cmp);
        }
        for item in [3, 9, 1, 7, 0] {
            if cmp(item, heap[0]).is_lt() {
                heap[0] = item;
                heap_sift_down(&mut heap, 0, &cmp);
            }
        }
        heap.sort_unstable();
        assert_eq!(heap, [0, 1, 3]);
    }

    #[test]
    fn byte_prefix_comparator_preserves_unicode_lowercase_order() {
        let names = [
            "ÄRGER_Δelta_000001_alpha",
            "ÄRGER_Δelta_000002_alpha",
            "中文报告甲",
            "中文报告乙",
            "ABC_é",
            "abc_É",
            "é",
            "ê",
            "K",
            "K",
            "İ",
            "i\u{0307}",
            "Σ",
            "σ",
            "a",
            "aß",
            "A",
            "",
            "a中",
            "a中文",
        ];
        for left in names {
            for right in names {
                let expected = left
                    .chars()
                    .flat_map(char::to_lowercase)
                    .cmp(right.chars().flat_map(char::to_lowercase));
                assert_eq!(
                    insensitive_cmp(left, right),
                    expected,
                    "{left:?} / {right:?}"
                );
            }
        }
    }

    #[test]
    fn block_prefix_comparator_preserves_every_utf8_boundary() {
        for padding in 0..=16 {
            let prefix = format!("{}中文_共同前缀_", "a".repeat(padding));
            let names: Vec<String> = [
                "",
                "a",
                "A",
                "ä",
                "Ä",
                "é",
                "ê",
                "İ",
                "i\u{0307}",
                "K",
                "K",
                "ſ",
                "s",
                "Σ",
                "σ",
                "😀",
                "𐐀",
                "𐐨",
                "文档甲",
                "文档乙",
            ]
            .iter()
            .map(|suffix| format!("{prefix}{suffix}"))
            .chain([prefix.to_ascii_uppercase()])
            .collect();
            for left in &names {
                for right in &names {
                    let reference = left
                        .chars()
                        .flat_map(char::to_lowercase)
                        .cmp(right.chars().flat_map(char::to_lowercase));
                    assert_eq!(
                        insensitive_cmp(left, right),
                        reference,
                        "padding={padding}: {left:?} / {right:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn prepared_directories_preserve_full_path_and_parent_matching() {
        use crate::engine::Entry;
        let mut index = Index::empty();
        // Empty directories are rejected by the real Index construction/load
        // contract and now by its storage type, rather than injected directly.
        assert!(crate::directory_pool::DirectoryPool::from_strings(vec![String::new()]).is_err());
        index.directories = crate::directory_pool::DirectoryPool::from_strings(
            [
                r"C:\",
                r"C:\资料",
                r"C:\资料\子",
                r"C:\ALPHA",
                r"C:\alpha\foo",
                r"D:\资料",
                r"\\server\共享",
                r"C:\İ",
                "C:\\i\u{0307}",
                "C:/资料/",
                r"C:\资料\\",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        )
        .unwrap();
        for parent in 0..index.directories.len() {
            for name in [
                "资料",
                "子",
                "foo.txt",
                "Alpha.txt",
                "i\u{0307}",
                "İ",
                "Δ_000001",
                "项目",
                "资料x",
            ] {
                index.entries.push(Entry {
                    name_start: index.names.len() as u32,
                    name_len: name.len() as u16,
                    parent: parent as u32,
                    attributes: 0,
                    size: 1,
                    modified: 1,
                });
                index.names.push_str(name);
            }
        }
        let names = index.names.as_str();
        for text in [
            "path:资料",
            r"path:C:\资料",
            r"path:\资料\",
            r"path:C:\",
            r"path:\foo",
            "path:İ",
            r"path:C:\ALPHA",
            r"path:C:\资料\子",
            r"path:C:\资料\子\x",
            "path:资料x",
            r"parent:C:\资料",
            r"parent:C:\",
            r"parent:\\server\共享",
            r"case:path:C:\ALPHA",
            r"nocase:path:C:\ALPHA",
            r"!<path:C:\资料|parent:D:\资料> file:",
            r"path:*.txt",
            r#"path:regex:"资料.*txt$""#,
        ] {
            let unprepared = expression(text).unwrap();
            let mut prepared = expression(text).unwrap();
            let mut full_budget = usize::MAX;
            prepare_directory_predicates(&mut prepared, &index, &mut full_budget).unwrap();
            let mut fallback = expression(text).unwrap();
            prepare_directory_predicates(&mut fallback, &index, &mut 0).unwrap();
            for id in 0..index.entries.len() {
                let mut scratch = String::new();
                let expected = Candidate {
                    index: &index,
                    names,
                    id,
                    full_path: &mut scratch,
                    has_path: false,
                }
                .matches(&unprepared, &mut PhoneticScratch::default());
                for actual in [&prepared, &fallback] {
                    let mut scratch = String::new();
                    let found = Candidate {
                        index: &index,
                        names,
                        id,
                        full_path: &mut scratch,
                        has_path: false,
                    }
                    .matches(actual, &mut PhoneticScratch::default());
                    assert_eq!(found, expected, "{text}: {}", index.full_path(id).display());
                }
            }
        }
    }

    #[test]
    fn content_scope_requires_selective_filename_or_path_prefilter() {
        let index = Index::empty();
        let options = SearchOptions::default();
        for text in ["content:预算", "ext:txt content:预算", "a OR content:预算"] {
            let expression = parse_expression(&index, text, &options).unwrap();
            assert!(contains_content(&expression), "{text}");
            assert!(!has_selective_content_prefilter(&expression), "{text}");
        }
        for text in [
            "report content:预算",
            "path:QuickSearch content:README",
            "ext:txt report content:预算",
        ] {
            let expression = parse_expression(&index, text, &options).unwrap();
            assert!(
                has_selective_content_prefilter(&expression),
                "{text}"
            );
        }
    }
}

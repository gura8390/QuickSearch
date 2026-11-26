//! Pronunciation search preserves existing syntax, ordering, and count limits.
use std::{cmp::Ordering, collections::BTreeSet, path::PathBuf};
use quick_search::engine::{Entry, Index, IndexStats};
use quick_search::query::{SearchOptions, SearchResult, SortOrder, search};

const PARENTS: [&str; 2] = [r"C:\plain", r"C:\陈\项目"];
const ROWS: [(&str, u32, u32); 14] = [
    ("ifReport.txt", 0, 0),
    ("陈Report.txt", 0, 0),
    ("趁Report.txt", 0, 0),
    ("辰Report.txt", 0, 0),
    ("张.txt", 0, 0),
    ("report.txt", 1, 0),
    ("ifif.txt", 0, 0),
    ("陈趁.txt", 0, 0),
    ("陈report.txt", 0, 0),
    ("重.txt", 0, 0),
    ("行.rs", 1, 0),
    ("if.txt", 0, 0x8000_0000),
    ("report", 1, 0x10),
    ("literal.if", 0, 0),
];
const IF_NAMES: [&str; 8] = [
    "ifReport.txt",
    "陈Report.txt",
    "趁Report.txt",
    "辰Report.txt",
    "ifif.txt",
    "陈趁.txt",
    "陈report.txt",
    "literal.if",
];

fn fixture() -> Index {
    let mut entries = Vec::new();
    let mut names = String::new();
    for (ordinal, (name, parent, attributes)) in ROWS.into_iter().enumerate() {
        entries.push(Entry {
            name_start: names.len() as u32,
            name_len: name.len() as u32,
            parent,
            attributes,
            size: ordinal as u64 * 100,
            modified: 1_700_000_000 + ordinal as u64,
        });
        names.push_str(name);
    }
    // from_parts sorts entries for incremental lookup. Input ordinals above
    // define fixture metadata, never the runtime IDs used by result records.
    Index::from_parts(
        entries,
        names,
        PARENTS.into_iter().map(str::to_owned).collect(),
        IndexStats {
            files: 12,
            folders: 1,
            ..Default::default()
        },
    )
    .unwrap()
}

fn in_parent(parent: &str, names: &[&str]) -> BTreeSet<PathBuf> {
    names
        .iter()
        .map(|name| PathBuf::from(parent).join(name))
        .collect()
}

fn plain(names: &[&str]) -> BTreeSet<PathBuf> {
    in_parent(PARENTS[0], names)
}

fn ordered_paths(index: &Index, result: &SearchResult) -> Vec<PathBuf> {
    result
        .ids
        .iter()
        .map(|id| index.full_path(*id as usize))
        .collect()
}

fn paths(index: &Index, query: &str, options: &SearchOptions) -> BTreeSet<PathBuf> {
    let result = search(index, query, options, usize::MAX).unwrap();
    assert_eq!(result.total, result.ids.len());
    let paths: BTreeSet<_> = ordered_paths(index, &result).into_iter().collect();
    assert_eq!(
        paths.len(),
        result.total,
        "duplicate logical result: {query}"
    );
    paths
}

fn folded(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

fn fixture_stem(name: &str) -> &str {
    name.split_once('.').unwrap().0
}

fn expected_if_order(sort: SortOrder) -> Vec<PathBuf> {
    let expected = plain(&IF_NAMES);
    let mut rows: Vec<_> = ROWS
        .into_iter()
        .enumerate()
        .filter(|(_, (name, parent, _))| {
            expected.contains(&PathBuf::from(PARENTS[*parent as usize]).join(name))
        })
        .collect();
    // Independently materialized canonical keys over the declared fixture,
    // rather than invoking the optimized comparator or an empty search.
    // Every row has a unique raw path, so the final stable-ID tie never fires.
    rows.sort_by(
        |(a_ordinal, (a_name, a_parent, _)), (b_ordinal, (b_name, b_parent, _))| {
            let a_parent = PARENTS[*a_parent as usize];
            let b_parent = PARENTS[*b_parent as usize];
            let primary = match sort {
                SortOrder::Name | SortOrder::Preferred => {
                    let title = folded(fixture_stem(a_name)).cmp(&folded(fixture_stem(b_name)));
                    let kind = if sort == SortOrder::Preferred {
                        b_name.ends_with(".txt").cmp(&a_name.ends_with(".txt"))
                    } else {
                        Ordering::Equal
                    };
                    kind.then(title).then_with(|| b_ordinal.cmp(a_ordinal))
                }
                SortOrder::Path => folded(&format!(r"{a_parent}\{a_name}"))
                    .cmp(&folded(&format!(r"{b_parent}\{b_name}"))),
                // Fixture size and modified are strictly increasing by ordinal.
                SortOrder::Size | SortOrder::Modified => a_ordinal.cmp(b_ordinal),
            };
            primary
                .then_with(|| folded(a_name).cmp(&folded(b_name)))
                .then_with(|| folded(a_parent).cmp(&folded(b_parent)))
                .then_with(|| a_name.cmp(b_name))
        },
    );
    rows.into_iter()
        .map(|(_, (name, parent, _))| PathBuf::from(PARENTS[parent as usize]).join(name))
        .collect()
}

#[test]
fn default_api_is_literal_and_opt_in_unions_all_golden_matches() {
    let index = fixture();
    assert!(!SearchOptions::default().phonetic);
    let literal = SearchOptions::default();
    let enabled = SearchOptions {
        phonetic: true,
        ..Default::default()
    };
    assert_eq!(
        paths(&index, "if", &literal),
        plain(&["ifReport.txt", "ifif.txt", "literal.if"])
    );
    assert_eq!(paths(&index, "if", &enabled), plain(&IF_NAMES));
    assert_eq!(
        paths(&index, "ifif", &enabled),
        plain(&["ifif.txt", "陈趁.txt"])
    );
    assert_eq!(paths(&index, "cc", &enabled), plain(&["陈趁.txt"]));
    assert_eq!(paths(&index, "ii", &enabled), plain(&["陈趁.txt"]));
    assert_eq!(
        paths(&index, "f", &enabled),
        plain(&["ifReport.txt", "ifif.txt", "literal.if"])
    );
    // The ASCII filename contains raw "fi"; no extra Chinese syllable matches.
    assert_eq!(paths(&index, "fi", &enabled), plain(&["ifif.txt"]));
}

#[test]
fn raw_syntax_scope_and_mixed_ascii_case_are_preserved() {
    let index = fixture();
    let literal = SearchOptions::default();
    let enabled = SearchOptions {
        phonetic: true,
        ..Default::default()
    };
    for (query, expected) in [
        (
            "regex:if",
            plain(&["ifReport.txt", "ifif.txt", "literal.if"]),
        ),
        ("if*", plain(&["ifReport.txt", "ifif.txt"])),
        ("ext:if", plain(&["literal.if"])),
        (
            "path:if",
            plain(&["ifReport.txt", "ifif.txt", "literal.if"]),
        ),
        (
            r"parent:C:\陈\项目",
            in_parent(PARENTS[1], &["report.txt", "行.rs", "report"]),
        ),
    ] {
        assert_eq!(
            paths(&index, query, &enabled),
            expected,
            "phonetic option must preserve raw syntax: {query}"
        );
        assert_eq!(paths(&index, query, &literal), expected, "{query}");
    }
    let global_regex = SearchOptions {
        phonetic: true,
        regex: true,
        ..Default::default()
    };
    assert_eq!(
        paths(&index, "if", &global_regex),
        plain(&["ifReport.txt", "ifif.txt", "literal.if"])
    );
    let sensitive = SearchOptions {
        phonetic: true,
        case_sensitive: true,
        ..Default::default()
    };
    assert_eq!(
        paths(&index, "ifreport", &sensitive),
        plain(&["陈report.txt"])
    );
    assert_eq!(
        paths(&index, "IFReport", &sensitive),
        plain(&["陈Report.txt", "趁Report.txt", "辰Report.txt"])
    );
    assert_eq!(
        paths(&index, "ifreport", &enabled),
        plain(&[
            "ifReport.txt",
            "陈Report.txt",
            "趁Report.txt",
            "辰Report.txt",
            "陈report.txt"
        ])
    );
}

#[test]
fn match_path_checks_chinese_parent_once_without_changing_explicit_raw_path() {
    let index = fixture();
    let enabled = SearchOptions {
        phonetic: true,
        match_path: true,
        ..Default::default()
    };
    let mut expected = plain(&IF_NAMES);
    expected.extend(in_parent(PARENTS[1], &["report.txt", "行.rs", "report"]));
    assert_eq!(paths(&index, "if", &enabled), expected);
    assert_eq!(
        paths(&index, "path:if", &enabled),
        plain(&["ifReport.txt", "ifif.txt", "literal.if"])
    );
    let mut expected = plain(&["literal.if"]);
    expected.extend(in_parent(PARENTS[1], &["行.rs"]));
    assert_eq!(paths(&index, "if !ext:txt file:", &enabled), expected);
    assert!(paths(&index, r"parent:C:\if\项目", &enabled).is_empty());
}

#[test]
fn sorting_total_limit_and_boolean_composition_keep_exact_existing_contract() {
    let index = fixture();
    let expected = plain(&IF_NAMES);
    for sort in [
        SortOrder::Name,
        SortOrder::Path,
        SortOrder::Size,
        SortOrder::Modified,
    ] {
        let options = SearchOptions {
            phonetic: true,
            sort,
            ..Default::default()
        };
        let expected_order = expected_if_order(sort);
        let actual = search(&index, "if", &options, usize::MAX).unwrap();
        assert_eq!(ordered_paths(&index, &actual), expected_order);
        assert_eq!(actual.total, expected.len());
        for limit in [0, 1, 3, 1000] {
            let limited = search(&index, "if", &options, limit).unwrap();
            assert_eq!(limited.total, expected.len());
            assert_eq!(
                ordered_paths(&index, &limited),
                expected_order[..limit.min(expected_order.len())]
            );
        }
        let mut union = expected.clone();
        union.extend(plain(&["张.txt"]));
        assert_eq!(paths(&index, "if|张", &options), union);
        assert!(paths(&index, "if !if", &options).is_empty());
    }
}

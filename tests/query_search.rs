use quick_search::engine::{Entry, Index, IndexStats};
use quick_search::query::{SearchOptions, SortOrder, search};

fn fixture() -> Index {
    let directories = vec![
        r"C:\Documents".into(),
        r"C:\Documents\项目".into(),
        r"D:\Archives".into(),
    ];
    let rows = [
        ("Readme.TXT", 0, 0, 1024, 1_700_000_000),
        ("report draft.txt", 0, 0, 2048, 1_700_000_010),
        ("report final.pdf", 0, 0, 3_000_000, 1_700_000_020),
        ("文档甲.txt", 1, 0, 50, 1_700_000_030),
        ("Ärger.RS", 1, 0, 4096, 1_700_000_040),
        ("empty", 1, 0x10, 0, 1_700_000_050),
        ("report old.txt", 2, 0, 12, 1_700_000_060),
        ("deleted.txt", 2, 0x8000, 9, 1_700_000_070),
        ("report final.txt", 0, 0, 1024, 1_700_000_080),
        ("document report.txt", 0, 0x10, 0, 1_700_000_090),
    ];
    let mut entries = Vec::new();
    let mut names = String::new();
    for (name, parent, attributes, size, modified) in rows {
        entries.push(Entry {
            name_start: names.len() as u32,
            name_len: name.len() as u16,
            parent,
            attributes,
            size,
            modified,
        });
        names.push_str(name);
    }
    Index::from_parts(
        entries,
        names,
        directories,
        IndexStats {
            files: 7,
            folders: 2,
            ..Default::default()
        },
    )
    .unwrap()
}

fn names(query: &str) -> Vec<String> {
    let index = fixture();
    search(&index, query, &SearchOptions::default(), usize::MAX)
        .unwrap()
        .ids
        .iter()
        .copied()
        .map(|id| index.name(id as usize).to_owned())
        .collect()
}

#[test]
fn real_and_or_not_groups_quotes_and_everything_precedence() {
    assert_eq!(
        names("report !draft ext:txt"),
        ["document report.txt", "report final.txt", "report old.txt"]
    );
    assert_eq!(
        names("report!draft ext:txt"),
        names("report !draft ext:txt")
    );
    // Everything's default precedence is OR before AND.
    assert_eq!(
        names("report draft|final"),
        ["report draft.txt", "report final.txt", "report final.pdf"]
    );
    assert_eq!(
        names("<report draft>|Readme"),
        ["Readme.TXT", "report draft.txt"]
    );
    assert_eq!(
        names("\"report final\""),
        ["report final.txt", "report final.pdf"]
    );
    assert_eq!(names("!<report|readme> file:"), ["Ärger.RS", "文档甲.txt"]);
}

#[test]
fn actual_unicode_extensions_case_and_wildcards() {
    assert_eq!(names("ärger"), ["Ärger.RS"]);
    assert_eq!(names("case:ärger"), Vec::<String>::new());
    assert_eq!(names("文档?.TXT"), ["文档甲.txt"]);
    assert_eq!(names("ext:rs;pdf"), ["report final.pdf", "Ärger.RS"]);
    assert_eq!(
        names("*.txt file:"),
        [
            "Readme.TXT",
            "report draft.txt",
            "report final.txt",
            "report old.txt",
            "文档甲.txt"
        ]
    );
}

#[test]
fn full_paths_parent_and_global_option() {
    assert_eq!(names(r"parent:C:\Documents ext:pdf"), ["report final.pdf"]);
    assert_eq!(names(r"path:D:\Archives report"), ["report old.txt"]);
    assert_eq!(names("项目"), Vec::<String>::new());
    let index = fixture();
    let options = SearchOptions {
        match_path: true,
        ..Default::default()
    };
    let result = search(&index, "项目", &options, usize::MAX).unwrap();
    assert_eq!(result.total, 3);
    assert_eq!(names("folder:"), ["document report.txt", "empty"]);
}

#[test]
fn actual_sizes_dates_regex_and_unknown_syntax() {
    assert_eq!(names("size:>1mb"), ["report final.pdf"]);
    assert_eq!(
        names("size:1024..2048"),
        ["Readme.TXT", "report draft.txt", "report final.txt"]
    );
    let day = chrono::DateTime::from_timestamp(1_700_000_000, 0)
        .unwrap()
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d");
    assert_eq!(names(&format!("dm:{day}")).len(), 9);
    assert_eq!(names("regex:\"^report.*\\.pdf$\""), ["report final.pdf"]);
    let index = fixture();
    let options = SearchOptions {
        regex: true,
        ..Default::default()
    };
    assert_eq!(
        search(&index, "^readme\\.txt$|文档", &options, 10)
            .unwrap()
            .total,
        2
    );
    for query in [
        "content:secret",
        "ext:",
        "size:abc",
        "regex:[",
        "report |",
        "<report",
    ] {
        assert!(
            search(&index, query, &SearchOptions::default(), 10).is_err(),
            "{query}"
        );
    }
}

#[test]
fn bounded_results_equal_sorted_full_prefix_and_total_is_unlimited() {
    let index = fixture();
    for sort in [
        SortOrder::Name,
        SortOrder::Path,
        SortOrder::Size,
        SortOrder::Modified,
    ] {
        let options = SearchOptions {
            sort,
            ..Default::default()
        };
        for query in ["", "report", "!draft", "ext:txt;rs", "folder:"] {
            let all = search(&index, query, &options, usize::MAX).unwrap();
            for limit in [0, 1, 2, 3, 8, 9, 10, 100] {
                let limited = search(&index, query, &options, limit).unwrap();
                assert_eq!(limited.total, all.total, "{sort:?} {query} limit {limit}");
                assert_eq!(
                    limited.ids.as_slice(),
                    &all.ids[..limit.min(all.ids.len())],
                    "{sort:?} {query} limit {limit}"
                );
                assert!(limited.elapsed_ms.is_finite());
            }
        }
    }
}

#[test]
fn deleted_entries_and_contradictory_type_options_never_leak() {
    let index = fixture();
    let all = search(&index, "", &SearchOptions::default(), usize::MAX).unwrap();
    assert_eq!(all.total, 9);
    assert!(
        all.ids
            .iter()
            .all(|id| index.name(*id as usize) != "deleted.txt")
    );
    let options = SearchOptions {
        files_only: true,
        folders_only: true,
        ..Default::default()
    };
    assert_eq!(search(&index, "", &options, 100).unwrap().total, 0);
}

#[test]
fn persisted_bad_utf8_and_corrupted_entries_are_chinese_errors() {
    // Invalid UTF-8 is unrepresentable in the public String arena. Preserve
    // that failure coverage at the disk boundary with a correct checksum.
    let mut index = fixture();
    index.stats.files = 7;
    index.stats.folders = 2;
    let temporary = tempfile::tempdir().unwrap();
    let database = temporary.path().join("bad-utf8.db");
    index.save(&database).unwrap();
    let mut bytes = std::fs::read(&database).unwrap();
    assert_eq!(&bytes[..8], b"WWSSIDX2");
    bytes[72] = 0xff; // First byte of the encoded filename arena (after the empty big table).
    let checksum_offset = bytes.len() - 8;
    let checksum = bytes[..checksum_offset]
        .iter()
        .fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
    bytes[checksum_offset..].copy_from_slice(&checksum.to_le_bytes());
    std::fs::write(&database, bytes).unwrap();
    assert!(
        Index::load(&database)
            .unwrap_err()
            .to_string()
            .contains("编码损坏")
    );
    let index = fixture();
    let mut entries = index.entries().to_vec();
    entries[4].name_len = u16::MAX;
    assert!(
        Index::from_parts(
            entries,
            index.names().to_owned(),
            index.directories().to_vec(),
            index.stats.clone()
        )
        .unwrap_err()
        .to_string()
        .contains("边界损坏")
    );
    let index = fixture();
    let mut entries = index.entries().to_vec();
    let id = (0..entries.len())
        .find(|id| index.name(*id) == "文档甲.txt")
        .unwrap();
    entries[id].name_start += 1; // Inside a UTF-8 Chinese character.
    assert!(
        Index::from_parts(
            entries,
            index.names().to_owned(),
            index.directories().to_vec(),
            index.stats.clone()
        )
        .is_err()
    );
}

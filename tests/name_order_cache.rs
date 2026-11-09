use std::sync::atomic::AtomicBool;
use wanwu_search::{
    engine::{self, Entry, Index, IndexStats, ScanOptions},
    query::{SearchOptions, SortOrder, search, search_reference},
};

fn same(index: &Index, query: &str, options: &SearchOptions) {
    for limit in [0, 1, 1000, usize::MAX] {
        let expected = search_reference(index, query, options, limit).unwrap();
        let actual = search(index, query, options, limit).unwrap();
        assert_eq!(
            actual.total, expected.total,
            "{query:?} {:?} limit={limit}",
            options.sort
        );
        assert_eq!(
            actual.ids, expected.ids,
            "{query:?} {:?} limit={limit}",
            options.sort
        );
    }
}

#[test]
fn cold_sparse_dense_bitmap_all_ids_and_all_options_equal_reference() {
    let mut names = String::new();
    let mut entries = Vec::new();
    for i in 0..12_000u32 {
        let prefix = ["alpha", "中文报告", "ÄRGER", "K", "K", "ß", "ẞ", "𐐀", "𐐨"][i as usize % 9];
        let name = format!("{prefix}_{:05}.txt", i / 3);
        entries.push(Entry {
            name_start: names.len() as u32,
            name_len: name.len() as u32,
            parent: i % 3,
            attributes: 0,
            size: u64::from(i),
            modified: 1_700_000_000 + u64::from(i),
        });
        names.push_str(&name);
    }
    let index = Index::from_parts(
        entries,
        names,
        vec![
            r"C:\test\Alpha".into(),
            r"C:\test\alpha2".into(),
            r"D:\中文".into(),
        ],
        IndexStats {
            files: 12_000,
            ..Default::default()
        },
    )
    .unwrap();
    same(&index, "00001", &SearchOptions::default());
    assert_eq!(
        index.name_order_stats().builds,
        0,
        "sparse queries must not hide a cache build"
    );
    same(&index, "", &SearchOptions::default());
    assert_eq!(index.name_order_stats().builds, 1);
    for query in [
        "",
        "file:",
        "folder:",
        "alpha|中文报告",
        "!alpha",
        "ext:txt",
        "size:>8000",
        "K",
        "𐐀",
        "regex:.*",
        r"path:C:\test",
    ] {
        for sort in [
            SortOrder::Name,
            SortOrder::Path,
            SortOrder::Size,
            SortOrder::Modified,
        ] {
            same(
                &index,
                query,
                &SearchOptions {
                    sort,
                    ..Default::default()
                },
            );
        }
    }
    for options in [
        SearchOptions {
            case_sensitive: true,
            ..Default::default()
        },
        SearchOptions {
            match_path: true,
            ..Default::default()
        },
        SearchOptions {
            files_only: true,
            ..Default::default()
        },
        SearchOptions {
            folders_only: true,
            ..Default::default()
        },
        SearchOptions {
            regex: true,
            ..Default::default()
        },
    ] {
        same(&index, "alpha", &options);
    }
}

#[cfg(windows)]
#[test]
fn cached_order_survives_case_directory_hardlink_delete_and_overflow_updates() {
    let fixture = tempfile::tempdir().unwrap();
    let left = fixture.path().join("Alpha");
    let right = fixture.path().join("Beta");
    std::fs::create_dir(&left).unwrap();
    std::fs::create_dir(&right).unwrap();
    for i in 0..9_000 {
        let parent = if i % 2 == 0 { &left } else { &right };
        std::fs::write(parent.join(format!("alpha_{i:05}.txt")), b"x").unwrap();
    }
    let shared = left.join("shared.txt");
    let alias = right.join("shared.txt");
    std::fs::write(&shared, b"one").unwrap();
    std::fs::hard_link(&shared, &alias).unwrap();
    let options = ScanOptions {
        roots: vec![fixture.path().to_path_buf()],
        excluded: vec![],
        include_hidden: true,
    };
    let mut index = engine::build(&options, &AtomicBool::new(false), &|_| {}).unwrap();
    same(&index, "", &SearchOptions::default());
    let original = left.join("alpha_00000.txt");
    let upper = left.join("ALPHA_00000.TXT");
    let stable = (0..index.entries().len())
        .find(|id| index.full_path(*id) == original)
        .unwrap();
    std::fs::rename(&original, &upper).unwrap();
    index
        .refresh_paths(&[original, upper.clone()], &options)
        .unwrap();
    assert_eq!(index.name(stable), "ALPHA_00000.TXT");
    same(&index, "", &SearchOptions::default());
    same(&index, "case:ALPHA", &SearchOptions::default());
    std::fs::write(&shared, b"changed through hard link").unwrap();
    index
        .refresh_paths(std::slice::from_ref(&shared), &options)
        .unwrap();
    same(&index, "size:>1", &SearchOptions::default());
    std::fs::remove_file(&upper).unwrap();
    index.refresh_paths(&[upper], &options).unwrap();
    same(&index, "", &SearchOptions::default());
    let renamed = fixture.path().join("Zeta renamed");
    std::fs::rename(&left, &renamed).unwrap();
    index
        .refresh_paths(&[left, renamed.clone()], &options)
        .unwrap();
    same(&index, "", &SearchOptions::default());
    same(&index, "path:renamed", &SearchOptions::default());
    let new = renamed.join("新文件.txt");
    std::fs::write(&new, b"new").unwrap();
    index.refresh_paths(&[new], &options).unwrap();
    same(&index, "!folder:", &SearchOptions::default());
    // A roots notification is the real overflow/reconciliation entry point.
    index.refresh_paths(&options.roots, &options).unwrap();
    same(&index, "", &SearchOptions::default());
    assert!(index.name_order_stats().builds >= 1);
}

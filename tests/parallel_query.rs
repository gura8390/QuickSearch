use wanwu_search::{
    engine::{Entry, Index, IndexStats},
    query::{SearchOptions, SortOrder, search, search_reference},
};

fn large_index() -> Index {
    large_index_with_prefixes(&[
        "same",
        "SAME",
        "中文报告",
        "ÄRGER",
        "K",
        "K",
        "ſ",
        "S",
        "ß",
        "ẞ",
        "𐐨",
        "𐐀",
    ])
}

fn large_index_with_prefixes(prefixes: &[&str]) -> Index {
    let mut names = String::new();
    let mut entries = Vec::new();
    let mut stats = IndexStats::default();
    for id in 0..60_013u32 {
        let prefix = prefixes[id as usize % prefixes.len()];
        // Repeated basenames in different parent paths exercise every Name
        // tie breaker, including raw spelling and the stable global ID.
        let name = format!(
            "{prefix}_{:04}.{}",
            id / 36,
            ["txt", "RS", "pdf"][id as usize % 3]
        );
        let deleted = id % 101 == 0;
        let folder = id % 13 == 0;
        let attributes = if deleted { 0x8000_0000 } else { 0 } | if folder { 0x10 } else { 0 };
        if !deleted {
            if folder {
                stats.folders += 1;
            } else {
                stats.files += 1;
            }
        }
        entries.push(Entry {
            name_start: names.len() as u32,
            name_len: name.len() as u32,
            parent: id % 3,
            attributes,
            size: u64::from(id) * 7,
            modified: 1_700_000_000 + u64::from(id),
        });
        names.push_str(&name);
    }
    Index::from_parts(
        entries,
        names,
        vec![
            r"C:\测试\Alpha".into(),
            r"C:\测试\alpha".into(),
            r"D:\项目".into(),
        ],
        stats,
    )
    .unwrap()
}

#[test]
fn phonetic_parallel_topk_and_warm_bitmap_preserve_ordered_reference_results() {
    let index = large_index_with_prefixes(&[
        "陈Report",
        "趁report",
        "辰Report",
        "陈趁",
        "重行",
        "ifReport",
        "张",
        "plain",
    ]);
    let enabled = SearchOptions {
        phonetic: true,
        ..Default::default()
    };
    for text in [
        "if",
        "cc",
        "ii",
        "vs",
        "if|张",
        "if !ext:pdf",
        "regex:if",
        "if*",
        "ext:rs",
    ] {
        for limit in [0, 1, 1000] {
            same(&index, text, &enabled, limit);
        }
    }
    assert_eq!(index.name_order_stats().builds, 0);
    same(&index, "if", &enabled, usize::MAX);
    assert_eq!(index.name_order_stats().builds, 1);
    for text in ["if", "ii", "ifreport", "xk", "if !ext:pdf"] {
        same(&index, text, &enabled, 1000);
    }
    for options in [
        SearchOptions {
            phonetic: true,
            case_sensitive: true,
            ..Default::default()
        },
        SearchOptions {
            phonetic: true,
            match_path: true,
            ..Default::default()
        },
        SearchOptions {
            phonetic: true,
            sort: SortOrder::Path,
            ..Default::default()
        },
        SearchOptions {
            phonetic: true,
            sort: SortOrder::Size,
            ..Default::default()
        },
        SearchOptions {
            phonetic: true,
            sort: SortOrder::Modified,
            ..Default::default()
        },
    ] {
        same(&index, "ifreport|ceui", &options, 1000);
    }
}

fn same(index: &Index, text: &str, options: &SearchOptions, limit: usize) {
    let expected = search_reference(index, text, options, limit).unwrap();
    let actual = search(index, text, options, limit).unwrap();
    assert_eq!(
        actual.total, expected.total,
        "total {text:?} {options:?} {limit}"
    );
    assert_eq!(
        actual.ids, expected.ids,
        "ordered IDs {text:?} {options:?} {limit}"
    );
}

#[test]
fn gram_filtered_cold_and_warm_paths_equal_unfiltered_reference_for_all_options() {
    let index = large_index_with_prefixes(&[
        "needleAlpha",
        "NEEDLEBeta",
        "unrelated",
        "陈趁",
        "陈Report",
        "ifReport",
        "ſearch",
        "Kernel",
        "plain",
        "张",
        "Straße",
        "Σ_中文",
    ]);
    assert_eq!(index.name_order_stats().gram_capacity_bytes, 0);
    // Reference remains an independent full scan even for an eligible term.
    search_reference(&index, "needle", &SearchOptions::default(), 1000).unwrap();
    assert_eq!(index.name_order_stats().gram_capacity_bytes, 0);
    for text in [
        "needle",
        "NEEDLE",
        "search",
        "kernel",
        "ifif",
        "if",
        "cc",
        "ii",
        "ke",
        "se",
        "ss",
        "ifreport",
        "zzqnomatch",
    ] {
        for phonetic in [false, true] {
            let options = SearchOptions {
                phonetic,
                ..Default::default()
            };
            for limit in [0, 1, 1000] {
                same(&index, text, &options, limit);
            }
        }
    }
    assert_eq!(index.name_order_stats().gram_len, 60_013);
    assert_eq!(index.name_order_stats().builds, 0);
    same(&index, "needle", &SearchOptions::default(), usize::MAX);
    assert_eq!(index.name_order_stats().builds, 1);
    for options in [
        SearchOptions::default(),
        SearchOptions {
            case_sensitive: true,
            ..Default::default()
        },
        SearchOptions {
            phonetic: true,
            ..Default::default()
        },
        SearchOptions {
            phonetic: true,
            files_only: true,
            ..Default::default()
        },
        SearchOptions {
            phonetic: true,
            folders_only: true,
            ..Default::default()
        },
        SearchOptions {
            files_only: true,
            folders_only: true,
            ..Default::default()
        },
        SearchOptions {
            match_path: true,
            phonetic: true,
            ..Default::default()
        },
        SearchOptions {
            sort: SortOrder::Path,
            phonetic: true,
            ..Default::default()
        },
        SearchOptions {
            sort: SortOrder::Size,
            phonetic: true,
            ..Default::default()
        },
        SearchOptions {
            sort: SortOrder::Modified,
            phonetic: true,
            ..Default::default()
        },
    ] {
        for text in [
            "needle", "ifif", "if", "cc", "ii", "ke", "se", "ss", "search", "kernel", "ifreport",
        ] {
            same(&index, text, &options, 1000);
        }
    }
    for text in [
        "needle|ifif",
        "needle !beta",
        "needle*",
        "regex:needle",
        "ext:rs",
        "path:needle",
    ] {
        same(
            &index,
            text,
            &SearchOptions {
                phonetic: true,
                ..Default::default()
            },
            usize::MAX,
        );
    }
}

#[test]
fn two_key_phonetic_terms_match_reference_in_cold_full_and_warm_all_sort_modes() {
    for text in ["if", "cc", "ii"] {
        let index = large_index_with_prefixes(&[
            "陈趁",
            "陈Report",
            "ifReport",
            "unrelated",
            "ſearch",
            "Kernel",
        ]);
        let enabled = SearchOptions {
            phonetic: true,
            ..Default::default()
        };
        // First count-only request constructs the two-byte table, while the
        // bounded Name path still has no full NameOrder to reuse.
        for limit in [0, 1, 1000] {
            same(&index, text, &enabled, limit);
        }
        assert_eq!(index.name_order_stats().gram_len, 60_013);
        assert_eq!(index.name_order_stats().builds, 0);

        // A separate fresh index exercises a truly cold unbounded first query,
        // including both gram construction and full NameOrder construction.
        let full = large_index_with_prefixes(&[
            "陈趁",
            "陈Report",
            "ifReport",
            "unrelated",
            "ſearch",
            "Kernel",
        ]);
        assert_eq!(full.name_order_stats().gram_len, 0);
        same(&full, text, &enabled, usize::MAX);
        assert_eq!(full.name_order_stats().gram_len, 60_013);
        assert_eq!(full.name_order_stats().builds, 1);
        for sort in [
            SortOrder::Name,
            SortOrder::Path,
            SortOrder::Size,
            SortOrder::Modified,
        ] {
            for options in [
                SearchOptions {
                    phonetic: true,
                    sort,
                    ..Default::default()
                },
                SearchOptions {
                    phonetic: true,
                    sort,
                    case_sensitive: true,
                    ..Default::default()
                },
                SearchOptions {
                    phonetic: true,
                    sort,
                    files_only: true,
                    ..Default::default()
                },
                SearchOptions {
                    phonetic: true,
                    sort,
                    folders_only: true,
                    ..Default::default()
                },
            ] {
                for limit in [0, 1, 1000, usize::MAX] {
                    same(&full, text, &options, limit);
                }
            }
        }
        for query in [
            format!("{text}|kernel"),
            format!("{text} !ext:rs"),
            format!("!{text}"),
            format!("regex:{text}"),
            format!("path:{text}"),
        ] {
            same(&full, &query, &enabled, usize::MAX);
        }
    }
}

#[test]
fn cold_bounded_parallel_top_k_counts_all_without_building_full_order() {
    let index = large_index();
    for text in [
        "",
        "file:",
        "folder:",
        "same|中文报告",
        "!same",
        "ext:txt",
        "size:>100000",
        "regex:^[KKſS]",
        r"path:C:\测试",
    ] {
        for limit in [0, 1, 1000] {
            same(&index, text, &SearchOptions::default(), limit);
        }
    }
    assert_eq!(
        index.name_order_stats().builds,
        0,
        "bounded first requests must not hide an N-entry sort"
    );
    for sort in [SortOrder::Path, SortOrder::Size, SortOrder::Modified] {
        for limit in [0, 1, 1000, usize::MAX] {
            same(
                &index,
                "same|中文报告",
                &SearchOptions {
                    sort,
                    ..Default::default()
                },
                limit,
            );
        }
    }
    assert_eq!(index.name_order_stats().builds, 0);
}

#[test]
fn parallel_unbounded_and_warm_bitmap_match_reference_in_global_id_order() {
    let index = large_index();
    same(&index, "", &SearchOptions::default(), usize::MAX);
    assert_eq!(index.name_order_stats().builds, 1);
    for text in [
        "",
        "same",
        "中文",
        "K",
        "𐐀",
        "ext:txt",
        "file:",
        "folder:",
        "!same",
        "size:>100000",
        "dm:>=2023-11-14",
        r"path:C:\测试",
    ] {
        for limit in [0, 1, 1000, usize::MAX] {
            same(&index, text, &SearchOptions::default(), limit);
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
            files_only: true,
            folders_only: true,
            ..Default::default()
        },
        SearchOptions {
            regex: true,
            ..Default::default()
        },
    ] {
        same(&index, "same", &options, usize::MAX);
    }
    assert_eq!(index.name_order_stats().builds, 1);
    assert!(search(&index, "regex:[", &SearchOptions::default(), 1000).is_err());
}

#[test]
fn parallel_parser_retains_supported_query_length_and_group_depth() {
    let index = large_index();
    let options = SearchOptions::default();
    let nested = format!("{}same{}", "(".repeat(63), ")".repeat(63));
    same(&index, &nested, &options, 0);
    same(&index, &"a".repeat(64 * 1024), &options, 0);
    let complex_regex = format!("(?:{})", "a?".repeat(10_000));
    same(
        &index,
        &complex_regex,
        &SearchOptions {
            regex: true,
            ..Default::default()
        },
        0,
    );
    assert!(search(&index, &"a".repeat(64 * 1024 + 1), &options, 0).is_err());
}

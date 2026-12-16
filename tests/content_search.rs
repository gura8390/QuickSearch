//! On-demand content search reads candidate files without adding a persistent
//! content index to the name index.
use quick_search::engine::{self, ScanOptions};
use quick_search::query::{SearchOptions, search};
use std::sync::atomic::AtomicBool;

fn fixture() -> (tempfile::TempDir, quick_search::engine::Index) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("report.txt"), "预算内容: alpha\n预算需要审批").unwrap();
    std::fs::write(root.join("notes.txt"), "预算内容: beta").unwrap();
    let mut utf16 = vec![0xff, 0xfe];
    for unit in "预算内容: gamma".encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(root.join("report-utf16.txt"), utf16).unwrap();
    std::fs::write(root.join("binary.bin"), [0u8, 1, 2, 0xff, 0xfe, 0x80]).unwrap();
    let options = ScanOptions {
        roots: vec![root],
        excluded: Vec::new(),
        include_hidden: true,
    };
    let index = engine::build(&options, &AtomicBool::new(false), &|_| {}).unwrap();
    (temp, index)
}

fn matching_paths(index: &quick_search::engine::Index, text: &str) -> Vec<String> {
    let result = search(index, text, &SearchOptions::default(), usize::MAX).unwrap();
    let mut paths: Vec<_> = result
        .ids
        .iter()
        .map(|&id| index.full_path(id as usize).to_string_lossy().into_owned())
        .collect();
    paths.sort();
    paths
}

#[test]
fn content_search_matches_utf8_utf16_and_combines_with_name_filters() {
    let (_temp, index) = fixture();
    let all = matching_paths(&index, "content:预算");
    assert_eq!(all.len(), 3, "{all:?}");
    assert!(all.iter().any(|path| path.ends_with("report.txt")));
    assert!(all.iter().any(|path| path.ends_with("notes.txt")));
    assert!(all.iter().any(|path| path.ends_with("report-utf16.txt")));
    assert!(!all.iter().any(|path| path.ends_with("binary.bin")));

    let filtered = matching_paths(&index, "report content:预算");
    assert_eq!(filtered.len(), 2, "{filtered:?}");
    assert!(filtered.iter().all(|path| path.contains("report")));

    let case = matching_paths(&index, "content:ALPHA");
    assert_eq!(case.len(), 1, "{case:?}");
    assert!(case[0].ends_with("report.txt"));

    let chinese = matching_paths(&index, "内容:预算");
    assert_eq!(chinese, all);
}

#[test]
fn content_search_skips_directories_and_missing_files() {
    let (_temp, index) = fixture();
    // Make one indexed file disappear after indexing: a content search must
    // skip it rather than failing the whole query.
    let path = index
        .entries()
        .iter()
        .enumerate()
        .find_map(|(id, _)| {
            index
                .full_path(id)
                .to_str()
                .filter(|path| path.ends_with("notes.txt"))
                .map(str::to_owned)
        })
        .unwrap();
    std::fs::remove_file(path).unwrap();
    let result = search(&index, "content:预算", &SearchOptions::default(), usize::MAX).unwrap();
    assert_eq!(result.total, 2);
}

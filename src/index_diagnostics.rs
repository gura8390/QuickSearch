//! Bounded on-disk evidence for index failures; normal notifications do not write.
use anyhow::{Context, Result};
use serde_json::json;
use std::path::Path;
use quick_search::{engine::Index, watch::Change};

pub(crate) fn save_snapshot(
    data_dir: &Path,
    index: &Index,
    context: &str,
    changes: &[Change],
    batch_error: Option<&str>,
) -> Result<()> {
    let diagnostics: Vec<_> = index
        .diagnostics()
        .iter()
        .map(|item| {
            #[cfg(windows)]
            let raw_path = {
                use std::os::windows::ffi::OsStrExt;
                item.path
                    .to_str()
                    .is_none()
                    .then(|| item.path.as_os_str().encode_wide().collect::<Vec<_>>())
            };
            #[cfg(not(windows))]
            let raw_path: Option<Vec<u16>> = None;
            json!({"phase":item.phase,"path":item.path.to_string_lossy(),
                "path_was_lossy":item.path.to_str().is_none(),
                "path_utf16_when_lossy":raw_path,"os_error":item.os_error,
                "message":item.message})
        })
        .collect();
    let triggers: Vec<_> = changes
        .iter()
        .take(64)
        .map(|change| json!({"path":change.path.to_string_lossy(),"kind":format!("{:?}",change.kind)}))
        .collect();
    let value = json!({
        "schema":"quicksearch.index-error-snapshot.v1",
        "version":env!("CARGO_PKG_VERSION"),"pid":std::process::id(),
        "unix_ms":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
        "context":context,"total_error_operations":index.stats.errors,
        "files":index.stats.files,"folders":index.stats.folders,
        "retained_diagnostic_count":diagnostics.len(),
        "detail_not_retained_count":index.stats.errors.saturating_sub(diagnostics.len() as u64),
        "diagnostics":diagnostics,"batch_error":batch_error,
        "trigger_change_count":changes.len(),"sampled_trigger_changes":triggers,
        "counter_semantics":"累计失败操作次数，不代表损坏数据库条目数；加载的旧计数可能没有路径详情。"
    });
    let path = data_dir.join("last-index-diagnostics.json");
    let temporary = data_dir.join(format!("last-index-diagnostics-{}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(&value).context("无法编码索引诊断")?;
    std::fs::write(&temporary, bytes).context("无法写入索引诊断临时文件")?;
    if let Err(error) = std::fs::rename(&temporary, &path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error).context("无法更新索引诊断记录");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use quick_search::engine::{ScanOptions, build};

    #[test]
    fn real_missing_root_and_legacy_unknown_counts_survive_snapshot_replace() {
        let folder = tempfile::tempdir().unwrap();
        let missing = folder.path().join("不存在的测试根目录");
        let index = build(
            &ScanOptions {
                roots: vec![folder.path().to_path_buf(), missing.clone()],
                ..Default::default()
            },
            &AtomicBool::new(false),
            &|_| {},
        )
        .unwrap();
        save_snapshot(folder.path(), &index, "initial-replay", &[], None).unwrap();
        let path = folder.path().join("last-index-diagnostics.json");
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["total_error_operations"], 1);
        assert_eq!(value["diagnostics"][0]["path"], missing.to_str().unwrap());
        assert!(value["diagnostics"][0]["os_error"].is_number());
        let mut legacy = Index::empty();
        legacy.stats.errors = 98;
        save_snapshot(folder.path(), &legacy, "legacy-load", &[], None).unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["total_error_operations"], 98);
        assert_eq!(value["detail_not_retained_count"], 98);
        assert!(value["diagnostics"].as_array().unwrap().is_empty());
    }
}

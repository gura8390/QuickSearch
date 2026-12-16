#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app_catalog;
mod bench_server;
mod header_accessibility;
mod index_diagnostics;
mod main_style;
mod mcp_server;
mod presentation;
mod result_accessibility;
mod result_icons;
mod search_category;
mod supervisor;
mod ui;
use anyhow::{Context, Result};
use std::{path::PathBuf, sync::atomic::AtomicBool, time::Instant};
use quick_search::{config, engine, query, watch};

fn main() {
    if let Err(error) = dispatch() {
        let message = format!("{name}运行失败：{error:#}", name = config::PRODUCT_NAME);
        if let Some(path) = std::env::args_os()
            .skip(1)
            .collect::<Vec<_>>()
            .windows(2)
            .find(|pair| pair[0] == "--error-file")
            .map(|pair| PathBuf::from(&pair[1]))
        {
            let _ = std::fs::write(path, &message);
        }
        eprintln!("{message}");
        if !std::env::args().any(|v| {
            matches!(
                v.as_str(),
                "--index"
                    | "--index-ntfs"
                    | "--benchmark"
                    | "--serve-benchmark"
                    | "--query"
                    | "--metadata-broker"
                    | "--preview-worker"
                    | "--mcp"
            )
        }) {
            #[cfg(windows)]
            unsafe {
                use windows_sys::Win32::UI::WindowsAndMessaging::*;
                let message: Vec<u16> = message.encode_utf16().chain(Some(0)).collect();
                let title: Vec<u16> = supervisor::PRODUCT.encode_utf16().chain(Some(0)).collect();
                MessageBoxW(
                    std::ptr::null_mut(),
                    message.as_ptr(),
                    title.as_ptr(),
                    MB_OK | MB_ICONERROR,
                );
            }
        }
        std::process::exit(1);
    }
}

fn dispatch() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |name: &str| -> Option<String> {
        args.iter()
            .position(|v| v == name)
            .and_then(|i| args.get(i + 1).cloned())
    };
    let data_dir = value("--data-dir")
        .map(PathBuf::from)
        .unwrap_or_else(config::default_data_dir);
    std::fs::create_dir_all(&data_dir).context("无法创建数据目录")?;
    if args.iter().any(|value| value == "--mcp") {
        return mcp_server::run(
            data_dir.clone(),
            value("--mcp-port"),
            value("--mcp-idle-seconds"),
        );
    }
    if args.iter().any(|value| value == "--metadata-broker") {
        let pipe = value("--broker-pipe").context("缺少元数据辅助管道")?;
        let owner_pid = value("--owner-pid")
            .context("缺少元数据辅助所属进程")?
            .parse::<u32>()
            .context("元数据辅助所属进程无效")?;
        let owner_created = value("--owner-created")
            .context("缺少元数据辅助所属进程创建时间")?
            .parse::<u64>()
            .context("元数据辅助所属进程创建时间无效")?;
        let options = engine::ScanOptions {
            roots: serde_json::from_str(&value("--roots-json").context("缺少元数据辅助索引范围")?)?,
            excluded: serde_json::from_str(
                &value("--excluded-json").context("缺少元数据辅助排除范围")?,
            )?,
            include_hidden: true,
        };
        return quick_search::metadata_broker::run_worker(
            &pipe,
            owner_pid,
            owner_created,
            &options,
            &data_dir,
        );
    }
    if let Some(pipe_name) = value("--serve-benchmark") {
        let workers = value("--benchmark-workers")
            .map(|text| text.parse::<usize>().context("诊断线程数必须是整数"))
            .transpose()?;
        let scan_cap = value("--benchmark-scan-cap")
            .map(|text| text.parse::<usize>().context("扫描分块数必须是整数"))
            .transpose()?;
        return bench_server::run(
            &data_dir,
            &pipe_name,
            value("--ready-file").as_deref().map(std::path::Path::new),
            workers,
            scan_cap,
            value("--profile-log").as_deref().map(std::path::Path::new),
        );
    }
    if args.iter().any(|v| v == "--index" || v == "--index-ntfs") {
        let cfg = config::AppConfig::load(&data_dir)?;
        let roots: Vec<PathBuf> = value("--roots-json")
            .map(|v| serde_json::from_str::<Vec<PathBuf>>(&v))
            .transpose()?
            .unwrap_or(cfg.roots);
        let excluded: Vec<PathBuf> = value("--excluded-json")
            .map(|v| serde_json::from_str(&v))
            .transpose()?
            .unwrap_or(cfg.excluded);
        let options = engine::ScanOptions {
            roots: engine::present_roots(&roots),
            excluded,
            include_hidden: cfg.include_hidden,
        };
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let done = std::sync::Arc::new(AtomicBool::new(false));
        let progress_file = value("--progress-file");
        let progress = |state: engine::ScanProgress| {
            if let Some(path) = &progress_file {
                let _=std::fs::write(path,serde_json::to_vec(&serde_json::json!({"files":state.files,"folders":state.folders,"errors":state.errors,"current":state.current})).unwrap_or_default());
            }
        };
        let cancellation_thread = if let Some(cancel_file) = value("--cancel-file") {
            let cancelled = cancel.clone();
            let finished = done.clone();
            Some(std::thread::spawn(move || {
                while !finished.load(std::sync::atomic::Ordering::Relaxed) {
                    if std::path::Path::new(&cancel_file).exists() {
                        cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }))
        } else {
            None
        };
        let built = if args.iter().any(|v| v == "--index-ntfs") {
            quick_search::ntfs::build_with_report(&options, &cancel, &progress).map(
                |(index, report)| {
                    let output = serde_json::json!({"stats":index.stats,"ntfs":report});
                    (index, output)
                },
            )
        } else {
            engine::build(&options, &cancel, &progress).map(|index| {
                let output = serde_json::json!(index.stats);
                (index, output)
            })
        };
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = cancellation_thread {
            let _ = thread.join();
        }
        let (index, output) = built?;
        let db_output = value("--db-output")
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("index.db"));
        index.save(&db_output)?;
        let output = serde_json::to_string_pretty(&output)?;
        if let Some(path) = value("--output") {
            std::fs::write(path, output)?;
        } else {
            println!("{output}");
        }
        return Ok(());
    }
    if let Some(request_path) = value("--benchmark") {
        let request: serde_json::Value = serde_json::from_slice(&std::fs::read(request_path)?)?;
        let load_start = Instant::now();
        let index = engine::Index::load(&data_dir.join("index.db"))?;
        let load_ms = load_start.elapsed().as_secs_f64() * 1000.0;
        let queries = request["queries"]
            .as_array()
            .context("测试请求缺少 queries")?;
        let rounds = request["rounds"].as_u64().unwrap_or(10);
        let limit = request["limit"]
            .as_u64()
            .map(|v| v as usize)
            .unwrap_or(1000);
        let options = query::SearchOptions {
            phonetic: request["phonetic"].as_bool().unwrap_or(false),
            ..Default::default()
        };
        let mut samples = Vec::new();
        for round in 0..rounds {
            for text in queries {
                let text = text.as_str().context("搜索词必须是字符串")?;
                let result = query::search(&index, text, &options, limit)?;
                let paths: Vec<_> = if round == 0 {
                    result
                        .ids
                        .iter()
                        .map(|&id| index.full_path(id as usize).to_string_lossy().into_owned())
                        .collect()
                } else {
                    Vec::new()
                };
                samples.push(serde_json::json!({"round":round,"query":text,"total":result.total,"elapsed_ms":result.elapsed_ms,"paths":paths}));
            }
        }
        let output = serde_json::json!({"version":env!("CARGO_PKG_VERSION"),"load_ms":load_ms,"entries":index.entries().len(),"index_stats":index.stats,"phonetic":options.phonetic,"samples":samples});
        let path = value("--output").context("基准模式需要 --output")?;
        std::fs::write(path, serde_json::to_vec_pretty(&output)?)?;
        return Ok(());
    }
    if let Some(text) = value("--query") {
        let index = engine::Index::load(&data_dir.join("index.db"))?;
        // A one-shot process cannot amortize a persistent Name order.
        let options = query::SearchOptions {
            phonetic: args.iter().any(|argument| argument == "--phonetic"),
            ..Default::default()
        };
        let result = query::search_reference(&index, &text, &options, usize::MAX)?;
        let paths: Vec<_> = result
            .ids
            .iter()
            .map(|&id| index.full_path(id as usize).to_string_lossy().into_owned())
            .collect();
        let path = value("--output").context("查询模式需要 --output")?;
        std::fs::write(
            path,
            serde_json::to_vec_pretty(
                &serde_json::json!({"total":result.total,"elapsed_ms":result.elapsed_ms,"phonetic":options.phonetic,"paths":paths}),
            )?,
        )?;
        return Ok(());
    }
    if args.iter().any(|arg| arg == "--preview-worker") {
        supervisor::validate_worker_owner(&data_dir)?;
        ui::run(data_dir)
    } else {
        supervisor::run(data_dir)
    }
}

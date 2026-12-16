use anyhow::{Context, Result, bail};
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
};
use quick_search::{
    engine::Index,
    query::{self, SearchOptions},
};

#[derive(Default, serde::Serialize)]
struct RequestTiming {
    sequence: u64,
    query: String,
    limit: usize,
    reference: bool,
    pipe_read_wait_ms: f64,
    parse_ms: f64,
    engine_wall_ms: f64,
    path_materialization_ms: f64,
    response_value_ms: f64,
    serialization_ms: f64,
    pipe_write_flush_ms: f64,
    request_wall_ms: f64,
}

fn elapsed(clock: Option<std::time::Instant>) -> f64 {
    clock.map_or(0.0, |value| value.elapsed().as_secs_f64() * 1000.0)
}

#[cfg(windows)]
pub fn run(
    data_dir: &Path,
    pipe_name: &str,
    ready_file: Option<&Path>,
    workers: Option<usize>,
    scan_cap: Option<usize>,
    profile_log: Option<&Path>,
) -> Result<()> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::{Foundation::*, Storage::FileSystem::*, System::Pipes::*};
    if pipe_name.is_empty()
        || pipe_name.len() > 120
        || !pipe_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("基准管道名无效");
    }
    match (workers, scan_cap) {
        (Some(workers), Some(cap)) => query::configure_benchmark_parallel(workers, cap)?,
        (Some(workers), None) => query::configure_benchmark_workers(workers)?,
        (None, Some(_)) => bail!("扫描分块诊断必须同时指定查询线程数。"),
        (None, None) => {}
    }
    let mut timing_log = profile_log
        .map(|path| {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
        })
        .transpose()
        .context("无法创建查询阶段诊断日志，已有文件不会覆盖")?;
    let profiling = timing_log.is_some();
    let started = std::time::Instant::now();
    let index = Index::load(&data_dir.join("index.db"))?;
    let load_ms = started.elapsed().as_secs_f64() * 1000.;
    let pipe: Vec<u16> = format!("\\\\.\\pipe\\{pipe_name}")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let handle = unsafe {
        CreateNamedPipeW(
            pipe.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            64 * 1024,
            64 * 1024,
            0,
            std::ptr::null(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error()).context("无法创建隔离基准管道");
    }
    // File接管句柄，所有错误分支均关闭，不留下后台服务。
    let mut file = unsafe { std::fs::File::from_raw_handle(handle.cast()) };
    if let Some(path) = ready_file {
        std::fs::write(
            path,
            serde_json::to_vec(
                &serde_json::json!({"ready":true,"pid":std::process::id(),"load_ms":load_ms,"entries":index.stats.files+index.stats.folders,"benchmark_workers_requested":workers,"benchmark_scan_cap_requested":scan_cap,"profile_log_enabled":profiling,"parallel_state":query::benchmark_parallel_state()}),
            )?,
        )?;
    }
    if unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) } == 0
        && unsafe { GetLastError() } != ERROR_PIPE_CONNECTED
    {
        return Err(std::io::Error::last_os_error()).context("基准客户端连接失败");
    }
    let mut reader = BufReader::new(file.try_clone()?);
    let mut sequence = 0u64;
    loop {
        let mut line = String::new();
        let read_clock = profiling.then(std::time::Instant::now);
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let request_clock = profiling.then(std::time::Instant::now);
        sequence += 1;
        let mut timing = RequestTiming {
            sequence,
            pipe_read_wait_ms: elapsed(read_clock),
            ..RequestTiming::default()
        };
        if line.len() > 1024 * 1024 {
            bail!("基准请求过长");
        }
        let response = (|| -> Result<serde_json::Value> {
            let parse_clock = profiling.then(std::time::Instant::now);
            let request: serde_json::Value =
                serde_json::from_str(&line).context("基准请求必须是 JSON")?;
            if request["quit"].as_bool() == Some(true) {
                return Ok(serde_json::json!({"quit":true}));
            }
            let text = request["query"].as_str().context("缺少 query 搜索词")?;
            let limit = request["limit"]
                .as_u64()
                .map(|v| v as usize)
                .unwrap_or(1000);
            let options = SearchOptions {
                case_sensitive: request["case_sensitive"].as_bool().unwrap_or(false),
                match_path: request["match_path"].as_bool().unwrap_or(false),
                regex: request["regex"].as_bool().unwrap_or(false),
                phonetic: request["phonetic"].as_bool().unwrap_or(false),
                files_only: request["files_only"].as_bool().unwrap_or(false),
                folders_only: request["folders_only"].as_bool().unwrap_or(false),
                sort: request
                    .get("sort")
                    .map(|sort| serde_json::from_value(sort.clone()))
                    .transpose()
                    .context("排序方式无效")?
                    .unwrap_or_default(),
            };
            timing.parse_ms = elapsed(parse_clock);
            if profiling {
                timing.query = text.to_owned();
                timing.limit = limit;
                timing.reference = request["reference"].as_bool() == Some(true);
            }
            let engine_clock = profiling.then(std::time::Instant::now);
            let result = if request["reference"].as_bool() == Some(true) {
                query::search_reference(&index, text, &options, limit)?
            } else {
                query::search(&index, text, &options, limit)?
            };
            timing.engine_wall_ms = elapsed(engine_clock);
            let path_clock = profiling.then(std::time::Instant::now);
            let paths: Vec<String> = if request["materialize_paths"].as_bool() == Some(false) {
                Vec::new()
            } else {
                result
                    .ids
                    .iter()
                    .map(|id| index.full_path(*id as usize).to_string_lossy().into_owned())
                    .collect()
            };
            timing.path_materialization_ms = elapsed(path_clock);
            let value_clock = profiling.then(std::time::Instant::now);
            let mut response = serde_json::json!({"total":result.total,"elapsed_ms":result.elapsed_ms,"paths":paths,"returned":result.ids.len(),"cache_stats":index.name_order_stats()});
            if request["include_ids"].as_bool() == Some(true) {
                response["ids"] = serde_json::json!(result.ids);
            }
            if request["metadata"].as_bool() == Some(true) {
                response["metadata"]=serde_json::json!(result.ids.iter().map(|id|{let entry=&index.entries()[*id as usize];serde_json::json!({"size":index.entry_size(*id as usize),"modified":entry.modified,"directory":entry.attributes&0x10!=0})}).collect::<Vec<_>>());
            }
            if request["parallel_state"].as_bool() == Some(true) {
                response["parallel_state"] = serde_json::json!(query::benchmark_parallel_state());
            }
            timing.response_value_ms = elapsed(value_clock);
            Ok(response)
        })();
        let response =
            response.unwrap_or_else(|error| serde_json::json!({"error":format!("{error:#}")}));
        let serialize_clock = profiling.then(std::time::Instant::now);
        let bytes = serde_json::to_vec(&response)?;
        timing.serialization_ms = elapsed(serialize_clock);
        let write_clock = profiling.then(std::time::Instant::now);
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.flush()?;
        timing.pipe_write_flush_ms = elapsed(write_clock);
        timing.request_wall_ms = elapsed(request_clock);
        if let Some(log) = timing_log.as_mut() {
            // Diagnostic-only sidecar I/O happens after the response flush.
            // Its samples are never used as final uninstrumented benchmarks.
            let row = serde_json::json!({"pid":std::process::id(),"timing":timing,"cache_stats":index.name_order_stats(),"parallel_state":query::benchmark_parallel_state(),"total":response["total"],"returned":response["returned"],"error":response["error"]});
            serde_json::to_writer(&mut *log, &row)?;
            log.write_all(b"\n")?;
            log.flush()?;
        }
        if response["quit"].as_bool() == Some(true) {
            break;
        }
    }
    Ok(())
}
#[cfg(not(windows))]
pub fn run(
    _data_dir: &Path,
    _pipe_name: &str,
    _ready_file: Option<&Path>,
    _workers: Option<usize>,
    _profile_log: Option<&Path>,
) -> Result<()> {
    bail!("基准IPC需要 Windows");
}

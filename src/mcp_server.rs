//! 本地 Streamable HTTP MCP 服务（仅绑定 127.0.0.1）。
//!
//! 该进程按需加载索引，空闲后释放，不改变托盘唤醒进程和搜索窗口的内存边界。
use anyhow::{Context, Result, anyhow, bail};
use quick_search::{
    config::{self, AppConfig},
    engine::Index,
    query::{self, SearchOptions, SortOrder},
};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const DEFAULT_PORT: u16 = 9317;
const ENDPOINT_FILE: &str = "mcp-endpoint.json";
const SETTINGS_KEYS: [&str; 16] = [
    "roots",
    "excluded",
    "include_hidden",
    "close_to_tray",
    "start_hidden",
    "watch_changes",
    "case_sensitive",
    "match_path",
    "regex",
    "chinese_phonetic",
    "default_sort",
    "ui_motion",
    "background_release_seconds",
    "tray_release_seconds",
    "theme_mode",
    "font_choice",
];

struct ServerState {
    data_dir: PathBuf,
    port: u16,
    started: Instant,
    index: Mutex<Option<Index>>,
    last_activity: Mutex<Instant>,
    idle_seconds: u64,
}

impl ServerState {
    fn touch(&self) {
        if let Ok(mut activity) = self.last_activity.lock() {
            *activity = Instant::now();
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }

    fn idle_for(&self) -> Duration {
        self.last_activity
            .lock()
            .map(|activity| activity.elapsed())
            .unwrap_or_default()
    }
}

pub fn run(data_dir: PathBuf, port: Option<String>, idle_seconds: Option<String>) -> Result<()> {
    std::fs::create_dir_all(&data_dir).context("无法创建 MCP 数据目录")?;
    let data_dir = std::fs::canonicalize(&data_dir).context("无法规范 MCP 数据目录")?;
    let requested = match port {
        Some(value) => value.parse::<u16>().context("MCP 端口必须是 0 至 65535 的整数")?,
        None => std::env::var("QUICKSEARCH_MCP_PORT")
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(DEFAULT_PORT),
    };
    let idle_seconds = match idle_seconds {
        Some(value) => value
            .parse::<u64>()
            .context("MCP 空闲回收秒数必须是非负整数")?,
        None => 120,
    };
    let listener = bind_listener(requested)?;
    let port = listener.local_addr()?.port();
    let state = Arc::new(ServerState {
        data_dir: data_dir.clone(),
        port,
        started: Instant::now(),
        index: Mutex::new(None),
        last_activity: Mutex::new(Instant::now()),
        idle_seconds,
    });
    let endpoint = json!({
        "schema": "quicksearch.mcp-endpoint.v1",
        "product": config::PRODUCT_NAME,
        "url": state.url(),
        "port": port,
        "pid": std::process::id(),
        "data_dir": data_dir,
        "version": env!("CARGO_PKG_VERSION"),
    });
    std::fs::write(
        data_dir.join(ENDPOINT_FILE),
        serde_json::to_vec_pretty(&endpoint)?,
    )
    .context("无法写入 MCP 端点发现文件")?;
    if idle_seconds != 0 {
        let watchdog = state.clone();
        std::thread::Builder::new()
            .name("极搜MCP空闲回收".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(5));
                    if watchdog.idle_for() >= Duration::from_secs(watchdog.idle_seconds)
                        && let Ok(mut index) = watchdog.index.lock()
                        && index.is_some()
                    {
                        *index = None;
                    }
                }
            })
            .context("无法启动 MCP 空闲回收线程")?;
    }
    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(stream) => stream,
            Err(error) => {
                eprintln!("极搜 MCP 接受连接失败：{error}");
                continue;
            }
        };
        let state = state.clone();
        std::thread::Builder::new()
            .name("极搜MCP请求".into())
            .spawn(move || {
                if let Err(error) = handle_connection(stream, state) {
                    eprintln!("极搜 MCP 请求失败：{error:#}");
                }
            })
            .ok();
    }
    Ok(())
}

fn bind_listener(requested: u16) -> Result<TcpListener> {
    if requested == 0 {
        return TcpListener::bind(("127.0.0.1", 0)).context("无法绑定 MCP 本地端口");
    }
    let mut last_error = None;
    for offset in 0..32u16 {
        let port = requested.saturating_add(offset);
        if port == 0 {
            break;
        }
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => return Ok(listener),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| std::io::Error::other("没有可用 MCP 端口")))
        .with_context(|| format!("无法绑定 MCP 本地端口 {requested} 起的 32 个端口"))
}

struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Result<Option<Request>> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut content_length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            break;
        }
        if header == "\r\n" || header == "\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(usize::MAX);
        }
    }
    ensure_body_limit(content_length)?;
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;
    Ok(Some(Request { method, path, body }))
}

fn ensure_body_limit(length: usize) -> Result<()> {
    bail_guard(length <= 4 * 1024 * 1024, "MCP 请求正文过大")
}

fn bail_guard(condition: bool, message: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        bail!("{message}")
    }
}

fn handle_connection(mut stream: TcpStream, state: Arc<ServerState>) -> Result<()> {
    let Some(request) = read_request(&mut stream)? else {
        return Ok(());
    };
    if request.method == "GET" && request.path == "/health" {
        let value = json!({"ok": true, "product": config::PRODUCT_NAME, "url": state.url()});
        return write_http(&mut stream, 200, "application/json", &serde_json::to_vec(&value)?);
    }
    if request.method == "GET" && request.path == "/mcp" {
        return write_http_limit(&mut stream, 405, "application/json");
    }
    if request.method != "POST" || request.path != "/mcp" {
        let value = json!({"error":{"code":-32601,"message":"未找到该 MCP 端点"}});
        return write_http(
            &mut stream,
            404,
            "application/json",
            &serde_json::to_vec(&value)?,
        );
    }
    let message: Value = match serde_json::from_slice(&request.body) {
        Ok(message) => message,
        Err(error) => {
            let value = json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {"code": -32700, "message": format!("JSON 解析失败：{error}")}
            });
            return write_http(&mut stream, 400, "application/json", &serde_json::to_vec(&value)?);
        }
    };
    if let Some(batch) = message.as_array() {
        if batch.is_empty() {
            let value = json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {"code": -32600, "message": "批量请求不能为空"}
            });
            return write_http(&mut stream, 400, "application/json", &serde_json::to_vec(&value)?);
        }
        let mut responses = Vec::new();
        for item in batch {
            if let Some(response) = handle_message(&state, item) {
                responses.push(response);
            }
        }
        if responses.is_empty() {
            return write_http(&mut stream, 202, "application/json", &[]);
        }
        return write_http(
            &mut stream,
            200,
            "application/json",
            &serde_json::to_vec(&responses)?,
        );
    }
    match handle_message(&state, &message) {
        Some(response) => write_http(
            &mut stream,
            200,
            "application/json",
            &serde_json::to_vec(&response)?,
        ),
        None => write_http(&mut stream, 202, "application/json", &[]),
    }
}

fn write_http_limit(stream: &mut TcpStream, status: u16, content_type: &str) -> Result<()> {
    let headers = format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: 0\r\nContent-Type: {content_type}\r\nConnection: close\r\nAllow: POST\r\n\r\n",
        status_text(status)
    );
    stream.write_all(headers.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn write_http(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) -> Result<()> {
    let headers = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        status_text(status),
        body.len()
    );
    stream.write_all(headers.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    Ok(())
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    }
}

fn handle_message(state: &ServerState, message: &Value) -> Option<Value> {
    let id = message.get("id").cloned();
    let method = match message.get("method").and_then(Value::as_str) {
        Some(method) => method,
        None => {
            return id.map(|id| {
                rpc_error(
                    Some(id),
                    -32600,
                    "请求缺少 method，或该消息不是合法 JSON-RPC 请求",
                )
            });
        }
    };
    // Initialized/cancelled/progress notifications have no response.
    let id = id?;
    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
    let result = match method {
        "initialize" => {
            let protocol = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2025-06-18");
            Ok(json!({
                "protocolVersion": protocol,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "极搜", "version": env!("CARGO_PKG_VERSION")},
                "instructions": "极搜本地文件搜索 MCP。使用 search_files 搜索已建立的索引；设置与窗口操作会真实作用于本机极搜。"
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tool_definitions()})),
        "resources/list" => Ok(json!({"resources": []})),
        "resources/templates/list" => Ok(json!({"resourceTemplates": []})),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            call_tool(state, name, &arguments)
        }
        _ => Err(anyhow!("未知的 MCP 方法：{method}")),
    };
    match result {
        Ok(result) => Some(json!({"jsonrpc": "2.0", "id": id, "result": result})),
        Err(error) => Some(rpc_error(Some(id), -32602, &format!("{error:#}"))),
    }
}

fn rpc_error(id: Option<Value>, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id.unwrap_or(Value::Null), "error": {"code": code, "message": message}})
}

fn call_tool(state: &ServerState, name: &str, arguments: &Value) -> Result<Value> {
    let result = match name {
        "search_files" => search_files(state, arguments),
        "get_status" => Ok(status(state)),
        "get_settings" => settings(state),
        "update_settings" => update_settings(state, arguments),
        "show_window" => control(state, "--show", "已请求显示极搜窗口"),
        "open_settings" => control(state, "--settings", "已请求打开极搜设置"),
        "hide_to_tray" => control(state, "--hide", "已请求隐藏到托盘"),
        "exit_app" => control(state, "--quit", "已请求退出极搜"),
        "" => Err(anyhow!("tools/call 缺少 name")),
        _ => Err(anyhow!("未知的极搜 MCP 工具：{name}")),
    };
    match result {
        Ok(value) => {
            state.touch();
            Ok(json!({
                "content": [{"type": "text", "text": serde_json::to_string_pretty(&value)?}],
                "structuredContent": value,
                "isError": false
            }))
        }
        Err(error) => Ok(json!({
            "content": [{"type": "text", "text": format!("极搜 MCP 调用失败：{error:#}")}],
            "isError": true
        })),
    }
}

fn search_files(state: &ServerState, arguments: &Value) -> Result<Value> {
    let text = arguments
        .get("query")
        .and_then(Value::as_str)
        .context("search_files 缺少 query 参数")?;
    let limit = arguments
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 200) as usize;
    let flag = |name: &str| arguments.get(name).and_then(Value::as_bool).unwrap_or(false);
    let sort = match arguments.get("sort").and_then(Value::as_str) {
        None | Some("name") => SortOrder::Name,
        Some("preferred") => SortOrder::Preferred,
        Some("path") => SortOrder::Path,
        Some("size") => SortOrder::Size,
        Some("modified") => SortOrder::Modified,
        Some(other) => bail!("sort 只支持 name、preferred、path、size 或 modified，收到：{other}"),
    };
    let options = SearchOptions {
        case_sensitive: flag("case_sensitive"),
        match_path: flag("match_path"),
        regex: flag("regex"),
        phonetic: flag("phonetic"),
        files_only: flag("files_only"),
        folders_only: flag("folders_only"),
        sort,
    };
    let mut guard = state.index.lock().map_err(|_| anyhow!("索引锁不可用"))?;
    if guard.is_none() {
        let path = state.data_dir.join("index.db");
        if !path.is_file() {
            bail!("尚未建立极搜索引，请先启动极搜并完成索引");
        }
        *guard = Some(Index::load(&path).context("无法加载极搜索引")?);
    }
    let index = guard.as_ref().context("极搜索引未加载")?;
    let result = query::search(index, text, &options, limit).context("搜索失败")?;
    let paths: Vec<String> = result
        .ids
        .iter()
        .filter_map(|&id| index.full_path(id as usize).to_str().map(str::to_owned))
        .collect();
    Ok(json!({
        "query": text,
        "total": result.total,
        "returned": paths.len(),
        "limit": limit,
        "elapsed_ms": result.elapsed_ms,
        "phonetic": options.phonetic,
        "paths": paths
    }))
}

fn status(state: &ServerState) -> Value {
    let index_path = state.data_dir.join("index.db");
    let index_metadata = std::fs::metadata(&index_path).ok();
    let (loaded, entries, stats) = {
        let guard = state.index.lock().ok();
        let loaded = guard.as_ref().is_some_and(|value| value.is_some());
        let entries = guard
            .as_ref()
            .and_then(|value| value.as_ref())
            .map(|index| index.entries().len());
        let stats = guard
            .as_ref()
            .and_then(|value| value.as_ref())
            .map(|index| index.stats.clone());
        (loaded, entries, stats)
    };
    let host_window = crate::supervisor::find_host_window(&state.data_dir);
    let visible = visible_windows();
    let runtime = std::fs::read(state.data_dir.join("preview-runtime.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "product": config::PRODUCT_NAME,
        "data_dir": state.data_dir,
        "mcp": {"url": state.url(), "port": state.port, "pid": std::process::id(), "uptime_seconds": state.started.elapsed().as_secs()},
        "host_running": host_window.is_some(),
        "host_window": host_window,
        "runtime": runtime,
        "window_visible": visible.iter().any(|(_, title)| !title.is_empty()),
        "visible_windows": visible.iter().map(|(hwnd, title)| json!({"hwnd": hwnd, "title": title})).collect::<Vec<_>>(),
        "index": {
            "path": index_path,
            "present": index_metadata.is_some(),
            "bytes": index_metadata.as_ref().map(std::fs::Metadata::len),
            "loaded": loaded,
            "entries": entries,
            "stats": stats,
        },
        "idle_release_seconds": state.idle_seconds
    })
}

fn settings(state: &ServerState) -> Result<Value> {
    let config = AppConfig::load(&state.data_dir)?;
    Ok(json!({
        "config": config,
        "autostart": config::autostart_enabled(),
        "settings_path": state.data_dir.join("settings.json"),
        "data_dir": state.data_dir,
        "restart_required": false
    }))
}

fn update_settings(state: &ServerState, arguments: &Value) -> Result<Value> {
    let object = arguments
        .as_object()
        .context("update_settings 参数必须是对象")?;
    let mut value = serde_json::to_value(AppConfig::load(&state.data_dir)?)?;
    let mut autostart = None;
    for (key, item) in object {
        if key == "autostart" {
            autostart = Some(
                item.as_bool()
                    .context("autostart 必须是布尔值")?,
            );
            continue;
        }
        if !SETTINGS_KEYS.contains(&key.as_str()) {
            bail!("不支持的极搜设置项：{key}");
        }
        let object = value.as_object_mut().context("设置序列化结果不是对象")?;
        object.insert(key.clone(), item.clone());
    }
    let next: AppConfig = serde_json::from_value(value).context("设置值格式无效")?;
    next.save(&state.data_dir).context("无法保存极搜设置")?;
    if let Some(enabled) = autostart {
        config::write_autostart(enabled).context("无法更新开机自启动快捷方式")?;
    }
    let host_running = crate::supervisor::find_host_window(&state.data_dir).is_some();
    if host_running {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("--data-dir")
            .arg(&state.data_dir)
            .arg("--reload");
        command.spawn().context("无法通知运行中的极搜重新读取设置")?;
    }
    Ok(json!({
        "updated": true,
        "config": next,
        "autostart": config::autostart_enabled(),
        "host_running": host_running,
        "host_reload_requested": host_running
    }))
}

fn control(state: &ServerState, flag: &str, message: &str) -> Result<Value> {
    let mut command = Command::new(std::env::current_exe()?);
    command.arg("--data-dir").arg(&state.data_dir).arg(flag);
    command.spawn().context("无法启动极搜控制请求")?;
    if flag == "--quit" {
        // Normal exit persists the index and may take several seconds.
        for _ in 0..60 {
            if crate::supervisor::find_host_window(&state.data_dir).is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    } else {
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(json!({
        "message": message,
        "requested": true,
        "host_running": crate::supervisor::find_host_window(&state.data_dir).is_some()
    }))
}

fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "search_files",
            "description": "在极搜索引中搜索文件名或路径，返回匹配的完整路径与总数。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "搜索表达式，例如 report、path:documents、report | invoice。"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200, "default": 50, "description": "最多返回多少条路径。"},
                    "phonetic": {"type": "boolean", "description": "是否启用中文拼音近似匹配。"},
                    "case_sensitive": {"type": "boolean", "description": "是否区分大小写。"},
                    "match_path": {"type": "boolean", "description": "默认搜索范围是否包含目录路径。"},
                    "regex": {"type": "boolean", "description": "是否把普通搜索词按正则表达式解释。"},
                    "files_only": {"type": "boolean", "description": "是否只返回文件。"},
                    "folders_only": {"type": "boolean", "description": "是否只返回文件夹。"},
                    "sort": {"type": "string", "enum": ["name", "preferred", "path", "size", "modified"], "description": "排序方式。"}
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_status",
            "description": "查询极搜运行状态、MCP 地址、索引文件与内存中索引状态、窗口可见性。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }),
        json!({
            "name": "get_settings",
            "description": "读取极搜当前持久化设置与登录时启动状态。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }),
        json!({
            "name": "update_settings",
            "description": "更新极搜设置并保存；若极搜正在运行，会通知界面重新读取配置。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "roots": {"type": "array", "items": {"type": "string"}, "description": "索引根目录。"},
                    "excluded": {"type": "array", "items": {"type": "string"}, "description": "排除目录。"},
                    "include_hidden": {"type": "boolean"},
                    "close_to_tray": {"type": "boolean"},
                    "start_hidden": {"type": "boolean"},
                    "watch_changes": {"type": "boolean"},
                    "case_sensitive": {"type": "boolean"},
                    "match_path": {"type": "boolean"},
                    "regex": {"type": "boolean"},
                    "chinese_phonetic": {"type": "boolean"},
                    "default_sort": {"type": "string", "enum": ["priority", "natural"]},
                    "ui_motion": {"type": "boolean"},
                    "background_release_seconds": {"type": "integer", "minimum": 1, "maximum": 3600},
                    "tray_release_seconds": {"type": "integer", "minimum": 1, "maximum": 3600},
                    "autostart": {"type": "boolean", "description": "是否通过启动文件夹快捷方式启用登录时启动。"}
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "show_window",
            "description": "显示极搜搜索窗口；如果极搜尚未运行则启动它。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }),
        json!({
            "name": "open_settings",
            "description": "打开极搜设置窗口。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }),
        json!({
            "name": "hide_to_tray",
            "description": "把极搜搜索窗口隐藏到系统托盘。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }),
        json!({
            "name": "exit_app",
            "description": "安全退出极搜及其搜索进程。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }),
    ]
}

#[cfg(windows)]
fn visible_windows() -> Vec<(isize, String)> {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowTextW, IsWindowVisible,
    };
    struct Collector(Vec<(isize, String)>);
    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> i32 {
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        let length = unsafe { GetWindowTextLengthW(hwnd) };
        if length <= 0 {
            return 1;
        }
        let mut buffer = vec![0u16; length as usize + 1];
        let copied = unsafe { GetWindowTextW(hwnd, buffer.as_mut_ptr(), length + 1) };
        if copied <= 0 {
            return 1;
        }
        let title = String::from_utf16_lossy(&buffer[..copied as usize]);
        if title.contains(config::PRODUCT_NAME) {
            let collector = unsafe { &mut *(lparam as *mut Collector) };
            collector.0.push((hwnd as isize, title));
        }
        1
    }
    let mut collector = Collector(Vec::new());
    unsafe {
        EnumWindows(Some(collect), &mut collector as *mut _ as LPARAM);
    }
    collector.0
}

#[cfg(not(windows))]
fn visible_windows() -> Vec<(isize, String)> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_limit_and_tool_schema_are_stable() {
        assert!(ensure_body_limit(1024).is_ok());
        assert!(ensure_body_limit(5 * 1024 * 1024).is_err());
        let tools = tool_definitions();
        assert!(tools.iter().any(|tool| tool["name"] == "search_files"));
        assert!(tools.iter().any(|tool| tool["name"] == "get_settings"));
        assert!(tools.iter().any(|tool| tool["name"] == "exit_app"));
    }
}

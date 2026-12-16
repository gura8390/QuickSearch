//! End-to-end MCP checks against a real QuickSearch child process and a real
//! temporary on-disk index.
use quick_search::engine::{self, ScanOptions};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpStream,
    path::Path,
    process::{Child, Command},
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn post(url: &str, message: &Value) -> Value {
    let authority = url
        .trim_start_matches("http://")
        .split('/')
        .next()
        .expect("URL 缺少地址");
    let mut stream = TcpStream::connect(authority).expect("无法连接 MCP 服务");
    stream.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let body = serde_json::to_vec(message).unwrap();
    write!(
        stream,
        "POST /mcp HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    stream.write_all(&body).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (_, body) = response
        .split_once("\r\n\r\n")
        .expect("MCP 响应缺少正文分隔符");
    serde_json::from_str(body).expect("MCP 响应不是 JSON")
}

fn rpc(url: &str, method: &str, params: Value, id: u64) -> Value {
    post(
        url,
        &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    )
}

fn tool(url: &str, name: &str, arguments: Value) -> Value {
    rpc(
        url,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
        10,
    )
}

fn endpoint(data_dir: &Path) -> Value {
    let path = data_dir.join("mcp-endpoint.json");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(value) = serde_json::from_slice(&bytes)
        {
            return value;
        }
        assert!(Instant::now() < deadline, "MCP 端点文件未出现");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn mcp_discovers_tools_searches_and_persists_settings() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let data = temp.path().join("data");
    std::fs::create_dir_all(root.join("项目")).unwrap();
    std::fs::write(root.join("报告-report.txt"), b"hello").unwrap();
    std::fs::write(root.join("项目").join("report-2026.txt"), b"hello").unwrap();
    let options = ScanOptions {
        roots: vec![root.clone()],
        excluded: Vec::new(),
        include_hidden: true,
    };
    let index = engine::build(&options, &AtomicBool::new(false), &|_| {}).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    index.save(&data.join("index.db")).unwrap();

    let server = Command::new(env!("CARGO_BIN_EXE_QuickSearch"))
        .arg("--data-dir")
        .arg(&data)
        .args(["--mcp", "--mcp-port", "0", "--mcp-idle-seconds", "0"])
        .spawn()
        .unwrap();
    let _guard = Server(server);
    let endpoint = endpoint(&data);
    let url = endpoint["url"].as_str().unwrap();

    let init = rpc(
        url,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}),
        1,
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "极搜");
    let tools = rpc(url, "tools/list", json!({}), 2);
    let names: Vec<_> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for expected in [
        "search_files",
        "get_status",
        "get_settings",
        "update_settings",
        "show_window",
        "open_settings",
        "hide_to_tray",
        "exit_app",
    ] {
        assert!(names.contains(&expected), "缺少 MCP 工具 {expected}");
    }

    let found = tool(url, "search_files", json!({"query": "report", "limit": 10}));
    assert_eq!(found["result"]["isError"], false);
    let payload = &found["result"]["structuredContent"];
    let paths = payload["paths"].as_array().unwrap();
    assert_eq!(paths.len(), 2);
    assert!(paths.iter().any(|path| path.as_str().unwrap().ends_with("报告-report.txt")));
    assert!(payload["total"].as_u64().unwrap() >= 2);

    let status = tool(url, "get_status", json!({}));
    assert_eq!(status["result"]["isError"], false);
    assert!(status["result"]["structuredContent"]["index"]["loaded"].as_bool().unwrap());
    assert!(status["result"]["structuredContent"]["index"]["entries"].as_u64().unwrap() >= 2);

    let updated = tool(
        url,
        "update_settings",
        json!({"background_release_seconds": 45, "close_to_tray": false}),
    );
    assert_eq!(updated["result"]["isError"], false, "{updated}");
    let settings = tool(url, "get_settings", json!({}));
    assert_eq!(settings["result"]["structuredContent"]["config"]["background_release_seconds"], 45);
    assert_eq!(settings["result"]["structuredContent"]["config"]["close_to_tray"], false);

    let invalid = tool(url, "update_settings", json!({"not_a_setting": true}));
    assert_eq!(invalid["result"]["isError"], true);
    let text = invalid["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("不支持的极搜设置项"));

    let exited = tool(url, "exit_app", json!({}));
    assert_eq!(exited["result"]["isError"], false);
}

# 极搜 MCP 接入说明

极搜提供一个独立的本地 **Streamable HTTP MCP 服务**，仅监听 `127.0.0.1`，用于搜索索引、读取/修改设置以及控制运行中的极搜窗口。MCP 服务是单独进程，不修改托盘唤醒进程和搜索窗口的内存边界，默认空闲 120 秒后释放内存中的索引。

## 启动

```powershell
& 'C:\Users\哈老四\AppData\Local\Programs\极搜\1.14-p5\极搜.exe' --mcp
```

可选参数：

- `--data-dir <目录>`：与极搜主程序使用同一数据目录；不传时使用 `%LOCALAPPDATA%\QuickSearch`。
- `--mcp-port <端口>`：默认从 `9317` 开始尝试连续 32 个本地端口；传 `0` 使用系统分配的随机空闲端口。
- `--mcp-idle-seconds <秒>`：空闲释放索引的等待时间，默认 `120`；传 `0` 时不自动释放。

启动后，数据目录下会生成 `mcp-endpoint.json`，记录实际地址、端口、PID 和版本。可使用 PowerShell 读取：

```powershell
$endpoint = Get-Content "$env:LOCALAPPDATA\QuickSearch\mcp-endpoint.json" -Raw | ConvertFrom-Json
$endpoint.url
```

服务只接受 `/mcp` 的 JSON-RPC `POST` 请求；健康检查地址为 `GET /health`。当前实现为无状态 Streamable HTTP，响应使用 `application/json`，不支持 `GET /mcp` 的 SSE 长连接。

## MCP 客户端配置示例

```json
{
  "mcpServers": {
    "quicksearch": {
      "type": "http",
      "url": "http://127.0.0.1:9317/mcp"
    }
  }
}
```

如果端口被占用，以 `mcp-endpoint.json` 中的实际 `url` 为准。

## 工具

- `search_files`：搜索索引并返回完整路径、命中总数、返回数量与耗时。参数：`query`（必填）、`limit`（1–200）、`phonetic`、`case_sensitive`、`match_path`、`regex`、`files_only`、`folders_only`、`sort`（`name`、`preferred`、`path`、`size`、`modified`）。
- `get_status`：返回 MCP 地址、版本、数据目录、宿主窗口是否运行、窗口可见性、索引文件与内存中索引状态、宿主运行阶段。
- `get_settings`：读取 `settings.json` 的真实配置及启动文件夹快捷方式状态。
- `update_settings`：更新上述配置项并保存；支持 `autostart` 布尔值，通过启动文件夹 `.lnk` 启用/停用登录时启动。极搜正在运行时，会通知宿主重新读取配置。
- `show_window`：显示搜索窗口；极搜尚未运行时启动它。
- `open_settings`：打开设置窗口。
- `hide_to_tray`：把搜索窗口隐藏到系统托盘。
- `exit_app`：安全退出极搜及搜索进程，返回前等待宿主窗口关闭（最多约 6 秒）。

设置项：`roots`、`excluded`、`include_hidden`、`close_to_tray`、`start_hidden`、`watch_changes`、`case_sensitive`、`match_path`、`regex`、`chinese_phonetic`、`default_sort`、`ui_motion`、`background_release_seconds`、`tray_release_seconds`、`autostart`。

## 调用示例

```powershell
$url = (Get-Content "$env:LOCALAPPDATA\QuickSearch\mcp-endpoint.json" -Raw | ConvertFrom-Json).url
$body = @{
  jsonrpc = '2.0'; id = 1; method = 'tools/call'
  params = @{ name = 'search_files'; arguments = @{ query = 'report'; limit = 5 } }
} | ConvertTo-Json -Depth 8
Invoke-RestMethod -Uri $url -Method Post -ContentType 'application/json' -Body $body
```

## 行为与限制

- 搜索读取与主程序相同的 `index.db`；尚未建立索引时，`search_files` 返回明确中文错误。
- `update_settings` 修改索引范围、排除目录、隐藏文件或监测开关时，运行中的宿主会重建恢复边界；其余设置由宿主重新读取。
- 首次搜索按需加载索引，加载耗时由索引大小决定；之后保持到空闲回收。MCP 进程本身不创建托盘图标，也不应重复启动多个实例使用同一数据目录。
- 隐藏/显示窗口、打开设置和退出需要极搜宿主正在运行，或由控制请求自动启动宿主；没有可视化界面的自动化环境应使用隔离数据目录。

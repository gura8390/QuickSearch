# 原始实测结果（1.14.0-p5）

本目录保存 README 与 `BENCHMARK.md` 中 1.14.0-p5 数据的原始 JSON。测试使用同一份隔离的 2,790,195 条索引（文件 2,416,873、文件夹 373,283）；不会修改用户本机的 `%LOCALAPPDATA%\QuickSearch` 数据。

- `p5-query-v2-1.json`、`p5-query-v2-2.json`、`p5-query-v2-3.json`：`WWSSIDX2`（130,715,411 B）三次查询基准，取中位数。
- `p5-query-v1-1.json`、`p5-query-v1-2.json`：`WWSSIDX1`（164,198,039 B）两次对照查询基准。
- `p5-mcp.json`：MCP 服务 20 轮 × 9 条查询、首次加载和空闲回收数据。

复现命令：

```powershell
python .\scripts\benchmark-query-memory.py `
  --exe .\.build\release\QuickSearch.exe `
  --data-dir <隔离索引目录> --rounds 20 `
  --out benchmarks\p5-query-v2-1.json

python .\scripts\benchmark-mcp.py `
  --exe .\.build\release\QuickSearch.exe `
  --data-dir <隔离索引目录> --rounds 20 --limit 100 --idle-seconds 1 `
  --out benchmarks\p5-mcp.json
```

查询基准脚本使用独立基准管道进程，每轮会预热 2 轮；MCP 基准每次搜索建立一条本地 HTTP 请求。两者的 QPS 口径不同，不能直接互换比较。

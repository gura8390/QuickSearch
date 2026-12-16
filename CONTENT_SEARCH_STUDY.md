# 内容搜索验证报告与决策

## 结论

**决定（2026-12-17）：不做内容搜索，不把研究分支合入 `main`，也不建立独立内容索引。**

已实现一个**按需读取文件内容**的 `content:` 查询功能，并完成真实 279 万条索引的性能验证。它**不建立、不加载独立的全文索引**，因此普通文件名搜索、加载内存、磁盘占用和 MCP 空闲内存没有可测回退；但内容查询本身明显慢于普通查询，且在大索引上需要同时提供文件名/路径关键词。用户评估后决定不纳入产品主线。

研究代码保留在 `content-search-study` 分支，仅供以后回溯；`main` 和本地安装版 p5 不包含内容搜索功能。

## 功能实现

- 查询语法支持 `content:关键词`、`内容:关键词`、`正文:关键词`，按当前搜索选项处理大小写；支持普通通配符（`*`、`?`）。
- 内容条件可与其他条件组合，例如 `report content:预算`、`path:QuickSearch content:README`、`ext:txt report content:alpha`。
- 只读取索引条目对应的真实文件；跳过目录、缺失文件、空文件和大于 2 MiB 的文件。
- 支持 UTF-8（可带 BOM）、UTF-16 LE/BE BOM 文本；无效 UTF-8/UTF-16 或二进制内容按不匹配处理。
- 非内容条件优先求值，内容文件读取只在文件名/路径等条件命中后发生。
- **大型索引（>100,000 条）的限制**：`content:` 必须与至少 3 个字符的文件名/路径关键词同时使用。`content:x`、`ext:txt content:x` 这类广域内容扫描会返回中文错误，而不是长时间占用磁盘/CPU。该限制是为了避免按需扫描 279 万文件；如果以后需要真正的全文检索，应实现独立内容索引，而不是放宽此限制。
- 入口自动覆盖 CLI `--query`、MCP `search_files` 和 GUI 搜索框（查询解析器共用）。

## 测试

- 新增 `tests/content_search.rs`：UTF-8、UTF-16、文件名组合、大小写、中文 `内容:` 语法、缺失文件和目录跳过。
- 原有查询/索引/MCP 测试继续通过；`clippy --all-targets -D warnings` 零警告。
- 手动验证：279 万条索引上 `ext:txt content:QuickSearch`（保护阈值启用前曾耗时约 156.8 秒）现在会在约 0.44 秒内以中文范围错误返回；保护阈值生效。

## 性能数据

环境与 p5 相同：Windows 11、i9-14900HX、15.7 GiB 内存、2,790,195 条隔离索引（`WWSSIDX2`，130,715,411 B）。查询以独立基准进程加载一次索引后测量，`limit=100`。

### 普通查询：内容分支 vs p5

同一组 9 条查询、20 轮、预热 2 轮；内容分支 2 次结果如下：

| 指标 | 内容分支（2 次） | p5（3 次中位数） |
| --- | ---: | ---: |
| 加载耗时 | 332.1 ms | 366.5 ms |
| 加载后 Working Set | 135.3 MiB | 135.3 MiB |
| 查询后 Working Set | 148.4 MiB | 148.2 MiB |
| 查询后 Private Bytes | 140.9 MiB | 140.8 MiB |
| 198 次查询 CPU 时间 | 14.72 s | 16.45 s |
| QPS | 62.3 | 58.6 |

普通查询在内存上没有增加；CPU/QPS 的差异在本机运行波动范围内，未观察到功能带来的性能回退。内容分支的来源是 `benchmarks/content-study-normal-1.json`、`content-study-normal-2.json`。

### 内容查询（5 轮，每次查询前索引已加载）

| 查询 | 命中总数 | P50 | P95 |
| --- | ---: | ---: | ---: |
| `report content:Windows` | 556 | 69.3 ms | 76.8 ms |
| `report content:assembly` | 36 | 60.4 ms | 89.5 ms |
| `path:QuickSearch content:README` | 117 | 637.3 ms | 678.6 ms |

15 次内容查询的查询阶段 CPU 时间约 10.23 s，QPS 4.6；普通查询 QPS 约 58–64。内容查询延迟约为普通查询的 10–20 倍，路径条件较宽时达到约 0.64 秒；结果仍是按需读取实际文件，不代表全文索引查询性能。原始数据：`benchmarks/content-study-content.json`。

### 单次 CLI 查询（包含索引加载，供参考）

- `report content:Windows`：1.56 s，命中 556。
- `report content:assembly`：0.64 s，命中 36。
- `path:QuickSearch content:README`：1.75 s，命中 117。
- `ext:txt content:QuickSearch`：保护阈值启用后约 0.44 s 返回中文范围错误；启用前实测约 156.8 s、命中 163。

## 决策与后续

1. **不纳入按需内容搜索**：普通搜索虽无回退，但内容查询 P50 达到 60–637 ms，广域扫描曾达到约 157 秒，不能作为稳定产品能力。
2. **不投入独立全文索引**：需要额外磁盘、后台构建 CPU、文档提取与内容索引进程内存，当前不以内容搜索作为产品方向。
3. 若以后重新评估，应有单独的容量/性能预算，并优先参考 WinShun 的独立倒排、段文件和 USN 增量设计；不要放宽现有按需扫描的限制来充当全文索引。

## 复现

```powershell
python .\scripts\benchmark-query-memory.py `
  --exe .\.build\release\QuickSearch.exe `
  --data-dir <隔离的 V2 索引目录> --rounds 20 `
  --out benchmarks\content-study-normal-1.json

python .\scripts\benchmark-query-memory.py `
  --exe .\.build\release\QuickSearch.exe `
  --data-dir <隔离的 V2 索引目录> --rounds 5 --limit 100 `
  --queries 'report content:Windows' 'report content:assembly' 'path:QuickSearch content:README' `
  --out benchmarks\content-study-content.json
```

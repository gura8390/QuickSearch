# 极搜 1.15.0-p1 性能与竞品对比报告

> 调研日期：2026-12-17
> 对象：QuickSearch 1.15.0-p1（本地 `main`）、Arke v0.13.2、WinShun 0.97.0、Everything（官方 FAQ / Arke 同机测试口径）
> 1.15.0 合入预览版界面布局与视觉调整，1.15.0-p1 修复详情面板重绘覆盖操作按钮的问题；引擎、索引和性能数据与 1.14.0-p7 相同（下文实测使用 p6/p7 引擎基线）。
> 说明：极搜数据为本机隔离索引实测；竞品数据来自其公开 README、文档和 FAQ。**除特别注明外，不是同一台机器、同一批文件、同一进程范围，不能把绝对值直接当成同机倍数。**

## 1. 先给结论

极搜在 p6 加载优化之后，核心性能的位置已经变化：

- **内存**：查询后 Working Set 148.5 MiB / 279 万条，约 **53.2 MiB/百万条**。这已经进入 WinShun 公开的“300 万文件整程序搜索时 150–230 MB”的下沿区间（按公开口径约 50–77 MB/百万条），但仍高于 Arke 的约 130 MB/400 万条（约 32.5 MB/百万条）。相比 Everything 官方 FAQ 的约 100 MB/百万条，极搜现在更低。
- **磁盘**：130.7 MB / 279 万条，约 **46.8 MB/百万条**；与 Everything 官方约 45 MB/百万条接近，明显好于旧版 58.8 MB/百万条口径。
- **加载/唤醒**：完整加载 206.9 ms，加载峰值 136.3 MiB；托盘中常驻宿主仅 15.4 MiB Working Set、3.6 MiB Private。优于 Arke/Everything 常驻数百 MB 的模式。
- **查询延迟**：极搜是本报告中唯一给出完整 P50/P95 数据的项目。普通查询 P50 约 3–34 ms，9 条查询混合 QPS 68.0；但竞品没有同口径公开 P50/P95，不能仅据厂商“毫秒级”判断胜负。
- **内容搜索**：极搜已明确不做；Everything 官方 FAQ 也说明内容不索引、内容搜索慢；WinShun 则用独立倒排内容索引换速度。
- **仍然落后之处**：Arke 的每百万条活跃内存仍更低；WinShun 的功能面（全文、启动器、插件、剪贴板、MCP/CLI、对话框集成等）明显更宽；极搜的端到端 UI 延迟和内容索引能力没有同口径数据。

一句话：**“极搜内存比竞品大很多”已经不再准确；当前是中等偏上，活跃内存接近 WinShun、低于 Everything，但高于 Arke；空闲/托盘占用是明确优势，产品能力和生态仍是主要差距。**

## 2. 极搜 p6 本机实测

环境：Windows 11 家庭版 10.0.26300，Intel Core i9-14900HX（24 核 32 线程），15.7 GiB 内存。索引为隔离的 2,790,195 条（文件 2,416,873，文件夹 373,283），`WWSSIDX2` 文件 130,715,411 B。

### 2.1 查询引擎

`scripts/benchmark-query-memory.py`：20 轮 × 9 条查询，`limit=100`，预热 2 轮；p6 三次中位数（查询延迟沿用 p5 基线，内存、加载与峰值取 p6）。 

| 指标 | p6 | 旧 V1 对照（两次中位数） |
| --- | ---: | ---: |
| 索引磁盘 | **124.7 MiB（130.7 MB）** | 156.6 MiB（164.2 MB） |
| 加载耗时 | **206.9 ms** | 414.4 ms |
| 加载后 Working Set | 135.4 MiB | 135.2 MiB |
| 加载后 Private Bytes | 128.3 MiB | 128.1 MiB |
| 查询后 Working Set | **148.5 MiB** | 148.3 MiB |
| 查询后 Private Bytes | 140.8 MiB | 140.5 MiB |
| 加载峰值 Working Set | **136.3 MiB** | 295.8 MiB |
| 查询后线程数 | 13 | 13 |
| 198 次查询 CPU 时间 | 14.47 s | 17.83 s |
| 查询 QPS | 68.0 | 55.8 |

V1 对照沿用 p5 基线，未用 p6 的新加载路径重测；它仅用于说明紧凑格式的磁盘/加载差异。

代表性查询（V2，P50 / P95，ms）：

| 查询 | 命中数 | P50 / P95 |
| --- | ---: | ---: |
| `report` | 2,599 | 4.81 / 7.99 |
| `测试报告` | 7 | 6.57 / 11.40 |
| `path:documents` | 7,164 | 33.57 / 54.25 |
| `a` | 1,747,268 | 14.76 / 23.19 |
| 无结果长串 | 0 | 3.15 / 5.84 |

完整九条查询数据见 [README.md](README.md) 与 [BENCHMARK.md](BENCHMARK.md)。

### 2.2 MCP 与托盘宿主

- MCP 独立进程：未加载索引 9.5 MiB WS / 1.8 MiB Private；首次搜索加载后 147.2 MiB / 139.6 MiB；180 次搜索后 148.4 MiB / 140.5 MiB；空闲回收后 12.5 MiB / 3.5 MiB。
- MCP 首次搜索 385.4 ms（含加载），之后 HTTP 端到端 QPS 34.8（包含本地 HTTP、JSON 和路径序列化，不能与引擎 QPS 直接比较）。
- 本地安装版 `--tray` 宿主：15.4 MiB WS、3.6 MiB Private、7 线程；索引不在托盘进程中加载。

### 2.3 换算到每百万条

| 项目 | 总量 | 每百万条 |
| --- | ---: | ---: |
| 索引磁盘 | 124.7 MiB | **44.7 MiB/百万条（46.8 MB/百万条）** |
| 加载后 Working Set | 135.3 MiB | 48.5 MiB/百万条 |
| 查询后 Working Set | 148.5 MiB | **53.2 MiB/百万条** |
| 查询后 Private Bytes | 140.8 MiB | 50.5 MiB/百万条 |

## 3. 竞品公开数据

### 3.1 Arke v0.13.2（2026-12-15）

Arke 当前 README 的性能表写明：

- 4,000,000 文件从零建立全盘索引约 **10 秒**，完成后约 **130 MB 内存**。
- 其同机对照：Everything 1.4.1 建立 4M 索引约 **21 秒**、约 **400 MB 内存**。
- 文件管理器场景：打开 10 万文件夹约 0.7 秒；其架构强调列式存储、去重名池、mmap 和两阶段搜索。
- Arke 也列出文件内容搜索功能，但没有公开可比的全文索引内存/延迟数据。

来源：[Arke README](https://github.com/Koimsurai/Arke#performance)、[Arke 基准口径](https://github.com/Koimsurai/Arke/blob/main/docs/benchmarks.md)。

### 3.2 WinShun 0.97.0

WinShun README 的公开口径：

- 文件索引约 **30 MB/百万文件**。
- 300 万文件时，搜索期间整个程序约 **150–230 MB**；关闭搜索框约 20 秒后释放无用内存，降到“几十 MB”。
- 三百万文件“几秒建好”，搜索“毫秒”。这是厂商概述，没有公开 P50/P95、具体数据集或同机脚本。
- 内容搜索是独立可选的倒排索引，支持 CJK 单/双字和 ASCII 3-gram、段文件合并、USN 增量和受限进程文档提取；因此内容检索速度不再依赖逐文件实时读取，但需要额外磁盘、构建 CPU 和内容索引内存。

来源：[WinShun README](https://github.com/LingCore/WinShun)、[WinShun 索引与搜索架构](https://github.com/LingCore/WinShun/blob/main/docs/architecture/indexing-and-search.md)。

### 3.3 Everything

Everything 官方 FAQ 当前口径：

- 只索引文件名；1,000,000 文件约 **100 MB 内存、45 MB 磁盘**；250,000 文件约 35 MB 内存、14 MB 磁盘。
- 1,000,000 文件首次索引约 1 分钟。
- 内容搜索（`content:`）**不建立索引**，官方明确说明内容搜索慢。
- 使用 NTFS USN Journal 跟随变化；常驻运行。

来源：[Everything FAQ](https://www.voidtools.com/faq/)。

### 3.4 其他对象

Lertaro、omni-search 的公开资料没有给出与本报告同口径的索引内存、磁盘、建库或搜索延迟数字；本报告不把它们列入量化结论。此前调研记录见 [COMPETITORS.md](COMPETITORS.md)。

## 4. 归一化对比

> 下表把不同规模的公开数据折算到“每百万条”。折算只用于看量级，不是同机测试结果。极搜是搜索进程基准值；WinShun 是整程序公开值；Arke 是索引完成后的内存值。

| 维度 | 极搜 p6 | Arke v0.13.2 | WinShun 0.97.0 | Everything（FAQ / Arke 口径） |
| --- | ---: | ---: | ---: | ---: |
| 数据规模 | 2.79M | 4M | 3M | 1M / 4M |
| 活跃内存（总量） | 148.5 MiB（查询后） | 约 130 MB | 150–230 MB（搜索时） | 约 100 MB / 约 400 MB |
| 活跃内存（每百万） | **约 53 MiB/M** | 约 32.5 MB/M | 约 50–77 MB/M | 约 100 MB/M |
| 索引磁盘 | 124.7 MiB / 2.79M（约 44.7 MiB/M） | 未公开可比的磁盘数字 | 未公开可比的磁盘数字 | 约 45 MB/M |
| 从零建库 | 本机历史日志 5.42 s / 2.79M（约 1.94 s/M，p5 未重测） | 约 10 s / 4M（约 2.5 s/M） | README 称“三百万几秒” | Arke 同机 21 s / 4M；FAQ 1M 约 1 分钟 |
| 完整加载/重开 | 206.9 ms | README 称“几百毫秒”量级 | 未公开同口径加载时间 | 常驻进程 |
| 查询延迟 | P50 3.15–33.57 ms（9 条查询，P95 最高 54.25 ms） | 未公开 P50/P95 | 厂商称“毫秒”，未公开 P50/P95 | 未公开 P50/P95 |
| 空闲/托盘 | 15.4 MiB WS / 3.6 MiB Private（宿主） | 常驻约 130 MB | 关闭约 20 秒后“几十 MB” | 常驻约 400 MB（4M） |
| 内容搜索 | 不做 | README 有内容搜索功能，未公开性能 | 独立倒排内容索引，可选 | 不索引，按需读文件，官方称慢 |

## 5. 分项解读

### 5.1 内存：从“明显落后”变为“中等偏上”

旧版 1.14.0-p1 的 160.19 MiB / 263 万条约 60.8 MiB/百万条，确实明显高于 Arke。p5 通过 20 B `Entry`、32 位 gram 表和紧凑磁盘格式，把查询后内存压到约 53 MiB/百万条；p6 加载峰值进一步降到 136.3 MiB。按公开折算：

- 比 Everything 官方约 100 MB/百万条低约一半；
- 与 WinShun 公开的整程序 150–230 MB/300 万条落在同一区间；
- 仍高于 Arke 的约 32.5 MB/百万条，差距约 1.6 倍。

这里不能宣称“已经超过 WinShun”或“已经追平 Arke”：WinShun 的 150–230 MB 是整程序搜索时的范围，极搜是基准搜索进程；Arke 则使用列式/mmap 架构。要得出同机结论，必须让三个程序在同一台机器、同一数据目录、同一进程统计口径下复测。

### 5.2 磁盘与加载

- 索引 130.7 MB、279 万条，约 46.8 MB/百万条；Everything 官方为 45 MB/百万条，两者接近。
- 206.9 ms 的完整加载，相比 p5 的 366.5 ms 下降 43.5%，相比旧版 V1 的 414.4 ms 下降约 50%。
- 加载峰值 Working Set 136.3 MiB（p5 为 295.8 MiB），已接近加载后的常驻值，不再是主要的内存异常峰值。

### 5.3 查询延迟与 CPU

极搜给出了可复核的 P50/P95 和 QPS，但基准是引擎管道/内部计时，不等于“按键到首屏绘制”。普通 `report` P50 4.81 ms，`path:documents` P50 33.57 ms；`a` 命中 174 万条时 P50 14.76 ms。198 次查询 CPU 14.47 s，QPS 68.0。

Arke 和 WinShun 只公开“即输即出/毫秒级”等说法，没有可比的 P50/P95；Everything 官方也没有给出延迟分布。因此当前不能写出“极搜比 Arke 快 X 倍”或“比 WinShun 慢 X 倍”的可信结论。

### 5.4 空闲与托盘

极搜托盘宿主 15.4 MiB WS / 3.6 MiB Private，是本报告中最低的常驻空闲数据；WinShun 关闭搜索框后可降到“几十 MB”，Arke/Everything 则常驻索引。极搜的架构优势在于休眠时结束整个搜索进程，只保留轻量唤醒宿主；代价是重新打开要加载索引（实测 206.9 ms）。这与“空闲最省、首次打开有加载成本”的取舍一致。

### 5.5 内容搜索与产品能力

- 极搜：已决定不做内容搜索，保持纯文件名索引；MCP 已有本地 Streamable HTTP 接口，但内容搜索不在范围。
- Everything：同样不索引内容，内容查询慢；产品生态和 Everything IPC 是长期优势。
- WinShun：独立内容索引、拼音、启动器、剪贴板、插件、MCP/CLI、对话框集成等能力面明显更宽。
- Arke：文件管理器能力、布局、预览、系统集成更强，索引内存也更低。

因此极搜当前的核心竞争力应表述为：**低空闲占用、快速加载、可复核的查询延迟和较紧凑的索引；不是功能广度。**

## 6. 结论与建议

### 已经确认的优势

1. 空闲/托盘占用低（15.4 MiB WS）。
2. 磁盘体积已接近 Everything 公开口径，较旧版下降 20.4%。
3. 完整加载 206.9 ms、加载峰值 136.3 MiB，处于同量级较优水平。
4. 查询延迟有完整、可复现的 P50/P95 数据，MCP 按需加载和空闲回收也已实测。

### 仍然落后或未确定

1. **Arke 活跃内存更低**：约 32.5 MB/百万条 vs 极搜约 53 MiB/百万条；快速搜索体验和 mmap 常驻架构值得继续研究。
2. **WinShun 功能面更宽**：全文、启动器、插件、剪贴板、MCP/CLI、对话框集成；极搜只覆盖文件搜索与 MCP。
3. **缺少同机 Head-to-Head**：没有把三个程序放在同一台机器、同一份数据、同一统计口径下跑；厂商数字不能当成竞品实测。
4. **端到端 UI 延迟**：现有数字是引擎/管道计时，不含窗口绘制和结果展示。

### 下一步建议

1. 如要做真正的竞品定论，申请下载并在隔离环境运行 Arke/WinShun/Everything，同机同数据测：首次建库、冷/热加载、查询 P50/P95、活跃/空闲 WS/Private、磁盘、内容搜索（如有）。
2. 极搜自身优先优化首屏端到端延迟；加载峰值已在本轮解决，继续压缩每百万条内存的边际收益已低于功能面差距。
3. 保持“不做内容搜索”的决定；若未来重启，按 WinShun 的独立倒排 + 段文件 + USN 增量路线单独立项，不回退到实时逐文件读取。

## 7. 来源与可复核材料

- 极搜详细实测：[README.md](README.md) 的“详细实测数据（1.14.0-p5）”与 [BENCHMARK.md](BENCHMARK.md)。
- 极搜原始结果：[benchmarks/README.md](benchmarks/README.md)，以及 `benchmarks/p6-query-*.json`、`benchmarks/p5-query-v2-*.json`、`benchmarks/p5-query-v1-*.json`、`benchmarks/p5-mcp.json`。
- Arke：<https://github.com/Koimsurai/Arke>，<https://github.com/Koimsurai/Arke/blob/main/docs/benchmarks.md>。
- WinShun：<https://github.com/LingCore/WinShun>，<https://github.com/LingCore/WinShun/blob/main/docs/architecture/indexing-and-search.md>。
- Everything FAQ：<https://www.voidtools.com/faq/>。
- 历史竞品调研（p1 时期）：[COMPETITORS.md](COMPETITORS.md)。

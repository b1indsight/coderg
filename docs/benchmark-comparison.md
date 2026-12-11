# 性能对比：coderg vs. ripgrep（中型库 vLLM / 大型库 Chromium）

本文记录当前实现（commit `37c0c72`，默认 4 线程、默认 256 MiB 构建工作内存预算）与 `ripgrep 15.1.0` 在中型代码库 **vLLM** 与大型代码库 **Chromium** 上的端到端性能与资源开销实测对比。所有参与对比的查询均已验证与 `rg --no-config --hidden -g '!.git' --color never --no-heading -n` 输出逐行完全一致。

> 完整自动化回归套件的入口与配置见 [统一 Rust benchmark 说明](unified-benchmark.md) 和 [benches/README.md](../benches/README.md)。

## 总览对比表

下表均为**单次独立 CLI 进程端到端中位数**（含进程启动、索引加载/刷新、匹配与退出，标准输出重定向至 `/dev/null`）。`coderg` 同时列出**默认模式**（每次搜索自动检查工作区新鲜度）与 **`--no-refresh` 模式**（跳过工作区新鲜度检查，直接查已有索引）。加速比定义为 `rg 中位数 / coderg 中位数`。

| 维度 | 指标 | 中型库：vLLM（6,835 文件 / 82.38 MiB 可搜索源码） | 大型库：Chromium（461,549 文件 / 2.83 GiB 可搜索源码） |
|---|---|---|---|
| **查询耗时 · 简单词** | **冷启动**（冷文件缓存，已有索引） | `rg` **116.73 ms** vs. `coderg` 默认 **41.60 ms**（2.81×） / `--no-refresh` **21.32 ms**（5.48×）<br>查询：`SamplingParams`（`-F`，1,421 行） | `rg` **12.86 s** vs. `coderg` 默认 **3.45 s**（3.73×） / `--no-refresh` **509.73 ms**（25.22×）<br>查询：`WeakPtrFactory`（`-F`，9,640 行） |
| **查询耗时 · 简单词** | **热查询**（页缓存预热） | `rg` **115.90 ms** vs. `coderg` 默认 **25.73 ms**（4.50×） / `--no-refresh` **7.31 ms**（15.85×）<br>查询：`SamplingParams`（`-F`，1,421 行） | `rg` **8.97 s** vs. `coderg` 默认 **2.77 s**（3.23×） / `--no-refresh` **100.99 ms**（88.78×）<br>查询：`WeakPtrFactory`（`-F`，9,640 行） |
| **查询耗时 · 正则** | **冷启动**（冷文件缓存，已有索引） | `rg` **117.35 ms** vs. `coderg` 默认 **53.93 ms**（2.18×） / `--no-refresh` **32.98 ms**（3.56×）<br>查询：`^class[ \t]+\w*Attention\b`（220 行） | `rg` **8.92 s** vs. `coderg` 默认 **3.46 s**（2.58×） / `--no-refresh` **955.92 ms**（9.33×）<br>查询：`^class[ \t]+\w+Observer\b`（3,818 行） |
| **查询耗时 · 正则** | **热查询**（页缓存预热） | `rg` **114.58 ms** vs. `coderg` 默认 **29.67 ms**（3.86×） / `--no-refresh` **11.23 ms**（10.20×）<br>查询：`^class[ \t]+\w*Attention\b`（220 行） | `rg` **8.94 s** vs. `coderg` 默认 **3.22 s**（2.78×） / `--no-refresh` **259.56 ms**（34.46×）<br>查询：`^class[ \t]+\w+Observer\b`（3,818 行） |
| **构建与更新耗时** | **全量建索引**（`coderg index`） | **1.14 s**（1,144.26 ms，范围 1.13–1.38 s） | **113.14 s**（113,140.53 ms，范围 102.42–115.97 s） |
| **构建与更新耗时** | **修改 5 个文件后增量更新**（工作区未提交，首次 `coderg search` 含刷新） | **120.18 ms**（净增量约 +95.1 ms；比全量快 9.52×，同状态 `rg` 182.44 ms） | **4.91 s**（4,909.76 ms；净增量约 +1.23 s；比全量快 23.04×，同状态 `rg` 8.96 s） |
| **构建与更新耗时** | **提交这 5 个文件后增量更新**（`git commit` 后快照晋升） | **73.66 ms**（净增量约 +48.6 ms；比全量快 15.53×，同状态 `rg` 117.62 ms） | **5.02 s**（5,024.91 ms；净增量约 +1.34 s；比全量快 22.52×，同状态 `rg` 8.86 s） |
| **资源开销 · 磁盘** | **索引磁盘占用**（对比源码体积） | **73.93 MiB**<br>占可搜索源码（82.38 MiB）**89.7%**<br>占工作区总文件（106.37 MiB，不含 `.git`）**69.5%** | **2.19 GiB**（2,245.56 MiB）<br>占可搜索源码（2.83 GiB）**77.5%**<br>占工作区总文件（4.02 GiB，不含 `.git`）**54.6%** |
| **资源开销 · 内存** | **峰值内存（Peak RSS）** | 全量构建：**256.04 MiB**<br>5 文件增量更新：**22.34 MiB**（提交晋升 **30.80 MiB**）<br>查询：`rg` **15.06–21.09 MiB** vs. `coderg` 默认 **14.50–34.91 MiB** / `--no-refresh` **10.55–33.53 MiB** | 全量构建：**907.14 MiB**<br>5 文件增量更新：**896.57 MiB**（提交晋升 **1,049.21 MiB**）<br>查询：`rg` **61.60–67.91 MiB** vs. `coderg` 默认 **245.60–255.71 MiB** / `--no-refresh` **135.95–169.91 MiB** |

> **关于“无索引首次查询冷启动”**：若仓库尚未建索引，直接运行 `coderg search` 会自动触发全量建索引再查询，其首查耗时约等于上表“全量建索引耗时 + 热查询耗时”（vLLM 约 1.17 s，Chromium 约 116 s）。上表中的“冷启动”专指**索引已存在于磁盘、但源码与索引文件数据不在 OS 页缓存中**的冷缓存查询场景。

---

## 分维度明细数据

### 1. 查询耗时明细（冷启动 / 热查询 × 简单词 / 正则）

#### vLLM（中型库，6,835 个可搜索文件）

冷查询为 3 轮独立冷文件缓存采样中位数；热查询为 3 次预热后 15 次采样中位数。

| 查询类别 | 查询表达式与参数 | 命中行数 | 缓存状态 | `rg` 中位数 | `coderg` 默认（加速比） | `coderg --no-refresh`（加速比） |
|---|---|---:|---|---:|---:|---:|
| 简单词（高选择度） | `SamplingParams`（`-F`） | 1,421 | 冷启动 | 116.73 ms | 41.60 ms（2.81×） | 21.32 ms（5.48×） |
| 简单词（高选择度） | `SamplingParams`（`-F`） | 1,421 | 热查询 | 115.90 ms | 25.73 ms（4.50×） | 7.31 ms（15.85×） |
| 简单词（高频广命中） | `return`（`-F`） | 49,270 | 冷启动 | 147.77 ms | 170.16 ms（0.87×） | 150.26 ms（0.98×） |
| 简单词（高频广命中） | `return`（`-F`） | 49,270 | 热查询 | 159.30 ms | 79.19 ms（2.01×） | 61.33 ms（2.60×） |
| 正则（行首结构） | `^class[ \t]+\w*Attention\b` | 220 | 冷启动 | 117.35 ms | 53.93 ms（2.18×） | 32.98 ms（3.56×） |
| 正则（行首结构） | `^class[ \t]+\w*Attention\b` | 220 | 热查询 | 114.58 ms | 29.67 ms（3.86×） | 11.23 ms（10.20×） |
| 正则（多分支词边界） | `\b(ValueError\|RuntimeError\|NotImplementedError)\b` | 6,725 | 冷启动 | 131.60 ms | 89.46 ms（1.47×） | 71.38 ms（1.84×） |
| 正则（多分支词边界） | `\b(ValueError\|RuntimeError\|NotImplementedError)\b` | 6,725 | 热查询 | 130.50 ms | 41.90 ms（3.11×） | 23.77 ms（5.49×） |

> **边界说明**：在 `vLLM` 上搜索极高频词 `return`（命中 49,270 行，几乎覆盖全部源文件）时，索引无法显著裁剪候选文件；冷缓存下 `coderg` 默认 4 线程需同时读取冷索引与绝大多数冷源文件，因此略慢于默认 10 线程全量顺序扫描的 `rg`（0.87× / 0.98×），而热缓存下仍保持 2.01×–2.60× 优势。

#### Chromium（大型库，461,549 个可搜索文件）

主对比查询（`WeakPtrFactory`、`^class[ \t]+\w+Observer\b`）在同一套 `F_NOCACHE` 落盘目录树上执行冷/热配对测量（冷启动 3 轮中位数，紧接着同目录 2 次预热 + 5 次热查询中位数），消除 APFS 写时复制克隆与新建目录布局差异对 `lstat` 遍历的影响。另补充两组在初始克隆目录上采集的热查询（2 次预热 + 7 次采样）展示稀疏简单词与多分支正则表现。

| 查询类别 | 查询表达式与参数 | 命中行数 | 缓存状态 | `rg` 中位数 | `coderg` 默认（加速比） | `coderg --no-refresh`（加速比） |
|---|---|---:|---|---:|---:|---:|
| 简单词（中等选择度） | `WeakPtrFactory`（`-F`） | 9,640 | 冷启动（同目录配对） | 12,856.71 ms | 3,450.22 ms（3.73×） | 509.73 ms（25.22×） |
| 简单词（中等选择度） | `WeakPtrFactory`（`-F`） | 9,640 | 热查询（同目录配对） | 8,965.78 ms | 2,773.62 ms（3.23×） | 100.99 ms（88.78×） |
| 简单词（高选择度稀疏） | `MAX_FILE_SIZE`（`-F`） | 114 | 热查询（初始克隆目录） | 9,329.99 ms | 3,717.71 ms（2.51×） | 30.71 ms（303.81×） |
| 正则（行首结构） | `^class[ \t]+\w+Observer\b` | 3,818 | 冷启动（同目录配对） | 8,921.82 ms | 3,462.88 ms（2.58×） | 955.92 ms（9.33×） |
| 正则（行首结构） | `^class[ \t]+\w+Observer\b` | 3,818 | 热查询（同目录配对） | 8,944.73 ms | 3,220.99 ms（2.78×） | 259.56 ms（34.46×） |
| 正则（多分支词边界） | `\b(WeakPtrFactory\|ScopedObservation)\b` | 13,633 | 热查询（初始克隆目录） | 9,202.93 ms | 4,081.22 ms（2.25×） | 129.34 ms（71.15×） |

> **为什么默认模式与 `--no-refresh` 在 Chromium 上差距明显**：Chromium 包含 461,549 个文件，默认模式下每次独立 CLI 调用都需核对工作区状态以保证结果实时准确（在当前 macOS / APFS 环境下约消耗 2.6–3.7 s）；而在已知索引新鲜的场景下使用 `--no-refresh`，仅靠惰性 mmap 打开 `manifest.bin` 与候选段文件即可在 31–260 ms（热查）或 510–956 ms（冷查）完成搜索。

---

### 2. 全量构建与 5 文件增量更新明细

增量更新测试在干净基线索引之上，向 5 个受追踪源文件各追加一行注释（vLLM 为 5 个 `.py` 文件，Chromium 为 5 个 `.cc` 文件），使用无命中字面量探针 `CODERG_BENCH_ABSENT_92be7 -F -l` 测量首次 `coderg search` 的端到端耗时（同步完成工作区覆盖层增量索引 + 查询），随后 `git commit` 这 5 个文件并测量下一次 `coderg search`（Git 提交快照晋升）。vLLM 执行 5 轮计时 + 2 轮独立 RSS 采样；Chromium 执行 3 轮计时 + 2 轮独立 RSS 采样。每轮增量更新后均单独检索新增标记，验证修改内容立即可查。

| 仓库 | 操作阶段 | `coderg` 中位数（范围） | 相对全量构建加速 | 同状态 `rg` 中位数 | `coderg` 净增量（对比稳态查询） | `coderg` 峰值 RSS |
|---|---|---:|---:|---:|---:|---:|
| **vLLM** | 全量建索引（`coderg index`） | 1,144.26 ms（1,134.10–1,382.77） | 1.00× | — | — | 256.04 MiB |
| **vLLM** | 稳态无变更探针查询 | 25.07 ms | — | 117.23 ms | 基准 | — |
| **vLLM** | 工作区修改 5 个 `.py` 后首次查询 | 120.18 ms（95.87–128.79） | 9.52× | 182.44 ms | +95.11 ms | 22.34 MiB |
| **vLLM** | 提交上述 5 个文件后首次查询 | 73.66 ms（73.19–74.14） | 15.53× | 117.62 ms | +48.59 ms | 30.80 MiB |
| **Chromium** | 全量建索引（`coderg index`） | 113,140.53 ms（102,415.53–115,972.31） | 1.00× | — | — | 907.14 MiB |
| **Chromium** | 稳态无变更探针查询 | 3,684.09 ms | — | 9,065.76 ms | 基准 | — |
| **Chromium** | 工作区修改 5 个 `.cc` 后首次查询 | 4,909.76 ms（4,889.19–4,929.86） | 23.04× | 8,958.70 ms | +1,225.67 ms | 896.57 MiB |
| **Chromium** | 提交上述 5 个文件后首次查询 | 5,024.91 ms（4,857.63–5,033.78） | 22.52× | 8,859.11 ms | +1,340.82 ms | 1,049.21 MiB |

---

### 3. 资源开销明细（磁盘占用与峰值内存）

#### 索引磁盘占用拆分

| 仓库 | 可搜索文件数 | 可搜索源码体积 | 工作区常规文件总计（不含 `.git`） | 索引总占用 | `manifest.bin` | `segments/` | `snapshots/` | 索引 / 可搜索源码 | 索引 / 工作区总计 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **vLLM** | 6,835 | 82.38 MiB | 106.37 MiB（6,934 文件） | **73.93 MiB** | 1.18 MiB | 71.86 MiB | 0.90 MiB | **89.7%** | **69.5%** |
| **Chromium** | 461,549 | 2,898.74 MiB（2.83 GiB） | 4,114.98 MiB（4.02 GiB，506,050 文件） | **2,245.56 MiB（2.19 GiB）** | 110.17 MiB | 2,057.65 MiB | 77.75 MiB | **77.5%** | **54.6%** |

> **构建临时溢出空间说明**：在默认 `--build-memory-mib 256` 预算下，全量构建超限后会将有序中间段溢出到临时文件再归并，构建结束后自动清理。本次实测中，vLLM 产生 2 次 spill（峰值临时占用约 450 MiB），Chromium 产生 61 次 spill（峰值临时占用约 14.24 GiB，累计写入约 22.10 GiB）。

#### 峰值内存（Peak RSS，经 `/usr/bin/time -l` 独立进程采样）

| 仓库 | 场景 | `rg` Peak RSS | `coderg` 默认 Peak RSS | `coderg --no-refresh` Peak RSS |
|---|---|---:|---:|---:|
| **vLLM** | 全量建索引（`coderg index`） | — | 256.04 MiB | — |
| **vLLM** | 修改 5 文件增量更新 / 提交晋升 | — | 22.34 MiB / 30.80 MiB | — |
| **vLLM** | 简单词热查询（`SamplingParams` / `return`） | 15.06 MiB / 21.09 MiB | 14.50 MiB / 34.91 MiB | 10.55 MiB / 33.53 MiB |
| **vLLM** | 正则热查询（`Attention` / `Exceptions`） | 15.38 MiB / 16.86 MiB | 15.14 MiB / 18.56 MiB | 11.97 MiB / 16.25 MiB |
| **Chromium** | 全量建索引（`coderg index`） | — | 907.14 MiB | — |
| **Chromium** | 修改 5 文件增量更新 / 提交晋升 | — | 896.57 MiB / 1,049.21 MiB | — |
| **Chromium** | 简单词热查询（`WeakPtrFactory` / `MAX_FILE_SIZE`） | 61.60 MiB / 64.59 MiB | 250.30 MiB / 250.43 MiB | 135.95 MiB / 141.60 MiB |
| **Chromium** | 正则热查询（`Observer` / `WeakPtrFactory\|ScopedObservation`） | 64.90 MiB / 67.91 MiB | 255.71 MiB / 245.60 MiB | 169.91 MiB / 138.66 MiB |

> **内存特征说明**：
> - `coderg` 查询阶段在 Chromium 上 RSS 为 136–256 MiB，主要来自 `mmap` 映射的 `110.17 MiB` 二进制 `manifest.bin`、命中的索引段页，以及默认刷新路径中用于核对 461k 文件状态的结构。
> - Chromium 全量构建峰值 RSS（907.14 MiB）高于 256 MiB 工作缓冲预算，因为该预算约束的是倒排 posting 排序缓冲区，461k 文件的路径表、Git 树元信息与归并结构仍需常驻内存。
> - Chromium 5 文件增量更新峰值 RSS 达到 896–1,049 MiB，是因为写入更新时需完整解码并重写 `110.17 MiB` 的 `manifest.bin` 与 `77.75 MiB` 的快照 sidecar，而普通只读搜索通过惰性视图跳过完整反序列化（见 [commit-snapshots.md](commit-snapshots.md)）。

---

## 测试环境与测量口径

### 硬件与软件版本

- **硬件**：Apple M5，10 逻辑核，24 GiB 统一内存，内置 NVMe SSD
- **系统**：macOS 26.6.2（Build `25G83`，Darwin 25.6.0，arm64）
- **工具版本**：
  - `coderg 0.1.0`（commit `37c0c72d1fc2931ad7bcee2c8472ef0668e2a06a`，`cargo build --release`，`rustc 1.94.0`）
  - `ripgrep 15.1.0`（`+pcre2`，NEON SIMD）
- **默认并行与预算**：两个工具均未覆盖线程数（移除 `RAYON_NUM_THREADS`，`coderg` 默认 4 线程、`--build-memory-mib 256`；`rg` 默认按 10 核并行）；统一设置 `LC_ALL=C`。

### 语料版本与隔离设置

- **vLLM**：锁定 [benches/full.json](../benches/full.json) 中的 commit `569adb5a9780f9c02d22a6b29826acf711512356`（完整 Git 历史工作区）。
- **Chromium**：锁定 [benches/full.json](../benches/full.json) 中的源码归档 `398630472335c10b9ca610a4d1b7888a040f702a`（不含单独拉取的 DEPS），在隔离副本中初始化本地 Git 仓库并完成基线提交与 `git gc` 打包，以便覆盖真实 Git 工作区的提交快照与增量覆盖层路径；测试期间关闭 `gc.auto`。

### 冷启动缓存控制口径与局限

- 本机测试环境无免密 `sudo purge` 权限，无法清空整个系统的统一缓冲缓存与 VFS 目录项缓存。
- 为可靠复现**冷文件数据读取**，每轮冷查询均将源码目录与索引目录以 macOS `fcntl(fd, F_NOCACHE, 1)`（读写两端均禁用页缓存）重新落盘至**相同规范路径**并保留文件 `mtime`（随后执行 `sync` 并静置 3 秒，排除 APFS 后台元数据刷盘抖动），再运行单次待测命令，同时核对 `manifest.bin` SHA-256 确认未触发隐式重建。
- 该方法能确保源码和索引文件内容不命中 OS 页缓存（实测 `coderg` 冷查询产生 100–148 次 [vLLM] 或 7,188–7,350 次 [Chromium] `mmap` 硬缺页，对应热查询降至 0 次），但 VFS 目录/vnode 元数据与可执行二进制本身仍可能常驻内存。在 82 MiB 规模的 vLLM 上，NVMe 顺序读取耗时极短，因此 `rg` 在冷/热文件数据下的墙钟时间接近；在 2.83 GiB 规模的 Chromium 上，冷/热差距明显体现。

### 正确性校验与编码说明

- 上表所有 8 组查询（vLLM 4 组 + Chromium 4 组）在正式计时前均完成 `rg` 与 `coderg`（默认及 `--no-refresh`）的完整输出排序比对（忽略前导 `./`），退出码与每一行字节完全一致。
- 需注意一个已知的语义差异：Chromium 中极少数带 UTF-16 BOM 的测试文件会被 `coderg` 按含 NUL 字节视作二进制跳过，而 `rg` 默认自动解码 UTF-16；例如预检中 `\b(Error|Result|Exception|ValueError)\b`（`-l`）在 Chromium 上 `rg` 比 `coderg` 多命中 1 个文件。本次正式表选用的 4 组 Chromium 查询均不涉及此类文件，输出完全一致。

### 核心复现命令

```sh
# 1. 构建 release 版本
cargo build --release

# 2. 全量构建索引并查看体积统计
/usr/bin/time -l ./target/release/coderg index --index-dir /path/to/idx /path/to/repo
./target/release/coderg stats --index-dir /path/to/idx /path/to/repo

# 3. 查询对比（默认刷新 / --no-refresh / rg）
./target/release/coderg search --index-dir /path/to/idx -F -- WeakPtrFactory /path/to/repo >/dev/null
./target/release/coderg search --no-refresh --index-dir /path/to/idx -F -- WeakPtrFactory /path/to/repo >/dev/null
rg --no-config --hidden -g '!.git' --color never --no-heading -n -F -- WeakPtrFactory /path/to/repo >/dev/null
```

# ASCII 小写索引在两个小仓库上的表现

> 历史实验。小写索引 v8（`2bb5b98`）已移除。当前版本沿用保留大小写的 v7 索引。

v8 和 v7 都使用 PR #8 的行预过滤。v8 在生成稀疏 gram 前统一 ASCII 大小写，查询时合并等价的大小写变体，最后用原文确认匹配。v7 为提交 `05bd541`。v8 会重建旧索引，使用 `--no-refresh` 加载旧索引会报错。

[Chromium 整库复测](chromium-ascii-folding.md)覆盖约 46 万个文件。区分大小写的 Browser 类正则在大仓库上出现明显回退。

## 搜索与构建

每行搜索耗时为 8 个查询各自耗时中位数的总和，单位 ms。变化以 v7 为基准。32 组查询的文件列表和退出码在三个程序中一致。

| 语料 | 模式 | v7 | v8 | 变化 | ripgrep 16.0.0 |
|---|---|---:|---:|---:|---:|
| coderg | `-l` | 33.89 | 34.44 | +1.6% | 43.21 |
| coderg | `-il` | 37.19 | 35.74 | −3.9% | 43.65 |
| regex-automata | `-l` | 34.75 | 35.40 | +1.9% | 41.72 |
| regex-automata | `-il` | 38.94 | 36.85 | −5.4% | 41.89 |

| 语料 | 文件 | 源字节 | v7 构建 ms | v8 构建 ms | v7 索引字节 | v8 索引字节 |
|---|---:|---:|---:|---:|---:|---:|
| coderg | 59 | 722,390 | 40.26 | 39.49 | 1,013,136 | 988,656 |
| regex-automata | 72 | 2,602,237 | 53.45 | 54.50 | 1,520,585 | 1,455,460 |

两个仓库的索引分别缩小 2.4% 和 4.3%。普通查询中，`Search` 与 `search` 共享索引键，候选文件增多可能抵消查询收益。构建耗时的变化方向不一致。单机热缓存测量没有估计置信区间，百分之几的变化仍需更多语料验证。

## 逐项查询

下表为每次启动新进程的耗时中位数，单位 ms。

| 语料 | 查询 | v7 -l | v8 -l | v7 -il | v8 -il |
|---|---|---:|---:|---:|---:|
| coderg | `Index` | 4.285 | 4.429 | 4.665 | 4.593 |
| coderg | `Search` | 4.223 | 4.413 | 4.767 | 4.639 |
| coderg | `File` | 4.28 | 4.458 | 4.577 | 4.53 |
| coderg | `Regex` | 4.237 | 4.287 | 4.471 | 4.391 |
| coderg | `WalkBuilder` | 4.245 | 4.222 | 4.784 | 4.421 |
| coderg | `MAX_GRAM` | 4.197 | 4.217 | 4.605 | 4.41 |
| coderg | `HashMap` | 4.265 | 4.235 | 4.685 | 4.413 |
| coderg | `missingIdentifierXY` | 4.159 | 4.183 | 4.638 | 4.344 |
| regex-automata | `State` | 4.479 | 4.574 | 4.95 | 4.808 |
| regex-automata | `Search` | 4.293 | 4.555 | 4.86 | 4.722 |
| regex-automata | `Regex` | 4.341 | 4.523 | 4.715 | 4.657 |
| regex-automata | `Builder` | 4.36 | 4.428 | 4.837 | 4.575 |
| regex-automata | `PatternID` | 4.346 | 4.347 | 5.09 | 4.487 |
| regex-automata | `Thompson` | 4.377 | 4.446 | 4.956 | 4.672 |
| regex-automata | `MatchKind` | 4.386 | 4.38 | 4.885 | 4.604 |
| regex-automata | `missingIdentifierXY` | 4.168 | 4.151 | 4.649 | 4.331 |

## 复测方法

- 在 Apple M4 上运行 `cargo build --release --locked`，分别保留两版二进制。语料使用 `git archive 05bd541` 解出的 coderg 目录和 regex-automata 0.4.18 crate 的 `src` 目录。两者均无 Git 元数据，索引目录放在语料外。
- 每版运行 `coderg index --index-dir DIR ROOT` 前清空对应的实验索引目录。预热 1 次，交替顺序测 9 次取中位数。索引大小来自 `coderg stats --index-dir DIR ROOT`。
- 保留已建索引，默认刷新。分别执行 `coderg search -l PATTERN --index-dir DIR ROOT` 和 `-il`。每轮按表中顺序遍历查询，按轮次和查询序号交替两版先后顺序。每项预热 3 次，测 31 次，捕获标准输出并核对退出码和结果。
- 单独一轮在相同语料根目录执行 `rg --hidden --no-ignore -l PATTERN .` 和 `-il`，同样预热 3 次、测 31 次。比较文件列表时去掉 rg 的 `./` 前缀并排序。rg 数据仅供参考，未与两版 coderg 交替运行。

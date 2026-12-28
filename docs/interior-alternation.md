# 用分支内部的必需字面量跳过全量扫描

例如查找两种函数调用：

```regex
\w+\s*=\s*rare_handler\(.*|\s*return\s+legacy_hook\(.+
```

整个表达式的前缀和后缀无法提供可用的索引条件，但第一条分支必须包含
`rare_handler(`，第二条必须包含 `legacy_hook(`。当还没有可用条件时，
查询规划器递归提取每个分支的必需字面量组，优先选变体少、最短字面量长的组，
将各组取并集。只要任一分支没有可用组，或者合计超过 128 个变体，
就放弃这次过滤。候选仍由原有的逐行正则匹配器验证，无需重建索引。

## 组合规则时如何验证分支覆盖

把 `let x = rare_handler(a);` 和 `return legacy_hook(x);` 放在不同文件里，
用上面的表达式查询整个目录。默认规则把两个字面量组成一个 OR 条件，
用于筛选文件和行。只有两个字面量都没出现时才能跳过这一行。
去掉 `InteriorAlternation` 后，这个表达式不再产生过滤条件，两份文件仍须命中。

在表达式末尾添加 `|x?`，即使启用全部规则也应放弃过滤，因为只有 `x` 的行
同样能匹配。见 [分支覆盖测试](../src/query.rs) 中的
`filters_interior_literals_only_with_complete_alternation_coverage` 和
[ripgrep 边界用例](ripgrep-compatibility.md#regex-corner-cases)。

再用一个日志文件验证行号和候选行的顺序。在空目录中运行

```sh
printf 'quiet\nFatal\nErrorCode\nWarning\nError' > events.log
coderg search '^(?:Error|Warning|Fatal)$' .
```

搜索器跳过第一行，在第二行的 `Fatal` 停下。第三行包含 `Error`，
但原正则要求匹配整行，因此排除 `ErrorCode`。输出应为第 2、4、5 行，
包括末尾没有换行符的 `Error`。`-m 1` 只输出第 2 行，`-c` 报告 3 行，
`-l` 只输出 `events.log`。见 [跳行测试](../src/search.rs) 中的
`line_filter_stops_at_the_first_matching_alternative_in_the_file`。

## macOS 文件变化检测

上次快照不超过 512 个文件时，全量扫描仍使用串行遍历。初次建索引和较大快照
使用并行遍历。每个工作线程通过 `getattrlistbulk` 在一次目录枚举中读取名称、
类型、文件大小和修改时间，并用 `ignore` 的分层匹配器筛选路径。缺少文件属性时
逐文件补查。目录读取或记录解析失败时，丢弃本轮结果，用常规遍历器重新扫描。

上次快照超过 20,000 个文件时，默认搜索尝试回放项目目录的 FSEvents 历史。
索引目录中的 `fsevents.bin` 保存搜索前的事件 ID，并校验 manifest、源码根目录
和外部忽略规则。旧索引缺少检查点时，首次完整刷新后即可使用回放。

1. 主线程立即用原索引筛选和匹配。工作线程在搜索开始至少 20 ms 后启动回放，
   编译正则和加载索引的时间计入等待。
2. 收到 `HistoryDone` 并处理完回调后，按原忽略规则检查变更路径并刷新索引。
   按路径撤销旧命中，对仍可搜索的变更文件重新匹配，按最新文档 ID 排序输出。
3. 回放超过 1 秒、检查点无效、索引跨卷、目录或忽略规则变化、Git 身份变化、
   系统报告事件丢失或提前读取失败时，放弃暂存结果，回退到完整刷新。

20 ms 是经验值。`HistoryDone` 只确认可用的历史已回放完毕。搜索前已完成的
写入如果尚未进入日志，可能导致结果过期。其他平台继续使用完整扫描。
`--no-refresh` 不检查文件变化。

## 端到端复测

在 macOS arm64 上以 `cargo build --release --locked` 编译基线 `37c0c72`
和本次 Rust 实现。两版共用已刷新的索引，每个查询分别预热一次，交替切换
先后顺序测三轮，取默认搜索的墙钟耗时中位数。计时包含进程启动和输出捕获。
每轮核对退出码和完整输出。

Chromium 使用 `benches/full.json` 中的归档 `398630472335c10b9ca610a4d1b7888a040f702a`，
共检查 505,706 个文件，索引包含 461,549 个可搜索文件。调用查询使用以下正则。

```regex
\w+\s*=\s*GetPrimaryMainFrame\(.*|\s*return\s+GetLastCommittedURL\(.+
```

普通 OR 查询使用 `-l '\b(Error|Result|Exception|ValueError)\b'`。
小规模对照使用两份 vLLM 源码，共 13,858 个文件，查询 `-Fl CODERG_BENCH_ABSENT_92be7`。

| 默认搜索 | 基线 ms | Rust 版 ms |
| --- | ---: | ---: |
| Chromium 调用查询，37 行 | 14,686.95 | 93.75 |
| Chromium 普通 OR，19,414 个文件 | 4,807.43 | 684.79 |
| 两份 vLLM，固定字符串无命中 | 35.95 | 46.42 |

这些数字衡量整个 PR 相对主分支的变化。调用查询同时受益于更少的候选文件和
增量刷新。普通 OR 仍需读取大量候选文件。两份 vLLM 低于回放阈值，仍需完整扫描，
本次比基线多用约 10 ms。样本量有限，磁盘缓存和系统事件积压都会影响结果。

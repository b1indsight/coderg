# Manifest 二进制格式

当前索引版本为 v11。索引和搜索都根据 BOM 解码 UTF-16，保留二进制检测前可能匹配的内容。
Git 和普通目录都使用 `manifest.bin`，由 8 字节格式头
`CDRGMF03`、20 字节 payload 校验和及 bincode 2 小端定长 payload 组成。
校验和同时标识本次发布。Git 快照另含文档注册表身份。
[manifest.rs](../src/manifest.rs) 定义字段顺序，修改字段顺序或类型时必须升级格式头。
完整解码限制为 1 GiB，并拒绝未知格式头、校验失败、截断或尾随数据。

每条文档记录在 searchable 后增加两个字节。第一个字节记录读取到首个 NUL 或文件末尾时，
64 KiB 初始缓冲区需要扩大三倍的次数。第二个字节标记首个 NUL 的解码后偏移是否达到
64 KiB。搜索据此按路径顺序处理可能受之前长行影响的文件，避免重新打开已被索引排除的文件。

查询通过记录偏移访问文档。Unix 下使用 mmap，加载时解析头部和段目录，
并做一次 O(N) 布局扫描。未变化的搜索直接比较映射中的文件元数据。
更新、复用快照、统计和维护需要完整解码并校验 payload。

索引保留全部三元组和 4–24 字节稀疏片段，使用[分隔符加权](letter-frequency-weights.md)。
段只支持 `CODERGL5` lookup 和 `CODERGP6` postings。
详见[段编码](implemented-optimizations.md#41-排序分块和压缩)。

旧索引需要重建。普通搜索在加载失败时尝试从源码重建，`--no-refresh` 会报错。
也可以运行 `coderg index` 主动重建。程序不再读取或迁移 `manifest.json`。
加载后读取 postings 时遇到错误仍可能需要手动重建。

构建、刷新和实际 compact 持有 OS `write.lock`。不可变段写完后，manifest 在
唯一临时文件中编码并通过 `NamedTempFile::persist` 原子替换。
小库增量、8 MiB 阈值重建和身份推进仅 flush 后替换，系统崩溃可能需要重建缓存；
小库重建跨过 32 MiB 时同步最终 B。大库更新、显式 index 和 compact 同步文件，
Unix 下也同步相关目录。Git 快照发布后会回收失去引用的文件，详见[快照回收策略](commit-snapshots.md)。

需要检查内容时，可以导出 JSON，索引本身不会被改写：

```sh
coderg stats /path/to/repository --json
```

`stats --json` 输出完整 manifest 记录，包含文档、文件元数据及段信息。
默认 `stats` 输出统计摘要，另含 B/M 大小、段数、`generational` 和维护提示；
小库 M 字段指累计增量。摘要与完整 manifest JSON 是不同接口。
统一 Rust benchmark 只读取当前格式。

以下是二进制格式引入时的历史测量，不是分代更新分支的新增收益。
独立加载 benchmark 在同一组记录上比较 JSON 与二进制，每轮交替先后顺序，
分别记录读取、解析及合计耗时，反序列化对象的释放在计时外：

```sh
# 默认完整套件包含 manifest 场景；也可在自定义配置中仅选择 "manifest"。
cargo bench --bench suite
```

新入口从配置语料构建索引，测量生产搜索路径的 View::open 加载，详见 [benchmark 指南](../benches/README.md)。测试使用热文件缓存，结果不包含进程
启动、索引段映射和工作区刷新。

[vLLM 实测](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/vllm-binary-manifest-2026-09-09.md)：读取加解析
中位数从 2.70 ms 降至 0.33 ms，单条 `AsyncMock` 查询的 no-refresh 进程耗时
从 6.30 ms 降至 3.51 ms。

[Chromium 实测](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/chromium-binary-manifest-2026-09-09.md)：同一组
50.6 万条记录的 manifest 从 207.88 MiB 缩至 110.23 MiB，读取加解析从
205.08 ms 降至 30.76 ms。新版 `MAX_FILE_SIZE` no-refresh 搜索为 59.96 ms。

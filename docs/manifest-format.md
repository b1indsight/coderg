# Manifest 二进制格式

## 路径与文档 ID

默认索引把映射保存在 `.coderg-index/manifest.bin` 的 [`Manifest.documents`](../src/manifest.rs) 数组中。
文档 ID 就是从 0 开始的数组下标（`u32`）。例如 `documents[7].path` 为 `src/main.rs`，
则该记录的 ID 为 7。路径相对于索引根目录，所以 `tests/main.rs` 有自己的 ID。
`source_state` 用于比较文件状态，它的下标不能用来查文档 ID。

### 索引结构图

假设 `src/main.rs` 从段 12 更新到段 15，两个版本都包含查询用的同一个 N-gram。
图中实线表示索引中的引用和查询路径，虚线表示刷新时临时建立的映射。段文件名省略了前导零。

```mermaid
flowchart TD
    subgraph manifest[".coderg-index/manifest.bin"]
        states["source_state<br/>路径、长度、修改时间"]
        docs["documents[7] · src/main.rs<br/>active = true<br/>searchable = true<br/>segment_id = 15"]
        segments["segments · 段目录<br/>段 ID → 两个文件的路径"]
    end
    docs -.->|按路径建立反向映射| paths["刷新时的内存表<br/>src/main.rs → 文档 ID 7"]
    segments --> hash["在 segments/ 下逐段<br/>查找 N-gram 哈希"]
    old["12.lookup<br/>内联文档 ID 7"]
    lookup["15.lookup<br/>倒排列表位置"]
    postings["15.postings<br/>文档 ID 列表 3, 7, 9"]
    lookup --> postings
    hash --> old
    hash --> lookup
    old -->|段 12 的 ID 7| check
    postings -->|段 15 的 ID 7| check
    docs --> check{"文档有效且可搜索？<br/>来源段匹配吗？"}
    check -->|段 12 · 不匹配| skip["忽略旧版本"]
    check -->|段 15 · 匹配| file["读取 src/main.rs 验证匹配"]
```

同一个文档 ID 可以出现在多个[不可变段](../src/segment.rs)中。写入新段并更新文档记录后，
搜索就能排除旧版本，无需立即改写旧段。

### 查看和维护映射

用下面的命令查看已发布索引中的活动路径及其 ID。先取下标再过滤，才能保留删除文件留下的编号空缺。

```sh
coderg stats /path/to/repository --json |
  jq '.documents | to_entries[] | select(.value.active) | {id: .key, path: .value.path}'
```

[构建和刷新](../src/index.rs)时，coderg 根据仓库状态选择维护方式。

- **没有 Git 提交树**时，全量构建按扫描所得的路径顺序编号。增量刷新从活动记录临时建立
  `active_by_path` 哈希表。同路径修改沿用 ID，新增路径在数组末尾追加。删除只将旧记录标为
  `active = false`。如果一次刷新已记录删除，之后再创建同一路径会分配新 ID。
- **有 Git 提交树**时，[快照刷新](../src/index/snapshots.rs)从全部记录建立路径表，包括已停用的记录。
  在同一个[快照缓存周期](commit-snapshots.md)内，恢复旧路径会复用原 ID，首次出现的路径才会追加。

重命名按旧路径消失、新路径出现处理。全量重建可能重新编号，因此跨重建引用文件时应保存路径。

[搜索](../src/manifest/view.rs)按 ID 读取记录，只接受 `active` 和 `searchable` 都为真的文档，
并要求倒排记录所在段与文档的 `segment_id` 一致。这样，同路径修改后，旧段里的命中就会失效。
[合并段](../src/compaction.rs)时只更新相关文档的 `segment_id`，文档 ID 保持不变。

## 格式与兼容性

可选内容身份格式新增 `CDRGMF02`：8 字节头、20 字节 payload 校验和、
bincode payload。校验和同时用作发布身份，payload 新增文档注册表身份。
新版本仍读 `CDRGMF01` 和旧 JSON，非快照路径仍写 v1；旧二进制读取 v2 需要重建索引。
普通索引继续写入兼容的 v1 布局。下文为 v1 引入时的设计和测量。

普通搜索现使用 v1/v2 的记录视图，Unix 下 mmap，仅反序列化头部与段目录；通过记录偏移访问文档，
不完整构造 manifest。默认 refresh 直接比较映射中的文件元数据，无变化时不完整解码或计算 payload
校验和。需要更新、复用快照或执行统计/维护时，才进入完整解码与校验路径。格式本身没有再次升级。
记录视图仍需一次 O(N) 的布局扫描；并非 O(1) 加载，也没有把完整校验移到后台执行。

字母频率权重更新将索引逻辑升为 v5，需要重建 v4 索引；
`CDRGMF01` 封装和段字节格式不变。下文 v4 兼容性描述属于更新前基线。
见[字母频率权重](letter-frequency-weights.md)。

[分块位压缩](implemented-optimizations.md#41-排序分块和压缩)单独将新 postings 文件升至 `CODERGP6`，兼容读取 `CODERGP4` 和 `CODERGP5`。随后[按块选择内联 ID 编码](implemented-optimizations.md#41-排序分块和压缩)将新 lookup 文件升至 `CODERGL5`，兼容读取 `CODERGL4`。这两次调整均未改变 manifest 和索引逻辑版本。

截至 2026-09-10，当前活动快照写入 `manifest.bin`，编码为 8 字节格式头
`CDRGMF01` 加 bincode 2 的 Serde 编码，采用小端序和定长整数。
字段顺序由 [manifest.rs](../src/manifest.rs) 定义；变更字段顺序或类型时必须升级
格式头。解码限制为 1 GiB，并拒绝未知格式头、截断数据和尾随数据。

该二进制格式已在 main `0ab2294` 基线实现。分代更新分支没有再次改变 schema；
索引逻辑版本和 lookup/postings 段格式仍为 v4。当前的大小阈值、回退和维护规则
见[索引更新设计](generational-index-refresh.md)，不能从格式版本推断维护策略。

不再写入或切换 `manifests/<tree>.bin` / `.json` 历史树缓存，已有文件暂不回收。
活动旧 `manifest.json` 仍可读取：仅当 `manifest.bin` 不存在时尝试旧 JSON；
二进制存在但损坏时不会回退到过期 JSON。默认搜索在加载失败时尝试从源码重建，
`--no-refresh` 则报告错误；加载后读取 postings 的错误不保证自动修复。

读取本身不改写索引。显式 `index` 可立即重建，或等待下一次需要写入 manifest 时
升级。成功原子发布二进制后删除对应活动旧 JSON。旧到不支持二进制格式的 coderg
无法直接读取该快照；同为 `CDRGMF01`/v4 的 main 基线仍兼容当前编码。

构建、刷新和实际 compact 持有 OS `write.lock`。不可变段写完后，manifest 在
唯一临时文件中编码并通过 `NamedTempFile::persist` 原子替换。
小库增量、8 MiB 阈值重建和身份推进仅 flush 后替换，系统崩溃可能需要重建缓存；
小库重建跨过 32 MiB 时同步最终 B。大库更新、显式 index 和 compact 同步文件，
Unix 下也同步相关目录。不可变旧段暂留给已有读者，GC 尚未实现。

需要检查内容时，可以导出 JSON，索引本身不会被改写：

```sh
coderg stats /path/to/repository --json
```

`stats --json` 输出完整 manifest 记录，包含文档、文件元数据及段信息。
默认 `stats` 输出统计摘要，另含 B/M 大小、段数、`generational` 和维护提示；
小库 M 字段指累计增量。摘要与完整 manifest JSON 是不同接口。
统一 Rust benchmark 读取新旧格式；历史实验目录内保存的脚本快照不变。

以下是二进制格式引入时的历史测量，不是分代更新分支的新增收益。
独立加载 benchmark 在同一组记录上比较 JSON 与二进制，每轮交替先后顺序，
分别记录读取、解析及合计耗时，反序列化对象的释放在计时外：

```sh
# 默认完整套件包含 manifest 场景；也可在自定义配置中仅选择 "manifest"。
cargo bench --bench suite
```

新入口从配置语料构建索引，测量生产搜索路径的 View::open 加载，旧格式回退完整读取；详见 [benchmark 指南](../benches/README.md)。测试使用热文件缓存，结果不包含进程
启动、索引段映射和工作区刷新。

[vLLM 实测](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/vllm-binary-manifest-2026-09-09.md)：读取加解析
中位数从 2.70 ms 降至 0.33 ms，单条 `AsyncMock` 查询的 no-refresh 进程耗时
从 6.30 ms 降至 3.51 ms。

[Chromium 实测](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/chromium-binary-manifest-2026-09-09.md)：同一组
50.6 万条记录的 manifest 从 207.88 MiB 缩至 110.23 MiB，读取加解析从
205.08 ms 降至 30.76 ms。新版 `MAX_FILE_SIZE` no-refresh 搜索为 59.96 ms。

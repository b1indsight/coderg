# coderg 已实现的优化与策略

查询覆盖与分支执行的设计、案例和性能取舍见[专项设计文档](query-covering-optimization.md)。

本文按 2026-09-10 的 `feat/generational-index-refresh` 最终实现更新，基于 main `0ab2294`。
当前 release 通过 74 项 Rust 测试；[三档真实提交测试](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/size-tiers-2026-09-10.md)
完成 300 次前进、12 次历史切换及 1464 项输出对照。历史报告按各自版本解读，
不能把早期单段、50% 阈值或 Git tree 缓存说明当成当前行为。源码是行为依据。
两字节查询扩展仍暂缓采用。

coderg 的主要收益来自三件事：提前用索引排除不可能匹配的文件；以紧凑格式按需读取索引；文件或 Git 状态变化时尽量复用已有内容索引。最终匹配仍由 Rust `regex` 引擎读取候选文件后完成。

[刷新路径优化](refresh-path-optimization.md)进一步解释批次收集、manifest 解析和小仓库串行遍历的设计、测量与取舍。

## 1. 搜索流程与模块分工

```mermaid
flowchart TD
    A[查询与选项] --> B[编译最终正则]
    B --> C[加载 manifest 和 mmap 索引段]
    C --> D[默认检查新鲜度并按需更新]
    C -->|no-refresh| E[提取必要字面量和完整变体]
    D --> E
    E --> F{有完整可用过滤条件?}
    F -->|有| G[组内并集、组间交集]
    F -->|无| H[所有有效可搜索文档]
    G --> I[并行读取候选文件并运行原正则]
    H --> I
    I --> J[按文档 ID 输出匹配行或文件统计]
```

默认搜索在索引加载失败时尝试重新构建；刷新改变索引后重新加载 manifest 和段映射。`--no-refresh` 跳过新鲜度检查，仍需加载索引，且加载失败会直接报错。[search::run](../src/search.rs)

| 模块 | 主要职责 |
|---|---|
| [main.rs](../src/main.rs) | CLI 参数、搜索结果退出码、索引统计输出 |
| [ngram.rs](../src/ngram.rs) | 字节 gram 生成、稀疏选择、哈希及权重缓存 |
| [segment.rs](../src/segment.rs) | 索引段编码、内存映射、按键读取文件 ID 列表 |
| [index.rs](../src/index.rs) | 文件快照、构建/刷新、文档版本、跨段查询和写锁发布 |
| [git_state.rs](../src/git_state.rs) | 进程内读取 Git HEAD/tree 身份；不再获取 status 变更路径 |
| [compaction.rs](../src/compaction.rs) | 大库合并规划、有效版本过滤和流式归并 |
| [manifest.rs](../src/manifest.rs) | 二进制 manifest 编解码及活动旧 JSON 兼容 |
| [build.rs](../src/build.rs) | 有界记录排序、外排、最终编码及写入同步选择 |
| [query/literals.rs](../src/query/literals.rs) | 按选定规则从正则结构提取必需字面量组 |
| [query.rs](../src/query.rs) | 解析正则，从字面量组分别生成索引条件和行过滤字面量 |
| [search.rs](../src/search.rs) | 预算控制、候选集合运算、最终匹配和输出 |

## 2. 文件收集、编号与并行构建

文件遍历根据上次元数据快照的文件数选择执行方式：不超过 512 个文件时，使用 `ignore::WalkBuilder::build` 在当前线程完成遍历和路径排序；更大的快照和没有历史快照的首次构建使用 `build_parallel`，线程数取自 Rayon 当前线程池。候选文件匹配仍使用 Rayon，因此小仓库的串行遍历不会把匹配也限制为单线程。两条遍历路径共用 ignore 配置，包含隐藏文件，不跟随符号链接，排除 `.git` 和实际选用的索引目录。默认索引目录为 `<root>/.coderg-index`；相对 `--index-dir` 按搜索根目录解析。[collect_files](../src/index.rs)、[resolve_index_dir](../src/index.rs)

每个普通文件记录相对路径、长度和纳秒修改时间。并行路径中，每个遍历 visitor 独立收集结果，退出时只获取一次锁发布整批结果；主线程检查所有批次的错误、按总文件数预分配快照，再使用 Rayon 按路径并行排序。串行路径直接收集结果并传播错误。两条路径都完整遍历、按同一条路径比较规则排序；历史文件数只是性能提示，仓库突然增长超过阈值时也不会提前结束或漏掉新增文件。这个有序快照用于比较工作区变化；全量构建也按它分配 `u32` 文档 ID。增量修改现有文件时复用 ID，新增文件追加 ID，删除文件标记失效；全量重建会重新编号。

文件内容读取及 gram 生成由数量受预算限制的生产线程并行处理，使用 32 KiB 块并保留 23 字节重叠。根据文件前 8 KiB 是否含 NUL 判定二进制文件；二进制文件保留元数据，但 `searchable = false`，不生成 postings，也不进入正常搜索候选。[index_files](../src/index.rs)、[16/32 KiB 对照](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/chunk-32k-2026-09-08.md)

每块用 `HashSet<u64>` 去重已混合的 gram 哈希，首次插入成功后才压缩为 `u32` 并追加到 `Vec<u32>`，省掉重复 gram 的压缩以及提取结束后遍历集合收集结果的步骤；数组通过有界通道交给收集端。不同 `u64` 哈希压缩后可能成为同一个键，由后续排序或归并去重消除。连续的 `(gram, document_id)` 记录每条 8 字节；排序数组满时原地排序、去重并写临时 run。中间归并每组最多 32 个 run；最终按 gram 范围最多 4 个任务并行归并，直接编码 postings 分片及有界键元数据，再拼接 postings 并按全局每 128 键生成 lookup，省去最终原始有序 run 的写读。默认 `--build-memory-mib 256` 为提取、记录、归并和编码的主要缓冲区分配预算，全量和增量共用；文件元数据、Git 内部状态和分配器开销等不在该预算内，因此不是硬性进程 RSS 限制。索引仍只保存文件集合，不记录位置或次数。[构建预算与验证](index-build-memory-budget.md)、[4 路归并实测](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/parallel-merge-2026-09-08.md)

## 3. 字节 gram 的生成和选择

### 3.1 所有三字节片段，加较长的稀疏片段

`MIN_GRAM = 3`、`MAX_GRAM = 24`，单位都是**字节**。每个连续三字节片段都会进入索引；长度 4–24 的片段按照内部字节对权重选择一部分。[for_each_sparse_gram](../src/ngram.rs)

对于一个候选长片段，计算相邻两字节的确定性权重。仅当左右端点字节对的权重都严格大于内部字节对权重时，保留该片段。[权重](letter-frequency-weights.md)优先考虑 ASCII 空白和标点，含下划线的字节对除外。组内按英文频率估计的稀有度排序，同分时用哈希区分。

选择规则只依赖片段内部的字节，因此从查询中选出的 gram，只要确实出现在某个文件中，也会由该文件的同一生成规则产生。这是查询过滤能够复用稀疏 gram 的基础。

### 3.2 长片段优先的多片段覆盖

`covering_hashes` 保留原来最长、同长度时最后出现的 gram 作为第一个键，再增加覆盖字面量其余部分的片段。覆盖选择从左向右贪心延伸，相邻片段至少重叠两字节，使预算充足时每个 trigram 位置都被覆盖；之后按长度优先排序、按哈希去重，并限制返回键数。所有键仍由现有 gram 生成规则产生，权重、索引格式和刷新策略不变。[covering_hashes](../src/ngram.rs)

不足三字节的字面量返回空列表。例如单独的 `if` 或 `\bif\b` 当前没有可用 gram；如果整个正则中另有较长的必要字面量，仍可使用那个片段过滤。超过预算时只放弃部分必要条件，完整正则验证会排除剩余误报。覆盖阶段按长度选键，求交阶段可使用已解码的文档频率。

### 3.3 减少生成和哈希的重复计算

| 已实现策略 | 具体行为与收益 |
|---|---|
| 增量扩展哈希 | 对同一起点先计算三字节哈希，延长片段时只追加新字节，复用已有哈希状态 |
| 维护内部最大权重 | 延长片段时增量更新最大值，避免每次重新扫描所有内部字节对 |
| 提前结束扩展 | 内部最大权重一旦不小于左端点权重，更长片段也无法满足条件，立即结束该起点的扩展 |
| 字节对权重查表 | 输入长度达到 4,096 字节时，使用 `OnceLock` 延迟初始化的 65,536 项 `u64` 表；表数据约 512 KiB，进程内共享 |
| 小输入直接计算 | 不足 4,096 字节时直接计算权重，短查询无需为了查表初始化完整权重表 |
| 按需读取字节对权重 | 扩展窗口需要某个权重时才查表或计算，避免为每个文件分配长度接近文件字节数的 `Vec<u64>` |
| 紧凑哈希键 | 在块内去重之后才将 64 位哈希高低半部异或，得到 `u32` 输出与索引键 |
| 专用整数哈希器 | 块内 `u64` 集合通过 `GramHasher::write_u64` 直接使用已混合的哈希定位桶；其他 `u32` 集合/映射仍通过一次 64 位乘法扩散键的高位筛选标记 |
| 去重时直接输出 | 块内 HashSet 首次插入成功时立即压缩并追加到 Vec，避免随后遍历哈希表生成结果数组 |

实现见 [ngram.rs](../src/ngram.rs)、[哈希分布与直接输出对照实验](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/gram-extraction-2026-09-08.md)和[后置压缩对照实验](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/deferred-gram-compaction-2026-09-08.md)。32 位键可能碰撞；碰撞会合并额外文件候选，最终是否匹配仍由原正则决定。

## 4. 紧凑、不可变的索引段

lookup 使用 `CODERGL5`，postings 使用 `CODERGP6`。一个段包含 `.lookup` 与 `.postings` 两个文件，发布后内容保持不变；manifest 记录当前使用哪些段。[segment.rs](../src/segment.rs)

### 4.1 排序、分块和压缩

| 结构 | 当前编码 |
|---|---|
| lookup 头部 | 32 字节，包含 magic、键数量、块数量和块大小 |
| lookup 分块 | 每块最多 128 个有序哈希键 |
| 块目录 | 每块 16 字节：首键 `u32`、lookup 流偏移 40 位、postings 基址 40 位、条目数 `u8`、编码标记 `u8` |
| 块内键 | 首键来自目录，其余键以相邻差值的 varint 编码 |
| 单文档 posting | 文件 ID 内联到 lookup，按块选择定宽数组或 varint 描述符 |
| 多文档 posting | 首个文件 ID 用 varint，正差值按块选择位压缩或 varint。lookup 记录编码后的字节数 |
| posting 地址 | 由块基址加之前条目的编码长度推进，减少每个键单独保存完整偏移的开销 |

[lookup 编码器](../src/segment/lookup.rs)按块比较以下两种布局的字节数。键差值使用相同的 varint 编码，选择时只需比较其余部分。两种布局大小相同时保留原编码。

- 标记为 0 时沿用 `CODERGL4` 的交错布局。每个键后跟一个 varint 描述符，最低位表示类型，其余位保存文件 ID 或外部列表的字节长度。
- 标记为 1 到 33 时，块首是类型位图，每键一位，低位在前。1 表示外部列表，0 表示内联 ID。紧随其后的是按键顺序连续打包的内联 ID，位宽等于标记减一，全部 ID 为 0 时无需数据字节。位图与 ID 数组分别向上取整到整字节。剩余数据流依次写入键差值和对应的外部列表长度，首键省略差值，内联键省略长度。点查跳过未命中键的内联 ID，只累加外部列表长度。

旧目录的条目数最多为 128，高字节始终为 0。新版复用这一字节记录编码标记，目录大小和 postings 内容保持不变。增量更新和合并可以读取混合版本，显式全量重建可转换所有旧段。

写入时流式消费已排序记录，单个 posting 的编码缓冲限制为 64 KiB；lookup 的目录和正文使用独立文件游标写入，不保留整个目录。40 位偏移字段可表示的范围小于 1 TiB，写入时会检查上限。[segment::write_sorted](../src/segment.rs)

[倒排列表编码器](../src/segment/posting.rs)每次处理 16 个差值。对完整块，设 `w` 为最大差值减一后的有效位数。仅当 `2 + 2 × w` 字节严格小于原 varint 长度时，才写入标记字节 0、位宽字节和按低位优先拼接的 16 个“差值减一”。例如连续 16 个差值均为 1 时，整块只占两个字节。其余块和不足 16 个差值的尾部保留原 varint 字节，无需额外标记。

首个 ID 可以为 0，后续差值只能为正，因此 0 只在首个 ID 之后的差值起始位置表示块头。查询和合并共用流式解码器。只读取每块 16 个差值的 `CODERGP6`，lookup 仍按 128 个键分块。全量重建会重新编码所有列表，增量写入和合并只编码新段。

### 4.2 mmap 与局部解码

lookup 和 postings 使用只读内存映射。查询先在块目录二分定位，再顺序解码目标块内的键；遇到大于目标的键就结束。仅命中目标键时才解码对应的文件 ID 列表，单文档内联项直接返回。[Segment::postings](../src/segment.rs)

加载时检查 magic、头部、块目录和边界；读取条目时继续检查偏移、varint 和整数溢出。mmap 复用文件系统页缓存，但返回的 postings 和候选集合仍会分配内存，索引读取不是全程零分配。

当前 `manifest.bin` 使用 `CDRGMF02` 格式头、20 字节校验和及 bincode 2 小端定长编码。
Unix 下查询通过 mmap 访问记录，需要更新时再完整解码。旧索引需要重建。
倒排列表的编码版本独立于索引逻辑版本和 manifest 版本。[格式说明](manifest-format.md)

写入段文件和 manifest 时，先写临时文件、flush，再 rename 到目标路径；Windows 下替换已有目标前会先删除目标。构建/增量更新先发布段，再更新引用它的 manifest。[manifest 写入](../src/index.rs)

## 5. 正则字面量、忽略大小写与查询预算

### 5.1 从正则结构提取必要条件

普通正则使用 `regex-syntax` 解析成 HIR。解析器配置与搜索使用的字节正则相适配，应用大小写和多行锚点选项，并允许显式的非 UTF-8 字节模式。[search_plan](../src/query.rs)

[`plan_with`](../src/query.rs) 接受有序的规则列表。搜索入口 `search_plan` 使用
[`DEFAULT_RULES`](../src/query/literals.rs)，每个必需节点都按下列顺序处理。
内部测试可以单独选择规则。空列表仍校验正则语法，文件和行都交给原正则验证。

| 规则 | 作用 |
| --- | --- |
| `Prefix` | 提取当前表达式的前缀 |
| `Suffix` | 提取当前表达式的后缀 |
| `ConcatWindows` | 对拼接中连续三个 HIR 节点的窗口应用已选的前缀、后缀规则 |
| `RequiredParts` | 用原规则列表递归处理拼接项、捕获组和至少重复一次的子表达式 |
| `InteriorAlternation` | 尚无可用条件时，分别分析每条分支，全部覆盖才保留并集 |

后三项决定在哪里提取字面量。若未选前缀和后缀，它们不会自行启用提取器。
规则顺序会影响预算分配和回退时机。所有组合都必须保留真实匹配。

#### 提取与合并的约束

1. 可选重复或单独的 alternation 分支不会被递归当成必需条件。完整表达式提取出的安全变体并集仍可使用。
2. 第一遍的单字符类上限为 16，字面量组合上限为 128，只保留所有分支都至少有三字节的字面量组。整条查询没有可用组时，再以相同规则和 128 / 128 上限重试。带引号设备名的 12 种组合会在第一遍保留。
3. 去掉被更完整字面量组包含的条件。包含关系必须对较强组的每个分支成立。装饰器查询最终保留 `@torch.` / `@pytest.`，不会拼接名称字符类形成 106 个变体。
4. 每个保留的字面量通过 `covering_hashes` 选键，保留其分支内的完整 AND 条件。各分支构成 OR，各必要组之间构成 AND。同组内按实际 key 集合删除被较宽分支包含的较严分支。

没有完整可用字面量的条件会被放弃。只要一组中有替代项无法产生 gram，这一组就不能作为必要过滤条件使用。[required_literal_groups](../src/query/literals.rs)

`-F` 且大小写敏感时，直接对固定字符串选择多个覆盖 gram，各键分别构成必要条件，省去 HIR 提取流程。最终验证仍使用转义后的正则。`-F -i` 使用转义后的表达式走大小写变体规划。[fixed_strategy](../src/query.rs)

### 5.2 忽略大小写复用原始字节索引

索引保留源文件的原始大小写。`-i` 的 Unicode 大小写变体与其他小字符类共享 128 的整体组合预算；第一遍限制每个字符类最多 16 种取值，没有可用条件时再放宽到 128。拼接窗口让长标识符可以使用局部必要片段，减少一次展开整个标识符全部组合的需求。

这里没有增加一份全小写索引，也没有把 Unicode 匹配降为 ASCII 转小写。测试覆盖 ASCII 大小写组合、`ſ`、`K`、希腊 sigma、可选分支和混合的内联大小写选项。[query 测试](../src/query.rs)、[CLI 测试](../tests/cli.rs#L52)

### 5.3 小规模提取与 128 键查询预算

| 参数 | 当前值 | 限制对象 |
|---|---:|---|
| `MAX_INITIAL_CLASS_VARIANTS` | 16 | 第一遍单个字符类的取值数量上限 |
| `MAX_LITERAL_VARIANTS` | 128 | 两遍均使用的整体组合上限，也是没有可用条件时的字符类回退上限 |
| `MAX_INDEX_LOOKUPS` | 128 | 一条查询实际读取的不同索引哈希键数量 |
| 条件组数量上限 | 128 | 当前复用 `MAX_INDEX_LOOKUPS`，限制最多生成多少组过滤条件 |

这几个数不代表只保留前 128 个候选文件。变体数、不同哈希键数、段内读取次数、候选文件数是不同指标：一个查询键可能要读取多个段，多个变体也可能合并为同一个键。

整体组合预算恢复为 128，实际查询键上限仍为 128；历史依据及实验限制见[决策记录](decisions/2026-09-07-case-insensitive-index-budget.md)。当前分支表示与执行顺序已经改变，不能直接套用原预算实验的性能结论。

### 5.4 保留分支覆盖，并安全跳过无效查表

每个字面量分支内部的 gram 求交，再对分支求并集。预算充足时，`(A ∩ B) ∪ (C ∩ D)` 保持原结构，仅含 A、D 的文件不能通过这一组。独立必要组之间仍求交，无需展开跨组的笛卡尔积。[覆盖设计与验证](query-covering.md)

```text
分支 A：posting(A1) ∩ posting(A2) ∩ …
分支 B：posting(B1) ∩ posting(B2) ∩ …
该组候选：分支 A ∪ 分支 B ∪ …
最终候选：各必要组候选的交集
```

若各组都只有一个分支且不同键总数不超过 128，则在每个段内分批求交，每批最多 8 个键，列表按文档数从小到大处理。仅对交集检查文件版本。见[查询执行和实测](search-and-indexing.md#查询执行的变化)。

其他情况按键缓存已解码的 postings。先为每组读取所有分支的首个 gram，建立完整初筛；新键会超出 128 时跳过整组。随后细化各分支，预算不足时放弃未读的 AND 条件，保留分支已有候选。两阶段都不会因预算不足丢掉 OR 分支。[intersect_postings](../src/search.rs)

组内并集和全局候选使用 `BTreeSet`，分支内候选通过已排序 posting 的二分查找求交。已被其他分支接纳的文件不重复验证，分支清空时停止后续查键；整组已接纳全部当前候选时停止其他分支。若没有任何完整初筛条件，就扫描全部 `active && searchable` 文档。**已证明为空的候选集**会直接产生无匹配结果，不会触发全扫描。

分支优先级按新增 key 数、首个 posting 的文件数排序；分支内部先使用已缓存且文件数更少的 posting。未知 key 保持原覆盖顺序，尚未实现解码前的全局成本估算，也没有“候选占比达到某个百分比就改为全扫描”的自适应阈值。

## 6. 文档版本、按规模维护和 Git 身份

### 6.1 查询只接受当前版本

manifest 为每个文档保存 `active`、`searchable` 和当前 `segment_id`。查询相关键在
各段的 posting 时，过滤失效、不可搜索及已归属其他段的版本，再合并候选 ID。
这个查询算法没有因分代变化；多段查询只读相关键，不扫描整个索引。
[DiskIndex::postings](../src/index.rs) 与最终正则验证共同保证不会复活旧版本。

### 6.2 正常更新和回退都比较完整有效快照

Git 身份通过 libgit2 读取；不再用 Git status 的路径集合排除文件，也不切换树缓存。
刷新收集完整路径、长度、mtime 快照，与上次索引的有效状态比较，包含未提交文件。
因此先提交 X 的修改、再未提交地修改 Y 时，X 和 Y 都会更新。

修改复用 ID，新增追加 ID，删除标记 inactive；待读取文件集中生成一个增量段。
仅删除时可只更新 manifest，文本/二进制属性在读取后更新。回退到 B 中曾有的内容
也重新索引，不额外对比 B。所谓与当前 M 做 diff 必须包含 B 中未被覆盖的文件。

### 6.3 未变化时复用，发布前重新检查

| 情况 | 当前处理 |
|---|---|
| 身份与完整文件快照都未变 | 不取得写锁，不写索引，不自动维护多段索引 |
| 已索引内容随后提交，或只有身份变化 | 更新 HEAD/tree 和 generation，复用所有段 |
| 文件快照变化，包括回退 | 根据相对当前有效快照的差异更新，再按 B 大小选择维护 |
| 等待写锁期间其他进程已发布 | 重新加载索引并扫描；已刷新则复用新快照 |
| manifest 未变 | 复用锁前扫描结果，避免再次遍历 |
| 无 Git 仓库 | 使用相同文件快照更新规则 |

文件扫描仍完整执行；没有每次重新计算全部内容哈希。仅 mtime 变化可能造成多余增量，
长度和 mtime 均不变的内容替换可能漏检。512 文件以下串行遍历和 visitor 批次收集继续保留，
详见[刷新路径优化](refresh-path-optimization.md)。

### 6.4 小库 8 MiB 重建，大库 25% 合并

| 模式 | 普通更新 | 自动维护 |
|---|---|---|
| 更新前 B < 32 MiB | 追加变化文件的增量段，不自动合并或移除失效增量引用 | 累计增量 lookup + postings 达到 8 MiB（含本次新增段）时，从当前源码重建一个 B |
| 更新前 B ≥ 32 MiB | 追加 M，移除已完全失效的 M 段引用 | M 达到 `max(ceil(B × 25%), 8 MiB)` 时合并 B+M；否则 M 超 8 段时尝试有预算的小合并 |

小库累计量包括引用增量段中的过期版本，不含 B、manifest、未引用旧文件；它没有
额外段数上限，也不按 64 文件/20% 的旧条件重建。大库 M 统计的是清理失效引用后
仍需访问的段。模式只按 B 的字节数选择，不能用源码或 B+M 大小判断。

M 小合并最多选 4 个同量级输入，总计不超过 32 MiB；自动维护每次内容刷新最多一次。
合并使用 [segment 游标](../src/segment.rs) 过滤旧版本并流式归并，跳过源码读取和 gram
提取；它仍要遍历并写出参与段的全部有效记录。每批最多 32 个游标，过多旧 M 先缩减。
完整规划边界、重建与合并区别见[最终维护设计](generational-index-refresh.md)。

### 6.5 写锁、缓存发布与显式维护

构建、刷新和实际 compact 共用 OS 写锁，发布前完成不可变段，原子替换 manifest。
小库增量、8 MiB 重建和身份推进使用 flush + 原子替换，不逐文件 `sync_all`；
系统崩溃后该缓存可能需要重建。小库重建跨过 32 MiB 时同步最终 B 和 manifest。
大库更新、显式 index 和 compact 保留文件同步，Unix 下也同步相关目录。
无变化查询不等待写锁；需要刷新的查询会等待维护完成。

`compact` 对小库合并全部有效段为一个 B，对大库只合并 M；支持 `--dry-run` 和
`--json`，不提供 `--full`。从源码强制重建用 `index`。旧段暂不物理删除，
历史树缓存也不再写入或使用；磁盘回收和锁外维护仍未实现。

默认 `stats` 增加 B/M 字节、段数、`generational` 和维护提示；小库 M 字段表示累计增量。
`stats --json` 仍导出完整 manifest，`compact --json` 导出合并摘要。

## 7. 最终匹配与输出路径

候选文件使用 Rayon 并行读取，通过 `map_init` 为各执行任务克隆已编译的 `regex::bytes::Regex`，避免逐行匹配反复竞争同一份搜索缓存。普通模式和 `-c` 读取整个候选文件，`-l` 分块读取，保留跨缓冲区的未完成行。[match_candidates](../src/search.rs)

区分大小写的固定字符串可以直接用于行预过滤。正则查询从必需字面量组中挑出只有一个分支的组，选择其中最长的字面量。字面量至少要有 3 字节且不能包含 LF。查询只构造一次 `memchr::memmem::Finder`，由它根据平台和模式选择 SIMD 字节对等查找策略。搜索跳过首次出现该字面量之前的完整行。连续四次跳过的字节数都小于 64 时，当前文件余下部分恢复逐行匹配。[search_plan](../src/query.rs) 和 [probe](../src/search.rs)

普通模式使用 `memchr_iter` 统计跳过的 LF 来维护行号。正则只接收去掉 LF 的当前行，保留 CR；空文件和末尾 LF 后的位置不视为额外行。每行只需判断是否命中，不枚举行内全部匹配，也不再建立全文件行起点数组或用 `BTreeSet` 去重。`-m N` 按每个文件累计的匹配行数限制后续处理。[match_file](../src/search.rs)

`-l` 和 `-c` 跳过完整匹配行字符串的生成，分别输出文件名和匹配行数。`-l` 在每个文件的第一个匹配行处停止；普通模式会先收集匹配行字符串，全部候选处理完成后按文档 ID 顺序输出。新文件的 ID 在增量时追加，因此不能把输出顺序一概理解为路径字典序。

这一路径的成本随着候选文件大小、匹配次数及输出行数增加。索引有效时减少的是进入这条路径的文件，已经确认需要输出的匹配行仍要处理。

[按行匹配的 vLLM 对照](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/line-matching-2026-09-09.md)中，30 项查询全部与 rg 输出一致；TODO 注释查询的 no-refresh 延迟由 90.75 降到 14.22 ms，数字查询减少约 29%，普通固定字符串基本持平。大量输出的数字和空行查询在 no-refresh 模式下仍慢于 rg。

## 8. 当前边界、回退与暂缓策略

| 情况 | 当前行为或状态 |
|---|---|
| 索引不存在、版本不符或加载失败 | 默认搜索尝试构建；`--no-refresh` 直接报错。后续读取 postings 时发生的错误会传播，不保证自动修复所有损坏 |
| 无完整可用字面量，或全部条件因预算被跳过 | 扫描当前索引中所有有效、可搜索文件 |
| 已有部分完整过滤条件，后续条件超预算 | 保留已有过滤，跳过超预算整组 |
| 候选交集为空 | 不读取候选文件，返回无匹配 |
| `--no-refresh` | 使用现有索引筛选，但读取的是文件当前内容；内容变化可能使旧候选漏掉新匹配，文件删除也可能造成读取错误 |
| 元数据未反映内容变化 | 相同长度和 mtime 的内容替换可能不触发刷新；当前不是按内容哈希验证新鲜度 |
| `\s`、锚点和空匹配 | 最终正则作用于每个实际文本行，不跨 LF，不产生空文件或末尾换行后的虚拟行 |
| 两字节向三字节扩展 | **已实验、暂缓采用**。用户认为候选仍多，当前正式代码未加入扩展路径、相应环境变量或额外预算 |

此前 vLLM 校验记录的两处差异已由按行验证修正：`async\s+def\s+\w+` 不再跨越换行；`^[ \t]*$` 不再匹配文件末尾换行后的虚拟行及空文件位置。即使模式包含 `(?s)`，也只能匹配当前行；目前不提供跨行搜索选项。历史报告中的[复核证据](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/data/vllm-regex-suite-2026-09-07/parity-diagnostics.json)保留为修改前的记录。

两字节扩展的[实验报告](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/vllm-short-expansion-2026-09-07.md)及原型继续保留作为研究记录。该方案枚举相邻字节、取多个三字节 posting 的并集，实验收益不改变“暂缓采用”的当前决策。

## 9. 构建配置、测试与测量依据

release profile 使用 thin LTO、`codegen-units = 1` 和 strip。profiling profile 继承 release 优化，保留调试信息且不 strip，便于采样定位。这些是构建设置，没有对每个选项单独给出性能归因。[Cargo.toml](../Cargo.toml)

| 验证入口 | 当前覆盖 |
|---|---|
| `src/ngram.rs` 单测 | 查询选择的 gram 存在于匹配文档；短片段回退；增量最大值选择和查表与原算法一致 |
| `src/segment.rs` 单测 | posting varint、内联 ID、跨块 lookup 读写往返 |
| `src/query.rs` 单测 | 前后缀、分支、大小写变体、Unicode、可选/重复结构和字节模式的过滤保守性 |
| `src/search.rs` 单测 | 按行匹配、空行/EOF、CRLF、锚点、计数及提前停止；组内并集/组间交集；重复键缓存；预算不能截断替代列表；无过滤时全扫描 |
| `src/index.rs` 单测 | 串行与并行快照一致；陈旧文件数提示下仍完整发现 600 个新增文件；隐藏文件、忽略规则、索引目录排除、符号链接及遍历错误 |
| [tests/cli.rs](../tests/cli.rs) | 构建、更新、删除、无字面量查询、大小写查询与直接正则匹配一致；跨目录新增、重命名、忽略规则变更及无变化时不写 manifest |
| [tests/git_incremental.rs](../tests/git_incremental.rs) | 增量追加、身份推进、无树缓存的回退差异更新，以及回退后的继续修改 |
| [tests/generational.rs](../tests/generational.rs) | 8 MiB 当次重建、超过旧段数/文件数阈值不重建、删除/恢复/二进制转换、并发与合并失败 |
| [history_updates.rs](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/data/legacy-harness-2026-09-22/history_updates.rs) | 真实 first-parent 历史、回退、每步维护日志/B/M/耗时及 rg 输出对照 |
| [compare_rg.rs](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/data/legacy-harness-2026-09-22/compare_rg.rs) | 固定字符串、文件列表输出的进程级对比；生成语料时另测增量、提交推进和回退 |
| [regex_suite.py](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/data/legacy-harness-2026-09-22/regex_suite.py) | 常见正则的完整输出校验、默认/no-refresh/rg 随机交错计时及可选 RSS 测量 |

最终维护实现通过 74 项测试、`cargo fmt --check` 与 clippy（`-D warnings`）。
当前三档真实提交数据如下，单位 ms，为各类事件中位数；单次事件按实测值列出。

| 仓库 | 普通增量，无维护 | 触发维护 |
|---|---:|---|
| viberwhisper | 9.76（98 次） | 重建 23.48（1 次）；另有 1 次元数据推进 |
| whisper.cpp | 21.91（97 次） | 重建 204.94（3 次） |
| vLLM | 62.60（55 次） | M 合并 75.74（44 次）；B+M 合并 885.15（1 次） |

[完整报告](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/size-tiers-2026-09-10.md) 分别列出相同普通提交的旧版对照、
P95、B/M 体积、段数、触发提交及独立 rg 查询。回退数据未混入前进样本。
下面的正则和构建数字是历史版本证据，不是本次维护改动的独立收益。

2026-09-07 的历史正则 benchmark 使用 vLLM 6,835 个文本文件、82.38 MiB，Apple M5 / 24 GiB，release、热缓存、每项 3 次预热和 31 次计时。30 个查询中 28 个与 rg 输出一致；这些查询的中位数等权平均为默认 47.75 ms、no-refresh 31.07 ms、rg 71.55 ms。全部 30 项输出与修改前相同，两项既有语义差异未计入性能汇总。[完整报告与原始样本](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/vllm-memory-2026-09-07.md)

2026-09-07 的数据结构优化将同一语料的全量建索引峰值 RSS 中位数从 2,082.70 MiB 降至 517.70 MiB（减少 75.1%），耗时中位数从 2.478 秒降至 0.743 秒。整个索引目录仍为 66.40 MiB，lookup 和 postings 字节内容与原版一致。耗时各测 5 次，RSS 各另测 3 次；当时仍保存全语料关联记录。[历史构建内存优化与证据](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/vllm-memory-2026-09-07.md)。2026-09-08 加入的默认 256 MiB 预算与外排结果见[新 bench](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/build-memory-budget-2026-09-08.md)。

这些历史数据是当时整条处理路径的测量，不是本文各项优化的独立消融结果。索引构建成本单独记录；`stats` 的 `index bytes` 只包含当前 manifest 和它引用的段，不包含所有历史段及树缓存文件，也不同于进程 RSS。[stats](../src/index.rs)

复核常用入口：

```sh
cargo test --locked
cargo bench --bench suite
```

查询预算的详细比较见[128 / 128 决策记录](decisions/2026-09-07-case-insensitive-index-budget.md)；需要完整匹配行输出及正则覆盖时使用 [统一 Rust benchmark](../benches/README.md)，具体参数见[测试报告](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/vllm-regex-suite-2026-09-07.md)。

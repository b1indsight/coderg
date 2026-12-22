# 按覆盖文件数过滤高频 Gram

**目标**

- 建索引时，某个 Gram 哈希键覆盖的不同文件数严格超过阈值 T，就不写该键的查找表条目和倒排列表。同一文件重复出现只计一次。
- 查询时，跳过建索引时省略的键，用其余条件缩小候选，再对原文件运行完整匹配。测量索引净节省、构建成本和查询代价，要求搜索结果不变。

## 方案

按不可变段统计文件数。单段全量构建覆盖整个语料。增量段单独计数，跨段总数超限的键可能保留到合并时再过滤。T = max(32, floor(N / 4))，N 是本次仓库快照纳入索引流程的文件总数（含随后判为不可搜索的文件）。增量写入也用整个快照的文件数。32 的下限避免小项目中偶尔出现的键触发全扫描。参见[阈值实验](../gram-frequency-benchmark.md)。

### 验收示例

在空目录中准备单段语料。以下例子中 N = 34，T = 32。

```sh
mkdir corpus
for i in $(seq 1 32); do echo 'pub fn fn' > "corpus/$i.rs"; done
echo 'pub XYZ' > corpus/hit.rs
echo 'XYZ' > corpus/other.rs
coderg search -l 'pub.*XYZ' corpus
coderg search -l 'pub' corpus
coderg search -l 'pub|XYZ' corpus
coderg search -l 'fn ' corpus
```

- 基线保存 pub 的 33 个文件 ID。实验版的查找表和倒排数据中都没有 pub。三个字节的 `fn ` 恰好覆盖 32 个文件，仍须保留。同一文件重复出现的键只占一个 ID。
- 第一条查询跳过 pub，以 XYZ 选出两个文件，最终只返回 hit.rs。第二条没有可用键，验证该段全部可搜索文件并返回 33 个。第三条保留两个分支的可能命中，返回 34 个。第四条返回 32 个。
- 再加入含 pub 的增量文件，验证旧段省略、新段保留时，合并前后都能找到新旧匹配。覆盖删除、替换、历史快照、空段及全部键均被过滤的段。

对应[命令行测试](../../tests/cli.rs)中的 `omitted_terms_preserve_alternatives_and_survive_compaction`、[内存和外排边界测试](../../src/build.rs)以及[历史快照测试](../../tests/commit_snapshots.rs)。

### 跨模块契约和行为

沿用[分段索引](../generational-index-refresh.md)和[查询覆盖](../query-covering.md)的职责划分。

- build 提供按键和文件 ID 排序、去重的记录。segment 统一处理内存排序、外排分区和合并输出，超限时丢弃该键全部记录，计数和偏移只包含实际写入的键。限制暂存空间，避免按最长列表分配内存。
- segment 在 lookup 文件中为有省略的段保存布隆过滤器，只记录共享位，不保存被省略的键值或文件 ID。先查实际条目。查不到且过滤器可能命中时按省略处理，确定未命中才判为空。误判只会扩大候选。过滤器损坏或截断时拒绝使用该段，通过校验和与长度检查保护回退语义。
- compaction 合并同规格过滤器，并对合并后的活跃记录重新应用阈值。任一输入可能省略的键都不能发布残缺列表，输出继续标为可能省略。删除后降频的键在从源文件重建时恢复精确计数。统计过滤器饱和造成的额外扫描。
- index 负责按段求交、活跃版本过滤和排序。省略的键不限制该段，确定不存在的必要键排除该段。单键接口对省略段返回该段所有活跃可搜索文件，因此 search 原有分支求并、预算和全文验证逻辑仍可使用。此时返回的是候选超集。
- 更新 lookup 格式标识和[索引版本](../manifest-format.md)，旧索引按现有机制重建。阈值对比各自从相同语料新建索引。

```rust
// Segment lookup distinguishes an omitted constraint from an empty list.
// None is omitted, Some(vec![]) is absent.
fn candidates(&self, key: GramHash) -> Result<Option<Vec<u32>>>
// DiskIndex returns sorted live candidates, including fallback documents.
fn postings_all(&self, keys: &[GramHash]) -> Result<Vec<u32>>
```

### 效果判定

用[基准套件](../../benches/README.md)中可用的真实项目和上述边界语料，对比未过滤基线与多个文件比例（10%、25%、50%）。固定语料版本、构建预算和查询集。记录省略键数、lookup 与 postings 字节、过滤器开销、总索引大小、构建耗时和峰值 RSS。交替跑热查询，比较候选文件数、验证字节、延迟中位数和 p95，单列纯高频、混合、缺键和分支查询。核对基线与 rg 输出，报告节省空间对应的查询回退和建议阈值。

### 其他方案

- 仅在查询时跳过长列表无法缩小索引，编码长度也不能准确表示文件数。
- 直接删除且把缺键视为空会漏搜。把所有缺键都当作省略会让真正不存在的键也触发扫描。布隆过滤器需要额外空间，但保留了大部分缺键快速排除能力，实际误判代价需要实测。
- 对每次增量更新都按全库实时频率过滤，需要维护跨版本计数并改写旧段。按段过滤保留不可变段复用，代价是分散在多个小段的高频键可能延后过滤。

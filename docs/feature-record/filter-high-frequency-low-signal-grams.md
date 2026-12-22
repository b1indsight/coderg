# 查询时跳过区分度低的高频 Gram

**目标**

在同一索引段内，如果一个必要 Gram 已把候选缩到一个文件，尝试省去其他长倒排列表的解码。验证节省的解码成本能否抵消额外的文件读取。保留完整的文件内容验证、结果顺序和现有索引格式。本轮只测纯合取查询，不改变建索引、单键搜索或分支执行器。

## 方案

### 验收示例

在空目录里准备一个独立语料，首次搜索建好索引后重复搜索。

```sh
mkdir corpus
for i in $(seq 1 4096); do echo 'pub fn' > "corpus/$i.rs"; done
echo 'pub XYZ' > corpus/hit.rs
coderg search -l 'pub.*XYZ' corpus
```

新旧版本都应只返回 hit.rs。确认查询计划包含 pub 和 XYZ 两个必要键。在单段且 XYZ 为内联单文件键时，当前版本解码 pub 的完整列表，新版本应跳过它。另用仅含 XYZ 的 hit.rs 重建，预期完整验证排除该文件，输出为空。单独搜 pub 仍应返回全部包含它的文件。

### 跨模块契约和行为

沿用[查询覆盖](../query-covering.md)的预算与分支逻辑。search 只对完整合取调用候选接口，并继续对文件运行原始匹配器。index 负责段内筛选、活跃版本检查与排序。segment 负责解析并校验范围，允许 index 延迟解码，保留精确读取路径。

```rust
// DiskIndex: a sorted superset of live matches for required keys.
fn candidates_all(&self, keys: &[GramHash]) -> Result<Vec<u32>>
// Segment: None means absent. The borrowed view owns decoding.
fn lookup(&self, key: GramHash) -> Result<Option<PostingRef<'_>>>
enum PostingRef<'a> { Inline(u32), Encoded(&'a [u8]) }
```

在原有批次内先查描述符。缺键仍直接排除该段。优先使用内联键，若段内只剩一个候选，允许跳过编码长度至少 128 字节的列表。这个试验阈值以解码规模近似频率，压缩率和历史版本会影响估计。无选择性锚点时保留完整求交。跳过的列表最多多留一个候选文件每段，其内容损坏也不会在本次查询中被探测。实际读取时的错误继续上报。无需迁移或重建索引。

### 效果判定

对同一版本语料、相同索引和查询交替测量基线与实验版。覆盖上述命中和未命中、大文件误候选、全高频、单键、正则分支及多段更新删除。结合[现有基准](../../benches/README.md)可用的真实项目，核对输出与基线和 rg 一致，记录跳过的列表及字节、实际验证文件数和字节、重复热查询中位数和 p95。若只减少解码量但延迟无改善，或额外读文件造成明显回退，报告负结果并保留原默认行为。

### 其他方案

- 继续解码后按文件数排序能精确求交，但已支付长列表的解码成本。
- 建索引时删除高频键需要区分缺失与省略，还要处理跨段频率变化和全高频查询回退。本轮先隔离查询收益，放弃索引空间节省。

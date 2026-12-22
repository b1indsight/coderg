# 构建索引时减少同一文件的重复 key

**目标**：减少重复内容的 gram 哈希计算，以及进入排序和外部归并的重复
`(key, doc_id)` 记录。保持索引格式、查询行为和构建内存预算不变。不同文件即使内容相同也各自保留 posting。

## 验收示例

在空目录生成两个源码文件。函数名各不相同，函数体共享标识符。每个文件都会跨越多个 32 KiB 读取窗口。

```sh
mkdir corpus
python3 - <<'PYTHON'
from pathlib import Path
for name in ("one", "two"):
    Path(f"corpus/{name}.rs").write_text("".join(
        f"fn {name}_{i}() -> usize {{ shared_value() + {i} }}\n"
        for i in range(2000)
    ))
PYTHON
coderg index corpus
coderg search -l -F shared_value corpus
coderg search -l -F one_1999 corpus
```

第一个查询应返回两个文件，第二个只返回 `one.rs`。通过提取入口观察构建工作量：

- 当前每个窗口都会输出 `sha` 的 key。集合未满时，每个文件只提交一次该 key，
  后续窗口新增的 key 全部保留。每个非首窗口省去重叠区内 21 个三元组的重复哈希。
- 将标识符置于首个窗口末尾，使其横跨边界，搜索仍应命中。让不同 key 超过缓存容量后，
  允许重复记录再次进入排序，但最终每个 key 的文档集合必须与原实现一致。

## 模块契约与数据流

[普通文件](../../src/index.rs#L544)、[Git blob 和缓存内容](../../src/index/snapshots/content.rs#L124)
共用 `index::hash_reader_chunks`。该入口为每个输入创建独立状态，继续由
`read_chunks` 负责二进制判断、重叠和读错误处理。保留空批次通知，避免把可搜索的短文件误判为二进制。
取消和读取失败沿现有路径返回。

提议用以下文件级接口替换[每块独立提取](../../src/ngram.rs#L56)，由 ngram 管理重复判定：

```rust
pub(crate) struct DocumentHashes {
    retained: usize,
    seen: HashSet<u64, GramBuildHasher>,
}

impl DocumentHashes {
    pub(crate) fn new() -> Self;
    pub(crate) fn hashes_for_chunk(&mut self, bytes: &[u8]) -> Vec<GramHash>;
}
```

按顺序输入同一文件的窗口。首块没有重叠，后续块的前 23 字节已由上一块处理。
提取时跳过完全落在重叠区内的 gram 的哈希计算，仍要枚举从重叠区延伸至新字节的 gram，
保留原有选择规则。查询继续处理完整输入。

对其余 gram 仍需计算哈希。用有容量上限的精确集合跨块复用已见的 64 位哈希，
命中时省去压缩和输出。满时可清空复用，遗漏去重机会只会增加后续工作。
集合按需分配，容量计入[每个工作线程的现有预算](../../src/build.rs#L19)，避免扩容时新旧表同时占用超出预算。
[构建器](../../src/build.rs)继续按压缩后的 key 和文档 ID 排序、归并去重，覆盖缓存清空和压缩碰撞。
不改变通道、段编码或查询接口，无需重建旧索引。

实现时同步更新[构建预算说明](../index-build-memory-budget.md)和[提取流程](../implemented-optimizations.md)。
以真实源码的端到端构建耗时为主要依据，同时覆盖局部重复和低重复大文件。用相同配置比较哈希计算次数、排序输入记录数、
外排临时写入量、构建耗时与峰值内存。分别验证内存排序和强制外排结果，检查普通源码和小文件的额外开销。仅减少记录数不足以证明构建提速。

## 取舍

- 仅保留块内去重会让跨块重复记录一直流到排序阶段。
- 无上限的文件级集合会让内存随文件中的不同 key 数增长。有限集合接受部分重复记录，以保持流式处理。
- 源码中标识符和语法结构可以反复出现，整块内容却很少相同。保存和比较相邻窗口需要额外拷贝，也无法利用局部重复。
- 概率过滤器的误判可能丢失首次出现的 key，导致搜索漏报。

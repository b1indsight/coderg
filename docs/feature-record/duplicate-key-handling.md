# 构建索引时减少同一文件的重复 key

**目标**：减少重复内容的 gram 哈希计算，以及进入排序和外部归并的重复
`(key, doc_id)` 记录。保持索引格式、查询行为和构建内存预算不变。不同文件即使内容相同也各自保留 posting。

## 验收示例

在空目录中准备两个相同的文件。每个文件包含四个完整的 32 KiB 读取窗口，相邻窗口重叠 23 字节。
第二个窗口含有独有内容，第三和第四个窗口完全相同。

```sh
mkdir corpus
python3 - <<'PY'
from pathlib import Path
stride = 32768 - 23
data = bytearray(b"a" * (32768 + 3 * stride))
data[40000:40006] = b"needle"
for name in ("one.txt", "two.txt"):
    Path("corpus", name).write_bytes(data)
PY
coderg index corpus
coderg search -l -F needle corpus
```

预期搜索仍返回两个文件，顺序不限。通过现有提取入口观察每个文件的输出批次和 gram 枚举次数：

- 当前四个窗口各枚举一次，均输出 `aaa` 的 key。优化后仅前三个窗口需要枚举，第四个与第三个逐字节相同。
  在这个小键集内，每个文件只向构建器提交一次 `aaa` 的 key，第二个窗口新增的 key 全部保留。
- 把目标串移到跨越首个窗口末尾的位置，两个文件仍应命中。让不同 key 超过缓存容量后，
  允许重复记录再次进入排序，但最终每个 key 的文档集合必须与原实现一致。

## 模块契约与数据流

[普通文件](../../src/index.rs#L544)、[Git blob 和缓存内容](../../src/index/snapshots/content.rs#L124)
共用 `index::hash_reader_chunks`。该入口为每个输入创建独立状态，继续由
`read_chunks` 负责二进制判断、重叠和读错误处理。保留空批次通知，避免把可搜索的短文件误判为二进制。
取消和读取失败沿现有路径返回。

提议用以下文件级接口替换[每块独立提取](../../src/ngram.rs#L56)，由 ngram 管理重复判定：

```rust
pub(crate) struct DocumentHashes {
    previous: Vec<u8>,
    seen: HashSet<u64, GramBuildHasher>,
}

impl DocumentHashes {
    pub(crate) fn new() -> Self;
    pub(crate) fn hashes_for_chunk(&mut self, bytes: &[u8]) -> Vec<GramHash>;
}
```

只在完整窗口字节相同时跳过枚举。其余窗口沿用现有 gram 规则，用有容量上限的精确集合跨块复用已见的
64 位哈希，命中时省去压缩和输出。满时可清空复用，遗漏去重机会只会增加后续工作。
小文件按需分配，避免为单块文件保存无用副本。将窗口副本和集合容量计入
[每个工作线程的现有预算](../../src/build.rs#L19)，避免扩容时新旧表同时占用超出预算。
[构建器](../../src/build.rs)继续按压缩后的 key 和文档 ID 排序、归并去重，覆盖缓存清空和压缩碰撞。
不改变通道、段编码或查询接口，无需重建旧索引。

实现时同步更新[构建预算说明](../index-build-memory-budget.md)和[提取流程](../implemented-optimizations.md)。
用相同配置对比重复窗口、局部重复、低重复大文件和真实源码，观察哈希枚举次数、排序输入记录数、
外排临时写入量、构建耗时与峰值内存。分别验证内存排序和强制外排结果，检查普通源码和小文件的额外开销。

## 取舍

- 仅保留块内去重会让跨块重复记录一直流到排序阶段。
- 无上限的文件级集合会让内存随文件中的不同 key 数增长。有限集合接受部分重复记录，以保持流式处理。
- 单靠概率过滤器或窗口指纹跳过输入可能丢失首次出现的 key，导致搜索漏报。精确比较需要额外的窗口存储和比较时间。

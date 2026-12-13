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

## 复测方法

在 macOS arm64 上用 `cargo build --release --locked` 编译基线 `37c0c72` 和本次修改。
分别在两个空目录中用以下 Python 代码生成约 3.28 GB 的合成数据。
两次分别取 (n, repeats) 为 (2048, 80000) 和 (256, 640000)。

```python
from pathlib import Path

for i in range(n):
    Path(f'f{i}.rs').write_text(f'fn run_{i}() {{\n' + '    process(value);\n' * repeats + '}\n')
Path('hits.rs').write_text('let x = rare_handler(arg);\nreturn legacy_hook(x);\n')
```

用基线版本执行一次 `coderg index DIR`，两个版本共享索引。对上面的表达式执行
`coderg search PATTERN DIR` 和 `coderg search --no-refresh PATTERN DIR`。
每种模式各预热一次，再交替交换执行顺序测 7 轮。用 Python 的 perf_counter
记录子进程启动到退出的墙钟时间，取中位数。每次检查退出码为 0、标准错误为空，
标准输出逐字节等于 hits.rs 两行内容加上对应的文件名和行号。

| 文件数 | 模式 | 基线 ms | 优化后 ms | 加速比 |
| ---: | --- | ---: | ---: | ---: |
| 2049 | 默认 | 648.11 | 9.43 | 68.7× |
| 2049 | `--no-refresh` | 642.71 | 3.49 | 184.3× |
| 257 | 默认 | 678.92 | 4.86 | 139.8× |
| 257 | `--no-refresh` | 665.96 | 3.53 | 188.8× |

这组数据刻意隔离了跳过大量无关文本的收益，只有一个文件命中。
默认搜索仍需检查文件变化，文件数增加时这部分开销占比上升。
如果各分支的必需片段在多数文件中都出现，或原有过滤已足够精确，
就不能据此预期百倍加速。以上时间不含建索引或冷启动预热。

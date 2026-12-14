# coderg v7 与 ripgrep 查询耗时对比

![12 项查询中，coderg v7 的耗时中位数均低于 rg，Chromium 上的差距更大。](query.png)

**图注**　点越靠左，查询越快。横轴为对数刻度，连线越长，两者耗时的倍数差距越大。每个仓库各取六项查询的耗时中位数相加，rg 的用时在 vLLM 上为 coderg v7 的 2.6 倍，在 Chromium 上为 51.9 倍。

数据取自 [2026-12-14 首轮对比](../search-and-indexing.md#有索引时的搜索耗时)的「新版 v7」和「rg」两列。测试使用 Apple M5、macOS 26.6.2、coderg 45806bd（当前默认查询规则）和 ripgrep 16.0.0。源码不变，coderg 已有索引并保留默认刷新检查，rg 扫描源码。每项预热一次后分别计时 5 次和 3 次，包含启动进程和读取命中文件列表，不含建索引。两个以 class 开头的模式为正则，其余为固定字符串。未清空系统缓存，结果仅代表这组查询。后续均衡轮换复测仅用 rg 校验输出，未纳入图中。

另见 [agentflow 源码搜索实测](agentflow.md)，覆盖 12 项查询，包含首次构建和 manifest 加载耗时。

## 导出

正文建议宽度 840 像素，可使用 [SVG](query.svg) 或 [双倍分辨率 PNG](query.png)。在仓库根目录使用 Python 3.11+ 和苹方简体或 Noto Sans CJK SC 字体运行以下命令。脚本直接读取上述报告。

```sh
python3 -m venv .venv
.venv/bin/python -m pip install matplotlib==3.11.2
.venv/bin/python docs/blog/plot.py
```

## coderg 查询流程

![从源码构建倒排索引，按查询模式筛选候选文件，再读取原文验证匹配并输出结果。](flow.png)

**图注**　左列展示可跨查询复用的索引，右列展示一次查询。默认搜索会检查源码变化，必要时更新或重建索引。只有能保证不漏掉匹配时，coderg 才用倒排表排除文件。否则，它会检查全部已索引文件。两条路径都以原文匹配为准。

图中箭头表示数据流，省略了刷新与查询可能并行的细节。参见[索引构建](../../src/index.rs)、[查询键提取](../../src/query.rs)和[候选筛选与原文验证](../../src/search.rs)。

[浏览器预览](flow.html) · [可编辑 SVG](flow.svg) · [双倍分辨率 PNG](flow.png)

预览页直接引用 SVG。修改后，在本目录用 Chrome 导出正文插图（macOS 示例）：

```sh
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless \
  --user-data-dir="$(mktemp -d)" --hide-scrollbars --window-size=840,548 \
  --force-device-scale-factor=2 --screenshot="$PWD/flow.png" "file://$PWD/flow.html"
```

## 索引文件结构

![查询 jpg 时，manifest.bin 指向段 S，S.lookup 定位 S.postings 中的三个字节。解码得到 ID 1、4、5，回到清单找到 b.txt、e.txt、f.txt。](storage.png)

**图注**　橙色标出查询 `jpg` 时用到的数据。图中用 `S` 代替实际段编号，省略 `segments/` 目录前缀。三个文件展示的是同一次建索引的结果。

1. **从清单选段。** [manifest.bin](../../src/manifest.rs) 保存索引版本、文件记录和段目录。文件 ID 对应文件记录的下标，倒排表只需存 ID。
2. **按键定位。** `jpg` 的哈希键为 `0x38f52fe7`。[S.lookup](../../src/segment.rs) 的定长块目录用于二分定位，块内记录采用变长编码。图中列出解码后的逻辑值。偏移等于块的起始偏移加上前面各外部列表的字节数。单个文件 ID 可以直接内联，无需读取倒排列表。
3. **解码倒排表。** 跳过 `S.postings` 的 8 字节文件头，从偏移 8 读取 `01 03 01`。这个[短列表](../../src/segment/posting.rs)先存首个 ID，再存相邻 ID 的差值，依次得到 1、4、5。
4. **按 ID 查路径。** 核对文件的有效版本，回到清单找到 `b.txt`、`e.txt`、`f.txt`，最后读取原文验证匹配。

**更新方式。** 已发布的段保持不变。增量索引把变更写入新段，再原子替换清单。达到维护条件后可以[合并多个段](../generational-index-refresh.md)，[历史快照](../commit-snapshots.md)仍引用的段需保留。

示例使用六个无换行的文件，`a.txt` 到 `f.txt` 依次只含 `foo`、`jpg`、`foo`、`png`、`jpg`、`jpg`。查询命令为 `coderg search -F -l jpg`。

[浏览器预览](storage.html) · [可编辑 SVG](storage.svg) · [双倍分辨率 PNG](storage.png)

导出时沿用上方 Chrome 命令，将 `flow.html` 和 `flow.png` 换成 `storage.html` 和 `storage.png`，窗口尺寸改为 `--window-size=840,502`。

## Manifest 加载优化

![Chromium 热缓存下，普通读取并完整解析的索引加载耗时为 177.88 ms，mmap 配合按需解析为 16.54 ms。](manifest.png)

**图注**　[2026-12-13 Chromium 对照实验](https://github.com/b1indsight/coderg/blob/e9b2e68ee7bf5f5ec53e0b5e6bf59b17538f73ba/docs/interior-alternation.md#单独测量-manifest-的-mmap-收益)在 macOS 上轮换测试四种组合。保持普通读取时，仅改用记录视图按需解析，索引加载就从 177.88 ms 降至 23.20 ms。再使用 mmap，降至 16.54 ms。与第一行相比，加载耗时减少 **90.7%**。

加载计时包含打开索引段。整次搜索使用同一条正则，包含加载，且关闭工作区刷新（`--no-refresh`）。两列均为历史实测，不能据此推算默认搜索的提速幅度。

另一次[早期格式对比](../manifest-format.md)单独测量 JSON 改为二进制的效果。Chromium 的 manifest 从 207.88 MiB 缩至 110.23 MiB，读取和解析中位数从 205.08 ms 降至 30.76 ms。两次实验的计时范围不同。

[可编辑 HTML 表格](manifest.html) · [双倍分辨率 PNG](manifest.png)

导出时沿用上方 Chrome 命令，将 `flow.html` 和 `flow.png` 换成 `manifest.html` 和 `manifest.png`，窗口尺寸改为 `--window-size=840,268`。

## Sparse N-gram 生成示例：`git log`

![git log 生成五个三元组和两个四字节片段 git•、•log。](sparse.png)

**图注**　`•` 表示一个 ASCII 空格。图中 1–6 是六个相邻字节对按 [v7 权重](../letter-frequency-weights.md)从低到高的排名。含空格的 `t•` 和 `•l` 分别排在 5 和 6。

[生成片段](../../src/ngram.rs)时保留全部五个三元组。对于 4–24 字节的片段，首个和末个字节对的权重都必须严格高于所有内部字节对。`git•` 两端的 4 和 5 都高于内部的 1，`•log` 两端的 6 和 3 都高于内部的 2。其余长片段都有一个含空格的字节对落在内部，权重高于至少一端。因此共生成七个片段。

[浏览器预览](sparse.html) • [可编辑 SVG](sparse.svg) • [双倍分辨率 PNG](sparse.png)

导出时沿用上方 Chrome 命令，将 `flow.html` 和 `flow.png` 换成 `sparse.html` 和 `sparse.png`，窗口尺寸改为 `--window-size=840,428`。

## 倒排索引示例：查找 `gather`

![gath 对应文件 1、3、4，ther 对应文件 1、2、3。两组 ID 的交集是 1 和 3，只有文件 1 包含 gather。](inverted.png)

**图注**　用 `coderg search -F gather` 搜索时，`gath` 和 `ther` 在 `th` 处重叠。两个倒排表都包含文件 3，却没有记录片段的位置。读到原文 `gath = other()` 才能确定，两个片段没有连成 `gather`。最终只有文件 1 命中。

图中四个文件和 ID 用于演示。为方便阅读，只展示[查询选中的片段](../../src/ngram.rs)，用片段文本代替实际的 32 位哈希键。参见[候选文件筛选与验证](../../src/search.rs)。

[浏览器预览](inverted.html) · [可编辑 SVG](inverted.svg) · [双倍分辨率 PNG](inverted.png)

导出时沿用上方 Chrome 命令，将 `flow.html` 和 `flow.png` 换成 `inverted.html` 和 `inverted.png`，窗口尺寸改为 `--window-size=840,430`。

## 正则优化示例：把公共后缀接到每个分支

![正则 (jp|pn)g 展开为 jpg 和 png，两个三元组的倒排表取并集，得到三个候选文件。](regex.png)

**图注**　查询 `(jp|pn)g` 时，`jp` 和 `pn` 都只有两个字节。分别接上公共后缀 `g`，就得到两个可查索引的三元组 `jpg` 和 `png`。竖线表示“或”，因此两组候选文件取并集。两个分支都选中的 `c.py` 只需验证一次。

示例中，`a.py` 写着 `photo = 'a.jpg'`，`b.py` 写着 `icon = 'b.png'`，`c.py` 写着 `types = ['jpg', 'png']`，`d.py` 写着 `logo = 'd.svg'`。运行 `coderg search -l '(jp|pn)g'` 时，前三个文件命中，`d.py` 在索引阶段被排除。图中用文件名代替文件 ID。参见[字面量提取](../../src/query.rs)与[分支求并集和原文验证](../../src/search.rs)。

[浏览器预览](regex.html) · [可编辑 SVG](regex.svg) · [双倍分辨率 PNG](regex.png)

导出时沿用上方 Chrome 命令，将 `flow.html` 和 `flow.png` 换成 `regex.html` 和 `regex.png`，窗口尺寸改为 `--window-size=840,356`。

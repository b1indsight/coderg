# coderg v7 与 ripgrep 查询耗时对比

![12 项查询中，coderg v7 的耗时中位数均低于 rg，Chromium 上的差距更大。](query.png)

**图注**　点越靠左，查询越快。横轴为对数刻度，连线越长，两者耗时的倍数差距越大。每个仓库各取六项查询的耗时中位数相加，rg 的用时在 vLLM 上为 coderg v7 的 2.6 倍，在 Chromium 上为 51.9 倍。

数据取自 [2026-12-14 首轮对比](../search-and-indexing.md#有索引时的搜索耗时)的「新版 v7」和「rg」两列。测试使用 Apple M5、macOS 26.6.2、coderg 45806bd（当前默认查询规则）和 ripgrep 16.0.0。源码不变，coderg 已有索引并保留默认刷新检查，rg 扫描源码。每项预热一次后分别计时 5 次和 3 次，包含启动进程和读取命中文件列表，不含建索引。两个以 class 开头的模式为正则，其余为固定字符串。未清空系统缓存，结果仅代表这组查询。后续均衡轮换复测仅用 rg 校验输出，未纳入图中。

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

## 倒排索引示例：查找 `gather`

![gath 对应文件 1、3、4，ther 对应文件 1、2、3。两组 ID 的交集是 1 和 3，只有文件 1 包含 gather。](inverted.png)

**图注**　用 `coderg search -F gather` 搜索时，`gath` 和 `ther` 在 `th` 处重叠。两个倒排表都包含文件 3，却没有记录片段的位置。读到原文 `gath = other()` 才能确定，两个片段没有连成 `gather`。最终只有文件 1 命中。

图中四个文件和 ID 用于演示。为方便阅读，只展示[查询选中的片段](../../src/ngram.rs)，用片段文本代替实际的 32 位哈希键。参见[候选文件筛选与验证](../../src/search.rs)。

[浏览器预览](inverted.html) · [可编辑 SVG](inverted.svg) · [双倍分辨率 PNG](inverted.png)

导出时沿用上方 Chrome 命令，将 `flow.html` 和 `flow.png` 换成 `inverted.html` 和 `inverted.png`，窗口尺寸改为 `--window-size=840,430`。

## 正则优化示例：两个词的候选文件如何求交

![open 的两张三元组倒排表求交得到 a、b、c，file 得到 a、b、d。两组候选的交集为 a、b，只有 a.py 通过正则验证。](regex.png)

**图注**　查询 `open.*file` 时，`open` 选出 `ope` 和 `pen`，`file` 选出 `fil` 和 `ile`。按词分别求交，再对两组候选文件求交，得到 `a.py` 和 `b.py`。文件级的交集无法判断片段的位置。逐行验证时，只有 `a.py` 中的 `open` 出现在同一行的 `file` 之前。

图中字母代表同名的 Python 文件。五个文件各有一行，依次为 `open(file)`、`file.open()`、`open(filter)`、`append(file)` 和 `scope(miles)`。

图中两层交集表示逻辑关系。这个例子恰好选中四个三元组，其他词也可能选中[更长的稀疏 N-gram](../../src/ngram.rs)。实际执行时，coderg 将[两个必需字面量](../../src/query.rs)的[查询键合并去重](../../src/search.rs)，在[每个索引段内分批求交](../../src/index.rs)，无需先生成两个独立的文件集合。

[浏览器预览](regex.html) · [可编辑 SVG](regex.svg) · [双倍分辨率 PNG](regex.png)

导出时沿用上方 Chrome 命令，将 `flow.html` 和 `flow.png` 换成 `regex.html` 和 `regex.png`，窗口尺寸改为 `--window-size=840,428`。

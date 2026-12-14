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

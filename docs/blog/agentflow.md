# agentflow 源码搜索实测

## 变量名搜索

从 `app/` 的 Python 赋值目标中选取 12 个变量名，在整个仓库中区分大小写搜索并输出匹配行。完整名称用词边界（如 `\bflow_id\b`），固定字符串用 `-F flow_id`，后者也能匹配更长的标识符。两者都可能匹配注释和字符串。

12 项中位耗时合计，完整名称搜索从 rg 的 **157.74 ms** 降到 coderg 的 **98.54 ms**，减少 **37.5%**。固定字符串搜索从 153.42 ms 降到 95.70 ms，减少 37.6%。两组共 24 项，完整输出和退出状态均一致。

| 变量名 | 文件数 | 匹配行数 | 完整名称 coderg | 完整名称 rg | 固定字符串 coderg | 固定字符串 rg |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `worker_epoch` | 1 | 2 | 7.55 | 12.47 | 7.47 | 12.60 |
| `observed_heads` | 2 | 6 | 7.39 | 13.13 | 7.66 | 13.00 |
| `open_pr_call_id` | 4 | 5 | 7.59 | 13.51 | 7.22 | 12.52 |
| `file_id` | 11 | 32 | 7.78 | 13.05 | 6.75 | 13.37 |
| `comment_id` | 17 | 40 | 7.80 | 13.52 | 7.87 | 13.39 |
| `thread_id` | 26 | 102 | 7.78 | 12.65 | 7.60 | 13.49 |
| `merge_commit_sha` | 32 | 82 | 8.05 | 13.09 | 7.81 | 13.15 |
| `last_error` | 42 | 100 | 7.87 | 12.91 | 7.77 | 12.28 |
| `session_id` | 86 | 487 | 8.87 | 12.97 | 8.61 | 12.30 |
| `assignment_token` | 96 | 504 | 8.68 | 13.46 | 8.44 | 12.20 |
| `worker_id` | 132 | 701 | 9.39 | 13.57 | 8.88 | 12.84 |
| `flow_id` | 174 | 1464 | 9.79 | 13.42 | 9.63 | 12.29 |
| **合计** | | | **98.54** | **157.74** | **95.70** | **153.42** |

文件数和匹配行数按完整名称统计。耗时单位为毫秒，各项取 16 轮中位数，合计使用未取整值。

## 通用查询

已有索引时，coderg 在 12 项查询中有 11 项中位耗时低于 rg。各项中位数合计 **134.82 ms 对 178.45 ms**，耗时减少 **24.5%**。查找空白行时 coderg 较慢，这个正则没有可用于筛选的必需三元组。

| 查询 | 参数 | coderg（ms） | rg（ms） | coderg 耗时变化 |
| --- | --- | ---: | ---: | ---: |
| `CODERG_BENCH_ABSENT_92be7` | `-F -l` | 7.37 | 12.27 | -39.9% |
| `async def` | `-F -l` | 9.23 | 15.23 | -39.4% |
| `import•` | `-F -l` | 10.60 | 17.60 | -39.8% |
| `\breturn\b` | — | 11.83 | 12.62 | -6.3% |
| `\b(Error\|Result\|Exception\|ValueError)\b` | `-l` | 10.61 | 15.38 | -31.0% |
| `\b(TODO\|FIXME)\b` | `-i` | 8.01 | 13.13 | -39.0% |
| `if` | `-F -l` | 12.31 | 19.19 | -35.9% |
| `\b[0-9]{2,4}\b` | `-c` | 13.26 | 18.22 | -27.2% |
| `^[ \t]*$` | — | 19.43 | 13.50 | +44.0% |
| `^[ \t]*(def\|fn\|class)\s+\w+` | — | 12.71 | 14.24 | -10.7% |
| `return` | `-F` | 11.75 | 13.56 | -13.3% |
| `todo` | `-i -F -l` | 7.70 | 13.53 | -43.1% |
| **合计** | | **134.82** | **178.45** | **-24.5%** |

`•` 表示末尾的一个空格。`-F` 匹配固定字符串，`-l` 只列文件名，`-i` 忽略大小写，`-c` 按文件计数。变化率以 rg 为基准。合计与百分比使用未取整的中位数计算，各项等权，不能据此推算实际查询频率下的总耗时。

## 测试条件

2026-12-15，Apple M5，macOS 26.6.2，Rust 1.94.0，coderg `fb58ea4`（通用查询为 `4caa99b`，两者搜索代码一致），ripgrep 16.0.0。使用本机 agentflow 的 `origin/main` 快照 `c8e573b9`，共 570 个可搜索文件，7.85 MiB。索引目录占 8.30 MiB，首次构建中位数为 158.38 ms（3 轮）。单独打开 manifest 记录视图的中位数为 0.025 ms（16 轮），不含段加载和刷新。

通用查询沿用[仓库预设](../../benches/full.json)，变量名查询单独运行搜索场景。源码保持不变，coderg 保留默认刷新，rg 直接扫描。热缓存，每项预热 2 轮、计时 16 轮。每轮打乱工具和查询顺序，串行启动新进程，输出重定向至空设备。计时包含启动和退出，不含建索引。计时前独立比对完整输出及退出状态，两轮均一致。

## 复测

在 coderg 仓库根目录运行，`AGENTFLOW` 指向包含该提交的本地 Git 仓库。脚本只在 `target` 下写入临时配置。

```sh
export AGENTFLOW=/path/to/agentflow
python3 - <<'PYTHON'
import json, os
from pathlib import Path

config = json.loads(Path("benches/full.json").read_text())
corpus = next(c for c in config["corpora"] if c["name"] == "agentflow")
corpus["source"].update(path=str(Path(os.environ["AGENTFLOW"]).resolve()),
                        commit="c8e573b97557e4f27730a32a0a4fe4dda7ad4a39")
config.update(name="agentflow", corpora=[corpus], scenarios=["build", "search", "manifest"])
out = Path("target/benchmarks/agentflow.json")
out.parent.mkdir(parents=True, exist_ok=True)
out.write_text(json.dumps(config))

names = ("worker_epoch observed_heads open_pr_call_id file_id comment_id thread_id "
         "merge_commit_sha last_error session_id assignment_token worker_id flow_id").split()
config["scenarios"] = ["search"]
corpus["queries"] = [
    {"name": mode + "_" + name,
     "pattern": rf"\b{name}\b" if mode == "word" else name,
     "flags": [] if mode == "word" else ["-F"]}
    for name in names for mode in ["word", "literal"]
]
out.with_name("vars.json").write_text(json.dumps(config))
PYTHON
cargo bench --bench suite -- --config target/benchmarks/vars.json --jobs 1
cargo bench --bench suite -- --config target/benchmarks/agentflow.json --jobs 1
```

# agentflow 源码搜索实测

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

2026-12-15，Apple M5，macOS 26.6.2，Rust 1.94.0，coderg `4caa99b`，ripgrep 16.0.0。使用本机 agentflow 的 `origin/main` 快照 `c8e573b9`，共 570 个可搜索文件，7.85 MiB。索引目录占 8.30 MiB，首次构建中位数为 158.38 ms（3 轮）。单独打开 manifest 记录视图的中位数为 0.025 ms（16 轮），不含段加载和刷新。

沿用[仓库预设查询](../../benches/full.json)，仅替换语料版本并选择构建、搜索和 manifest 三个场景。源码保持不变，coderg 保留默认刷新，rg 直接扫描。热缓存，每项预热 2 轮、计时 16 轮。每轮打乱工具和查询顺序，串行启动新进程，输出重定向至空设备。计时包含启动和退出，不含建索引。计时前独立比对完整输出及退出状态，12 项均一致。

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
PYTHON
cargo bench --bench suite -- --config target/benchmarks/agentflow.json --jobs 1
```

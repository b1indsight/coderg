# Workspace byte thresholds

The defaults favor cumulative refresh cost and smaller retained segments
on a mixed edit and growth workload. Each triple below gives the W trigger
as a percentage of B, the desired reduction as a percentage of W, and the
oldest segment threshold as a percentage of B. See the
[merge and retention rules](commit-snapshots.md#workspace-checkpoints).

The parameter sweep and real-history comparison below predate reclamation
of merged inputs. Their retained sizes describe the previous policy.

## Parameter sweep

A local release build replayed two synthetic histories made from
[vLLM source files](https://github.com/vllm-project/vllm/tree/569adb5a9780f9c02d22a6b29826acf711512356).
Sort Python paths under `vllm/` with lengths strictly between 4,000 and
16,000 bytes, shuffle with Python Random(101), and start with 80 files.
For each of 60 commits, take six more source files and append a unique
commit marker. The growth run adds all six. The churn run replaces five
paths starting at four times the commit number modulo 24, wrapping at 24,
and adds one path. Run a fixed-string file-list search for the new marker
after each commit and a second search for the first marker. Check the match
counts. Each configuration has its own index. Timings include CLI startup
and search, exclude Git operations and omit the initial build.

The initial sweep varied the trigger (60, 80, 100), target (10, 20, 30)
and promotion (50, 70, 90) one at a time around 80/20/70. Follow-up runs
tested combinations. The final comparison below interleaved five candidates
in shuffled order over the same 120 updates. P95 is the nearest rank across
both histories. Segment bytes sum the final lookup and postings lengths
from both indexes, including retained history, in decimal MB.

| Percentages | Update total ms | P95 ms | Max ms | Maintenance passes | Segment MB |
|---|---:|---:|---:|---:|---:|
| 80/20/70 | 2302 | 80.3 | 106 | 35 | 28.96 |
| 80/30/70 | 2065 | 61.1 | 112 | 30 | 29.91 |
| 90/30/70 | 2118 | 66.9 | 114 | 25 | 27.97 |
| **100/30/70** | **1870** | **60.4** | 149 | 20 | **24.70** |
| 100/40/70 | 1869 | 60.6 | 121 | 17 | 25.97 |

The 30% and 40% targets tied on total time within measurement noise.
The 30% target retained fewer bytes and had a slower worst update.
A separate four-candidate run also favored 100/30/70 over 80/20/70
(1821 vs 2202 ms). These local results depend on the mix of edits and new files.

## Real history cross-check

One paired release run replayed 100 first-parent updates from
`e55b93f2969d` through `569adb5a9780` in vLLM. Both binaries alternated
order and returned the same sorted file lists for `search -Fl 'class LLMEngine'`.
Compared with the 32-segment policy at `99728fb`, update time totaled
7.06 vs 7.22 seconds. W ended at 22.62 MB against B at 51.13 MB, so none
of the final byte candidates triggered. The new policy kept 99 active
W segments vs 31. Median unchanged search across 30 calls rose from
19.49 to 21.37 ms. Combined snapshot and segment bytes fell from 85.00
to 75.10 MB.

A separate run lowering the trigger to 40% reduced median search from
21.56 to 19.98 ms but produced a 727 ms refresh at update 91. Total update
time rose from 6.81 to 7.50 seconds. Repositories with many tiny commits
can accumulate more query segments under a byte-only policy.


## Reclamation check

A first-parent replay from `10bcad252` to `569adb5a9` in the same vLLM repository
indexed 1,001 commits. The previous cache kept 1,000 trees and eight additional
views. Across ten automatic merges the replacement policy left exactly the
manifest-referenced segment pairs on disk after each merge in this clean
worktree. The last merge occurred at update 974. At update 1,000 the cache
held 27 trees. Snapshot and segment bytes fell from 414,479,694 to 87,835,148
with the same 68 active segments. Revisits to updates 0, 261, 500 and 1,000
matched `git grep -lF 'class LLMEngine'` and required fresh extraction.

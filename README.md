# coderg

`coderg` is a local, indexed regular-expression search tool written in Rust.
It follows the design described in Cursor's
[Fast regex search](https://cursor.com/cn/blog/fast-regex-search) article:

- source files are mapped to numeric document IDs;
- deterministic sparse N-grams form a hashed inverted index;
- a sorted, memory-mapped lookup table points into delta-compressed posting
  lists stored in a separate file;
- regex literals select a small candidate set, then Rust's regex engine checks
  the original files, so hash collisions and index heuristics cannot create
  incorrect matches;
- immutable base and delta segments update only changed files;
- Git searches use a committed root, subsequent commit deltas and a worktree
  overlay. Commits can reuse previously indexed bytes.
- outside committed Git repositories, small bases rebuild at 8 MiB of accumulated deltas; bases of at least 32 MiB
  use B/M generations with a 25% merge threshold.

Sparse grams favor boundaries at ASCII whitespace and punctuation. Pairs
containing `_` keep their original weights. Within each group, rarer English
letter pairs rank higher, with deterministic hash tie-breaking. See the
[weighting rules](docs/letter-frequency-weights.md) and
[index size comparison](docs/sparse-key-count.md#separator-weights).

Index v11 preserves case and indexes BOM-marked UTF-16 as UTF-8. Search
automatically rebuilds indexes from earlier versions unless
`--no-refresh` is set, in which case it rejects them. The [Chromium comparison](docs/chromium-ascii-folding.md)
shows how folding ASCII case affected candidate counts and search latency.

## Install

```sh
cargo install --path .
```

The executable is named after this directory: `coderg`.

## Usage

```sh
# Build explicitly (search also builds automatically on first use)
coderg index /path/to/repository

# Regex and fixed-string searches
coderg search 'fn\s+main' /path/to/repository
coderg search -F 'MAX_FILE_SIZE' /path/to/repository
coderg search -i 'todo|fixme' /path/to/repository

# Reuse the repository index and search only src
coderg search 'TODO' /path/to/repository/src
coderg search --hidden 'TODO' /path/to/repository/src

# Familiar output modes
coderg search -l 'unsafe\s*\{' /path/to/repository
coderg search -c 'TODO' /path/to/repository

# Inspect index size
coderg stats /path/to/repository
```

Only the current binary index format is supported. Run `coderg index` to
rebuild explicitly. JSON remains available for inspection through
`coderg stats /path/to/repository --json`. See the
[format and load benchmark](docs/manifest-format.md).

Search uses the nearest `.coderg-index` with a manifest, starting at the
requested directory and stopping at the Git worktree root or filesystem root.
Without one, search builds an index in the requested directory unless you pass
`--no-refresh`. An explicit `--index-dir` overrides discovery. Relative index
paths resolve from the requested directory.

Subdirectory searches return paths relative to that directory. Refresh still
covers the full indexed tree. A parent index can only return files covered by
its ignore rules. Run `coderg index path/to/subdir` for a separate index.

Search now skips dotfiles and dot directories beneath the requested directory
by default. Pass `--hidden` to restore the previous behavior without rebuilding.
An explicitly selected hidden directory is itself searchable. The index retains
hidden sources and respects `.gitignore`, `.ignore` and global Git ignore rules.
It excludes `.git`, `.coderg-index`, ignored files and symlinks.

Indexing and search strip a leading UTF-8 BOM and decode BOM-marked UTF-16LE
and UTF-16BE. Other bytes pass through unchanged, including invalid UTF-8 in
matching lines. The index can retain candidate grams from a binary file's
prefix. During search, a NUL in decoded input stops the reader and discards
the current buffer. Matches from earlier buffers can still appear with a
binary-file warning. Count mode suppresses the file if it detects a NUL.
A file-list match or a reached match limit can stop reading before detection.
For binary detection, coderg follows the path order of `rg --sort path`.
A long line in an earlier file can enlarge the buffer and change which
matches precede the discarded read. Default parallel rg can visit files
in a different order.

Index construction uses a **256 MiB working-buffer budget** by default, including
automatic rebuilds and incremental updates. Set `--build-memory-mib 256` on
`index` or `search` to override it (minimum: 16 MiB). Excess posting records spill
to temporary files and merge into the same index format. File metadata, Git
state, allocator overhead, and resident mappings are outside this buffer budget;
it is not a hard process RSS limit. See the [design and benchmark](docs/index-build-memory-budget.md).
The [build optimization overview](docs/index-build-evolution.md) compares the
original implementation with the current pipeline and summarizes measured gains.

Each lookup block uses a type bitmap and fixed-width inline document IDs
when they take less space than tagged varints. Existing lookup blocks remain
readable. See the [lookup format](docs/implemented-optimizations.md#41-排序分块和压缩).

New postings use [adaptive bit packing](docs/implemented-optimizations.md#41-排序分块和压缩)
for blocks of 16 document ID gaps. The reader also accepts 128-gap blocks
and plain varint segments in the same index. Run `coderg index /path/to/repository` to repack all
existing data. Older binaries cannot read newly written postings.

The index stores immutable lookup/postings pairs under `segments/`. Every
document points to the segment containing its current version, so postings
from older versions are ignored. A normal edit creates one batched delta;
committing already-indexed content can reuse the postings by reference.

With a committed Git HEAD, each newly observed
tree adds a sparse delta against a known parent or the last observed tree.
Searches reuse the flattened view until HEAD or the worktree changes.
When workspace bytes exceed the current baseline, refresh merges oldest
segments first with a 30% workspace reduction target. An oldest segment at
70% of the baseline rolls into a new baseline. A merge publishes a standalone committed snapshot and retires the preceding
cache history. Revisiting an older tree may require extracting changed files.
See [commit snapshots](docs/commit-snapshots.md) for retention and recovery.

### Maintenance without a committed Git HEAD

When the base (B) is smaller than **32 MiB**, updates follow the original
append-only strategy: index changed files into a new delta segment and query
all referenced segments, ignoring obsolete document versions. When accumulated
delta lookup/postings files reach **8 MiB**, including the current update,
rebuild from the current source tree into one base. This replaces the old
8-segment and large-change rebuild conditions. B itself and unreferenced files
are excluded; obsolete postings in referenced delta segments still count.
Unchanged searches leave existing multi-segment indexes alone.
Small updates, threshold rebuilds, and Git-only advances use cache publication:
flush and atomic replacement, without `sync_all`. After a system crash this cache
may need rebuilding. If a rebuild grows B to 32 MiB, the new base and manifest
are synchronized before publication.

At **32 MiB or above**, the first segment is the stable base (B); all later
segments form the middle incremental generation (M). Normal edits update M from the complete current file snapshot.

Dead middle-segment references are pruned. Above eight live M segments, a
refresh can merge up to four similarly sized inputs totaling at most 32 MiB.
Compaction streams existing postings and filters obsolete document versions.
For these larger bases, when M reaches `max(25% of B, 8 MiB)`, a content refresh automatically merges
B and M into a new base. This runs synchronously and can make that refresh
slower. Mode selection uses B's lookup/postings bytes before the update, not
source size or B + M. The next update uses the resulting B's size to select its
mode. The manual command consolidates small indexes into B and merges M segments
for larger indexes:

```sh
coderg compact /path/to/repository --dry-run --json
coderg compact /path/to/repository
```

Writers serialize through an OS file lock and atomically replace the manifest.
Concurrent first searches recheck the index after acquiring the lock so only
one builds it. Explicit `coderg index` still rebuilds. Writers wait up to
120 seconds per acquisition by default. Set `CODERG_WRITE_LOCK_TIMEOUT_MS`
to change the wait in milliseconds (0 tries once). A timeout reports the lock
path and leaves the current writer running. Do not delete an active lock file.

Unchanged searches read immutable snapshots without that lock. Old segment
files remain on disk pending garbage collection. See the [final maintenance
design](docs/generational-index-refresh.md) for rollback examples, merge budgets,
publication semantics, and limitations. The query algorithm still reads only
relevant postings from each segment and filters obsolete document versions;
physical compaction rewrites all participating index records.

`compact --full` is no longer supported; use `index` to rebuild from source.
With Git history, `stats` reports observed commits, retained trees and baseline,
workspace and overlay sizes. Otherwise `stats` reports base/middle bytes, segment counts, `generational`, and
`maintenance due`. Below 32 MiB, the middle fields represent accumulated deltas
and the threshold field means the 8 MiB rebuild threshold. `index bytes` counts
only the current manifest and its referenced segments. `n-grams` sums distinct
keys per segment, so a key in two segments counts twice. See the
[sparse key count breakdown](docs/sparse-key-count.md) for a source-level
count by gram length. `stats --json` exports
the full manifest; `compact --json` exports the selected/merged inputs.

The latest [three-size benchmark](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/size-tiers-2026-09-10.md)
replays 100 real commits each from viberwhisper, whisper.cpp, and vLLM. It reports
ordinary updates, rebuilds, M merges, and B+M merges separately, with medians,
p95, B/M sizes, and independent rg query comparisons. Earlier experiments are
indexed in the design document; the per-update single-base trials are superseded.

The [refresh-path benchmark](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/vllm-refresh-2026-09-07.md)
measures per-worker snapshot batches, parallel path sorting, and faster manifest
parsing, including repeated searches and Git state transitions.

On macOS, default searches can replay FSEvents history when the last snapshot
contains **more than 20,000 files** and the index has a valid `fsevents.bin`
checkpoint. A worker starts replay at least 20 ms after the search begins.
Candidate matching runs in parallel. Once replay finishes, coderg checks
changed paths and replaces stale matches before printing results.

The delay gives recent writes time to enter the journal. A write still missing
at replay time can leave results stale. A one-second replay timeout, reported
event loss, ambiguous directory changes or invalid checkpoints trigger a full
walk. No daemon or index rebuild is required. `--no-refresh` skips both paths.
See [measurements and limitations](docs/interior-alternation.md).

Full walks use the calling thread for snapshots of at most 512 files. Larger
snapshots and initial builds use the parallel walker. On macOS it reads names,
file types, sizes and modification times in one pass per directory with
`getattrlistbulk`. Each worker applies the same hierarchical ignore rules and
checks missing file attributes individually. If directory enumeration fails,
coderg discards the partial snapshot and retries with the standard walker.

The CLI defaults to 4 Rayon workers, also used as the parallel walker thread
count. Set `RAYON_NUM_THREADS` to override scanning, sorting, extraction and
candidate matching. See the [2–10 thread benchmark](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/thread-scaling-2026-09-20.md).
The [small-repository thread benchmark](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/small-repo-threads-2026-09-07.md)
measures this policy: default searches improved by about 23–25% on the two
small real repositories, while large-repository aggregates remained within
the measured uncertainty intervals.
The [broader benchmark](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/refresh-matrix-2026-09-07.md) covers
three real repositories and four generated corpora, with per-query comparisons
against the previous build and rg, memory measurements, and regression checks.

The [implemented optimizations and strategies](docs/implemented-optimizations.md)
document describes the current pipeline, storage layout, query budgets, refresh
paths, fallback behavior, and known limitations, with links to the implementation.
The [remaining design gaps with Cursor](docs/cursor-design-gaps.md) distinguish
documented algorithm differences from engineering follow-ups and outline the
next experiments.

Case-insensitive searches reuse the same index by looking up bounded Unicode
case variants. Each extracted fragment has at most 128 alternatives, and a query
reads at most 128 distinct index keys. Complete alternative lists are unioned;
required fragments are intersected. For queries requiring every key within
budget, each segment intersects the shortest posting lists first in batches of
eight, then checks document versions. When the lookup budget is exhausted, prior
complete filters remain usable. Patterns without a safe literal of at least
three bytes fall back to scanning all indexed text files.

Search matches each LF-delimited line independently, like default `rg` searches.
Patterns such as `foo\s+bar` and `(?s)foo.*bar` cannot span lines. Empty files and
the position after a final newline do not produce matching lines. CR bytes are
preserved, and each matching line is reported or counted once. With `-l`,
coderg reads each candidate in buffered chunks and stops requesting data after
the first matching line. A line that spans multiple chunks is assembled before
matching, including an unterminated final line. Multiline search is not
currently supported.
The [line matching benchmark](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/line-matching-2026-09-09.md)
records vLLM output parity and the performance impact of this search path.

The [decision record](docs/decisions/2026-09-07-case-insensitive-index-budget.md)
documents the budget definitions, rationale, measurements, and limitations.
The [vLLM experiment report](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/vllm-case-budget-2026-09-07.md)
includes the detailed comparisons and archived evidence.

## Benchmark against ripgrep

The [vLLM and Chromium benchmark](docs/search-and-indexing.md) compares
coderg with ripgrep 16.0.0 on unchanged source trees. Each cell sums the
median times of six file-list queries in milliseconds. Coderg used existing
indexes with default refresh enabled. Initial indexing time is excluded.

| Corpus | main (`bf85557`) | Unweighted separators (v5) | Weighted separators (v7) | rg |
| --- | ---: | ---: | ---: | ---: |
| vLLM | 232.05 | 227.00 | 231.14 | 594.05 |
| Chromium | 1,393.69 | 1,077.18 | 1,024.41 | 53,119.38 |

All 12 queries returned the same file lists as rg. Timings varied with run
order, especially on Chromium. In a [balanced rerun](docs/search-and-indexing.md#均衡轮换复测)
rotating only the coderg builds, the v7 configuration took 2.3% less time on
vLLM and 7.7% less on Chromium than the main branch baseline. Both v5 and v7
columns use the query engine from `45806bd`.

The [index-build memory optimization](docs/index-build-memory-optimization.md)
explains the construction data structures and their measured memory savings.
The [refresh-path optimization](docs/refresh-path-optimization.md) explains
snapshot batching, manifest parsing, and the small-repository traversal policy,
including profiling evidence, threshold selection, and comparisons with rg.

The unified Rust suite runs through `cargo bench`. Configure the five local
corpora in `benches/sources.local.json` using
[the example map](benches/sources.example.json), then run:

```sh
cargo bench --bench suite -- --preflight
cargo bench
```

The default is the full real-corpus suite: viberwhisper, agentflow, whisper.cpp,
vLLM, and Chromium, comparing the current Cargo-built coderg with rg. Chromium
uses deterministic simulated commits on its pinned source archive. The suite
covers construction, query/output modes, Git workflows, history replay,
and manifest loading, using main-supported workflows. Only the current implementation is measured,
using its default threads, memory budget and search behavior, with rg as reference.
The harness runs up to two corpora concurrently; use `--jobs 1` for isolated timing.

```sh
# Small generated-corpus validation of all scenarios.
cargo bench --bench suite -- --config benches/smoke.json
```

Raw samples, provenance, JSON summaries and Markdown reports are written to a new
`target/benchmarks/<suite>-<timestamp>` directory. See the
[benchmark guide](benches/README.md) for configuration, measurement contracts,
report regeneration and local output management.

Search maps binary manifest records and decodes only the header and segment directory.
Full metadata decoding is deferred until an update or maintenance operation.
See the [manifest format](docs/manifest-format.md) for details.

Git caches retain deltas since the last committed merge. Run `coderg index`
to start a new epoch and rebuild from scratch.
See [commit snapshots](docs/commit-snapshots.md) for details.

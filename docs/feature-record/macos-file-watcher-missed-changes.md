# Fall back to a full walk for large macOS event batches

**Goal**

After a bulk edit, let default searches discover files that have changed on
disk even if the replayed batch omits the last few paths. Limit the work spent
collecting paths that would make [selective refresh](../../src/index/events.rs)
expensive. Keep the fast path for small batches.

Today [reported event loss](../../src/index/events/stream.rs) already triggers
a full walk. A completed replay can still omit recent writes that have yet to
reach the journal. The [20 ms delay](../interior-alternation.md) reduces this
risk. A size cutoff only helps when enough distinct paths actually arrive.
An empty or small replay can still be stale. This proposal does not detect
edits that preserve both size and modification time during a metadata scan.

## Plan

### Acceptance demo

On macOS, run this in an empty directory outside any ignored tree. The initial
index should produce a valid `tree/.coderg-index/fsevents.bin` checkpoint.

```bash
mkdir tree && cd tree || exit 1
for i in {1..32768}; do echo original > "file-$i"; done
coderg index .
for i in {1..4097}; do echo needle > "file-$i"; done
coderg search -l needle . | sort > ../matches
rg -l needle | sort | diff - ../matches
coderg search --no-refresh -l needle . | sort | diff - ../matches
```

Both comparisons should be empty. To distinguish the two policies reliably,
model a replay that reports only files 1 through 4,096, then signals
`HistoryDone` without a loss flag. All 4,097 writes have finished before
search starts. Today the final file can be absent from both searches. The
proposed policy discards the partial set at 4,096 and finds all 4,097 files
in the full walk. Real event delivery may already include every path.

At 4,095 distinct paths, repeated notifications for the same files and writes
inside the index directory must leave selective refresh available. Reported
loss, ambiguous events and timeout must still force a walk at any size.

### Cross-module interface and behavior

[Replay](../../src/index/events.rs) owns the cutoff. Start at one eighth of
the previous snapshot's file count, rounded up. A relative limit gives larger
trees more room for selective refresh because a full walk costs more there.
Treat this ratio as a performance hypothesis. Keep the existing requirement
of more than 20,000 files for replay. Pass the cutoff only to the private
macOS stream.

```rust
pub(super) fn changed_paths(
    root: &Path, directory: &Path, since: u64, timeout: Duration,
    fallback_at: usize,
) -> Option<HashSet<PathBuf>>;
```

- The [stream](../../src/index/events/stream.rs) counts distinct file paths
  after its existing exclusions. At the cutoff it discards the set and wakes
  the waiting worker. Later callbacks cannot restore the set. Stop and drain
  the queue before releasing callback state, including on early exit.
- Return the existing `None` outcome. [Search](../../src/search.rs) discards
  speculative hits and calls [index::refresh](../../src/index.rs) once before
  printing results. The walk compares metadata and retains the existing
  incremental publication and pre-search checkpoint rules.
- Keep the CLI, `--no-refresh`, index and checkpoint formats, and other
  platforms unchanged. Update the [search walkthrough](../../README.md)
  and [replay description](../interior-alternation.md) with the cutoff and
  the remaining journal latency limitation.

### Rejected alternatives and reasons

- Keeping every path through `HistoryDone` leaves work proportional to the
  entire batch and trusts every unflagged replay, even after a bulk edit.
- Increasing the fixed delay slows small searches and cannot prove that the
  journal contains every write.
- Walking on every search gives up the benefit of replay on large, quiet
  trees. The cutoff may still cost extra for edits concentrated in a single
  directory. Compare end-to-end latency and exact path sets before and after
  the change for both concentrated and scattered writes, including quiet
  searches and batches on either side of the cutoff.

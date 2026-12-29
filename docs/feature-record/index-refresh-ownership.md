# Make the index responsible for completing a refresh

**Goal**

Let a caller query the same `DiskIndex` immediately after a successful refresh.
Today [ordinary incremental updates](../../src/index.rs) publish a new manifest
while the caller still holds the old view. [Search](../../src/search.rs) knows
which outcomes require a reload, including the meaning of
`CommitAdvanced { loaded }`. [Git snapshots](../../src/index/snapshots.rs)
already install their own view. Keep that distinction inside the index.

Limit this change to refresh and its search callers. Keep the CLI, query
planning, file formats, compaction policy and publication protocol unchanged.

## Plan

### Acceptance demo

In the index module, start with an empty temporary directory outside Git.
Move the only matching file to a new name between loading and refreshing.

```rust
let dir = tempfile::tempdir()?;
let root = dir.path();
let budget = "16".parse().unwrap();
fs::write(root.join("old.txt"), "red")?;
build(root, None, budget)?;
let mut index = load_for_search(root, None)?;
fs::rename(root.join("old.txt"), root.join("new.txt"))?;

refresh(&mut index, None, budget)?;
let ids = index.postings(ngram::best_hash(b"red").unwrap())?;
assert_eq!(ids.len(), 1);
assert_eq!(index.document_path(ids[0])?, Path::new("new.txt"));
```

Today the original handle still identifies `old.txt` until search reopens the
index. After the change it must return only `new.txt`, just like a fresh
reader. A second refresh with no edits must report `Unchanged`. The CLI should
continue to print only `new.txt` for `coderg search -l red` in that directory.

### Cross-module interface and behavior

Keep both entry points and simplify the report returned to search.

```rust
// index
pub fn refresh(index: &mut DiskIndex, requested_index_dir: Option<&Path>,
               budget: MemoryBudget) -> Result<RefreshOutcome>;

// index::events (macOS)
pub(crate) fn refresh_paths(index: &mut DiskIndex, directory: &Path,
                            paths: &HashSet<PathBuf>, budget: MemoryBudget)
                            -> Result<Option<RefreshOutcome>>;

pub enum RefreshOutcome {
    Unchanged,
    CommitAdvanced,
    Rebuilt,
    Incremental { changed: usize, compaction: compaction::Summary },
    Snapshot { changed: usize, indexed: usize, reused: usize,
               compaction: compaction::Summary },
}
```

- Both entry points complete installation before returning a report. Keep
  the decision to reopen next to publication in the index. For an ordinary
  delta, rebuild or identity-only publication, release the writer lock before
  reopening the published view using the same root and index directory.
  A concurrent writer may have published a newer complete view by then.
- Preserve the [snapshot installation](../commit-snapshots.md#content-identity-and-publication)
  under the writer lock, including a commit advance that reuses existing
  segments. Neither this case nor an unchanged index needs another load.
- Search keeps reporting refresh and compaction statistics. Remove its
  `install_refresh` decision and the public `loaded` flag. A load error must
  propagate before any matches are printed. Preserve existing diagnostics.
- [Event replay](../../src/index/events.rs) still returns `None` when it
  cannot safely apply the paths. Search then discards speculative results
  and runs a full refresh. On success it reconciles hits by path against the
  installed view because document IDs can change.

Update the [refresh walkthrough](../generational-index-refresh.md) to explain
when the caller can query the handle and link the acceptance case. Keep
`--no-refresh` and existing on-disk indexes working without migration.

### Rejected alternatives and reasons

- Moving the reload condition into a public `needs_reload()` method still
  lets callers forget the second step. Completing the operation in the index
  gives both callers the same guarantee.
- Reopening after every refresh discards the mapped view on unchanged
  searches and repeats work for Git snapshots. Keeping the decision private
  preserves those fast paths at the cost of distinguishing the two kinds
  of publication inside the index.

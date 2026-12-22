# Git commit snapshots and worktree overlays

The first observed Git tree forms the initial baseline (B). Each new tree adds a
workspace layer (W). Uncommitted changes form the worktree overlay (O), including
staged changes visible on disk and eligible untracked files. The search view
uses O first, then the newest matching W entry along the selected parent chain,
then B. A deletion masks earlier entries. Stable document IDs are append-only
within an index epoch. Non-Git and unborn repositories keep the B/M policy.

## Observed history

The state maps retained commit IDs to trees. Identical trees share a layer.
For a new tree, prefer the first Git parent with an observed commit ID, falling
back to the previous active tree. For example, searching C0 and then C100
creates one delta even if the intervening commits have never been searched.
A merge also needs only one comparison against the selected parent tree.

Each layer stores the parent tree, sparse document replacements and deletions,
and segment metadata for its replacements. Switching to another cached tree
resolves its chain into the active manifest. An unchanged search never walks
history.

## Reusing the active tree

The `snapshots/state.bin` format introduced in v5 records the committed version of each document
covered by O, including deletions. A missing committed version marks a
worktree-only addition. It also records metadata for committed segments that
are entirely hidden by O. Applying these entries to the previous manifest
recovers the active committed view without reading any layer files. This
works for edits, discards and new commits based on the active tree.

The undo data is bound to the published manifest. Explicit compaction can
change segment IDs, so it invalidates this data. The next refresh resolves
the chain once and regenerates the entries. A valid v4 state follows the same
upgrade path, preserving the epoch and retained trees.

## Content identity and publication

Git blob IDs identify actual indexed bytes. Unchanged metadata can reuse the previous
identity; changed content is hashed with metadata checks before and after reading.
A new tree uses its selected parent and Git diff to resolve changed entries. An indexed
worktree version whose blob ID matches the commit is promoted by reference; missing
versions are extracted from the worktree or Git object database. Partial commits keep
remaining changes in the worktree overlay. Checkout transformations and filters must
match actual bytes, not merely a clean Git status.

Initial builds cache checked small-file contents within the posting memory budget:
at most 32 MiB and one quarter of available posting capacity, with files up to 1 MiB
preferred. Other files retain the bounded streaming path. Directory tree lookups are
shared. This avoids reading cached content twice during identity checks and extraction.

The active CDRGMF02 manifest includes a publication identity and registry prefix
identity. Ordinary unchanged search maps records and does not load snapshot/state
sidecars. Full decoding and integrity verification are deferred until an update.
Refresh installs the verified view under the writer lock without a second search load.

## Retention and maintenance

Between merges, the cache retains the committed root and subsequent tree
deltas. An automatic W merge or B rollover replaces that history with one
parentless snapshot of the current committed tree. The snapshot records all
surviving B and W segments. Unmerged files are reused in place. The registry
keeps stable document IDs. Commit mappings and registry digests for retired
trees are discarded. The observed commit count in `stats` covers retained
mappings only.

On a revisit outside the retained history, Git tree diff against an available
tree identifies changed versions to extract. This trades some zero-extraction
rollbacks for actual disk reclamation. There is no fixed disk ceiling between
merges. For example, repeated edits to one file can leave few live segments
while historical versions accumulate.

### Workspace merges

The byte policy uses the combined lookup and postings lengths of live
committed segments. B is the current query baseline.

- When W exceeds 100% of B, merge from the oldest end of W. A merged prefix
  keeps its age. Each batch includes at most 32 inputs. Stop when W has
  shrunk by 30% of its starting bytes or only one W segment remains.
  Incompressible inputs can miss the target. Each batch removes at least
  one segment from the list.
- Independently, when the oldest segment reaches 70% of B, merge that
  segment with the live baseline to publish a new B and finish this pass.
  If no baseline document survives, the oldest segment becomes B directly.
- Apply O after maintenance. A worktree-only edit or a cached root hit
  does not repeat the merge. Rebuilding a cold historical view can run
  multiple synchronous batches.

The target applies to live W bytes. See [threshold measurements](workspace-byte-policy.md).

### Publication and collection

Write the standalone snapshot, state and active manifest before unlinking
obsolete files. The collector protects active segments, committed snapshot
references and overlay undo data. In particular, an entire committed segment
may be hidden by uncommitted changes. Legacy caches with additional
`.view.bin` checkpoints collapse to a standalone root on their next refresh.
An unchanged search does not initiate collection.

O merges separately after new extraction takes it above eight segments.
Manual compaction of a verified clean view can also replace the committed
root. A manual merge containing dirty versions keeps the original committed
mapping for undo. Invalid state starts a new epoch on refresh.

Readers hold read.lock while opening immutable mmaps; Unix readers survive later unlink.
Other platforms defer segment deletion. Corrupt or missing optional state disables reuse
and falls back to extraction. Concurrent writers serialize publication, and an interrupted
sidecar/manifest publication is detected by identity mismatch. This is not a transactional
snapshot of a concurrently edited worktree; same-size/same-mtime replacements retain the
existing scanner limitation.

## Validation

Regression coverage includes partial commits, binary files, rename/deletion, subtree roots,
checkout filters, linked worktrees, cache corruption and long-history reuse, mmap reader lifetime,
and dirty worktree changes. snapshot_workflow.py checks segment identity across promotion
and cached revisits, including alternating commits on two branches.

Historical pre-v4 benchmark: [two repositories, 3 × 100 history updates and alternating branches](https://github.com/b1indsight/coderg/blob/5ca67a2470ac9e9e3b7cc08ad3f2b8115f68a170/benches/results/retained-merge-2026-09-21.md).

# Git commit snapshots and worktree overlays

The first observed Git tree forms the fixed baseline (B). Each new tree adds a
workspace layer (W). Uncommitted changes form the worktree overlay (O), including
staged changes visible on disk and eligible untracked files. The search view
uses O first, then the newest matching W entry along the selected parent chain,
then B. A deletion masks earlier entries. Stable document IDs are append-only
within an index epoch. Non-Git and unborn repositories keep the B/M policy.

## Observed history

The state maps observed commit IDs to trees. Identical trees share a layer.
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

All observed trees and their referenced segments remain pinned until an explicit
`coderg index` starts a new epoch. History can grow without a fixed disk limit.
Refresh still processes the active manifest and retained GC roots.

### Workspace checkpoints

When a refreshed committed view contains more than 32 live W segments, the
writer merges the smallest inputs first, targeting 16 W segments. Each batch
reads at most 32 inputs. The writer excludes pinned B segments and applies O
only after merging. Large historical views may require several synchronous
batches. The active view can therefore cost more to refresh on a merge.

A checkpoint in `snapshots/<epoch>-<tree>.view.bin` stores the complete
committed mapping and segment references. The original tree delta remains
independent. When resolving an old tree, the reader can stop at a checkpoint
on its parent chain. An invalid checkpoint falls back to the original layers.
The v6 state tracks up to eight checkpoints in creation order. A ninth evicts
the oldest checkpoint. An evicted tree can be reconstructed from its deltas.
This limits the count of derived views, not their total bytes.

Automatic O merging remains independent and runs when new extraction takes
it above eight segments. Manual compaction can consolidate the current search
view while preserving historical layers. GC retains files referenced by the
active manifest, overlay undo entries, immutable history or cached checkpoints.

Existing v5 state upgrades with an empty checkpoint list. Search manifests
remain readable. The first update with incompatible or invalid state starts a
fresh epoch at the current tree. If a parent is unavailable, a complete mapping
can be built directly from Git and the worktree.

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

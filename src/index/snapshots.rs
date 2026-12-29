//! Persistent Git content snapshots. Ordinary unchanged refresh never enters
//! this module. Document IDs are append-only within a cache epoch; compaction
//! preserves them, and an explicit build starts a new epoch.
use super::*;
use crate::manifest::SegmentMeta;
use git2::{ObjectType, Oid, Repository};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

type BlobId = [u8; 20];
const CACHE_VERSION: u32 = 10;
const TRIGGER: u64 = 100;
const REDUCTION: u64 = 30;
const PROMOTION: u64 = 70;
const MAX_OVERLAY_SEGMENTS: usize = 8;

mod content;
mod history;
mod publish;
mod storage;
#[cfg(all(test, unix))]
mod tests;
mod update;
mod workspace;
use content::*;
use history::*;
use publish::*;
pub(super) use publish::{collect_garbage, compacted};
use storage::*;
pub(super) use storage::{read, reader_lock, write};
use update::update;
use workspace::*;

pub struct Stats {
    pub commits: usize,
    pub workspace_segments: usize,
    pub workspace_threshold: u64,
    pub maintenance_due: bool,
    pub workspace_bytes: u64,
    pub retained_trees: usize,
    pub retained_bytes: u64,
    pub base_segments: usize,
    pub overlay_segments: usize,
    pub base_bytes: u64,
    pub overlay_bytes: u64,
}

pub(super) fn stats(directory: &Path, manifest: &Manifest) -> Result<Option<Stats>> {
    let Some(Published {
        state,
        undo,
        layouts,
    }) = state_for(directory, manifest)
    else {
        return Ok(None);
    };
    let Some(base) = undo
        .as_ref()
        .and_then(|patch| patch.restore(directory, manifest, &state.oids, &[]))
        .or_else(|| snapshot_for(directory, &state, &state.active, manifest, &[]))
    else {
        return Ok(None);
    };
    let mut layout = layouts.get(&state.active).cloned().unwrap_or_default();
    layout.sync(directory, &state, &base)?;
    let workspace: Vec<_> = base
        .segments
        .iter()
        .filter(|s| Some(s.id) != layout.base)
        .collect();
    let base_ids: HashSet<_> = base.segments.iter().map(|s| s.id).collect();
    let overlay: Vec<_> = manifest
        .segments
        .iter()
        .filter(|s| !base_ids.contains(&s.id))
        .collect();
    let mut retained_bytes = 0;
    for name in ["snapshots", "segments"] {
        for entry in fs::read_dir(directory.join(name))? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                retained_bytes += entry.metadata()?.len();
            }
        }
    }
    Ok(Some(Stats {
        retained_trees: state.roots.len(),
        commits: state.commits.len(),
        workspace_segments: workspace.len(),
        workspace_threshold: percent(layout.base_bytes, TRIGGER),
        maintenance_due: layout.due(),
        workspace_bytes: workspace
            .iter()
            .map(|s| compaction::bytes(directory, s))
            .sum::<Result<u64>>()?,
        retained_bytes,
        base_segments: usize::from(layout.base.is_some()),
        overlay_segments: overlay.len(),
        base_bytes: layout.base_bytes,
        overlay_bytes: overlay
            .iter()
            .map(|s| compaction::bytes(directory, s))
            .sum::<Result<u64>>()?,
    }))
}

#[derive(Serialize, Deserialize)]
struct State {
    version: u32,
    epoch: u64,
    manifest: BlobId,
    oids: Vec<Option<BlobId>>,
    baseline: String,
    active: String,
    commits: HashMap<String, String>,
    // Checksummed GC roots, published atomically with the active state.
    roots: HashMap<String, Vec<PathBuf>>,
    registries: HashMap<usize, BlobId>,
}

// The undo patch belongs to exactly one published manifest. None requests a
// one-time chain replay after explicit segment compaction.
#[derive(Serialize, Deserialize)]
struct Published {
    state: State,
    undo: Option<OverlayUndo>,
    layouts: HashMap<String, Layout>,
}

#[derive(Serialize, Deserialize)]
struct OverlayUndo {
    // None means the path was added in the worktree.
    entries: Vec<(usize, Option<CachedDocument>)>,
    hidden_segments: Vec<SegmentMeta>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedDocument {
    oid: BlobId,
    document: Document,
}

// A parentless layer is a complete baseline. None masks an inherited path.
// Only the flattened view lives in memory and in the active search manifest.
#[derive(Serialize, Deserialize)]
struct Layer {
    root: PathBuf,
    tree: String,
    parent: Option<String>,
    registry: crate::manifest::RegistryIdentity,
    changes: Vec<(usize, Option<CachedDocument>)>,
    segments: Vec<SegmentMeta>,
}

#[derive(Default)]
struct Snapshot {
    checkpoint: Option<String>,
    documents: Vec<Option<CachedDocument>>,
    segments: Vec<SegmentMeta>,
}

fn blob_id(oid: Oid) -> BlobId {
    oid.as_bytes().try_into().expect("SHA-1 Git OID")
}

// Initial builds retain a bounded subset of small-file contents between
// identity calculation and extraction. Reserve their space from postings.
#[derive(Default)]
struct InitialContents {
    files: Vec<Option<Box<[u8]>>>,
    reserved: usize,
}

#[derive(Clone)]
struct Source {
    id: u32,
    state: FileState,
    // None reads actual worktree bytes, including any checkout transformations.
    blob: Option<BlobId>,
}

// Ordered by introduction into the committed view. A merged prefix keeps
// its position even though its physical segment ID is new.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Layout {
    base: Option<u64>,
    base_bytes: u64,
    workspace: Vec<(u64, u64)>,
}

pub(super) fn build(
    directory: &Path,
    budget: MemoryBudget,
    mut manifest: Manifest,
) -> Result<BuildSummary> {
    fs::create_dir_all(directory.join("segments"))?;
    let current = std::mem::take(&mut manifest.source_state);
    let (manifest, _, _, _) = update(directory, budget, manifest, current, None, &[])?;
    Ok(BuildSummary {
        files: manifest
            .documents
            .iter()
            .filter(|d| d.active && d.searchable)
            .count(),
        bytes: searchable_bytes(&manifest),
        ngrams: manifest.segments.iter().map(|s| s.ngrams as usize).sum(),
        index_dir: directory.to_owned(),
    })
}

pub(super) fn refresh(
    index: &mut DiskIndex,
    directory: &Path,
    current: Vec<FileState>,
    identity: Option<git_state::GitIdentity>,
    budget: MemoryBudget,
) -> Result<RefreshOutcome> {
    if current == index.manifest.source_state && same_identity(&index.manifest, &identity) {
        return Ok(RefreshOutcome::Unchanged);
    }
    let changed = changed_file_count(&index.manifest.source_state, &current);
    let mut manifest = index.manifest.clone();
    update_identity(&mut manifest, identity);
    let (manifest, indexed, reused, compaction) = update(
        directory,
        budget,
        manifest,
        current,
        Some(&index.manifest),
        &index.segments,
    )?;
    // Keep the verified publication and unchanged mmaps in memory. The writer
    // lock still excludes collection while we open newly referenced segments.
    let loaded: HashMap<_, _> = index
        .segments
        .iter()
        .map(|s| (s.meta.id, &s.meta))
        .collect();
    let mut fresh = HashMap::new();
    for meta in &manifest.segments {
        if !loaded.get(&meta.id).is_some_and(|known| *known == meta) {
            fresh.insert(meta.id, segment::load(directory, meta)?);
        }
    }
    let mut retained: HashMap<_, _> = std::mem::take(&mut index.segments)
        .into_iter()
        .map(|s| (s.meta.id, s))
        .collect();
    index.segments = manifest
        .segments
        .iter()
        .map(|meta| {
            fresh
                .remove(&meta.id)
                .or_else(|| retained.remove(&meta.id))
                .expect("every published segment was loaded")
        })
        .collect();
    index.manifest = manifest;
    if changed == 0 && indexed == 0 {
        return Ok(RefreshOutcome::CommitAdvanced { loaded: true });
    }
    Ok(RefreshOutcome::Snapshot {
        changed,
        indexed,
        reused,
        compaction,
    })
}

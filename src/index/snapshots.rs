//! Persistent Git content snapshots. Ordinary unchanged refresh never enters
//! this module. Document IDs are append-only within a cache epoch; compaction
//! preserves them, and an explicit build starts a new epoch.
use super::*;
use crate::manifest::SegmentMeta;
use git2::{ObjectType, Oid, Repository};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

type BlobId = [u8; 20];
const CACHE_VERSION: u32 = 7;
const TRIGGER: u64 = 100;
const REDUCTION: u64 = 30;
const PROMOTION: u64 = 70;
const MAX_OVERLAY_SEGMENTS: usize = 8;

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
        checkpoints,
        layouts,
    }) = state_for(directory, manifest)?
    else {
        return Ok(None);
    };
    let Some(base) = undo
        .as_ref()
        .and_then(|patch| patch.restore(directory, manifest, &state.oids, &[]))
        .or_else(|| {
            snapshot_for(
                directory,
                &state,
                &state.active,
                manifest,
                &[],
                &checkpoints,
            )
        })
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
// one-time chain replay after migration or explicit segment compaction.
#[derive(Serialize, Deserialize)]
struct Published {
    state: State,
    undo: Option<OverlayUndo>,
    // Legacy v6/v7 views are folded into one standalone root on refresh.
    checkpoints: Vec<Checkpoint>,
    layouts: HashMap<String, Layout>,
}

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    tree: String,
    files: Vec<PathBuf>,
}

fn checkpoint_path(directory: &Path, epoch: u64, tree: &str) -> PathBuf {
    snapshot_path(directory, epoch, tree).with_extension("view.bin")
}

#[derive(Serialize, Deserialize)]
struct OverlayUndo {
    // None means the path was added in the worktree.
    entries: Vec<(usize, Option<CachedDocument>)>,
    hidden_segments: Vec<SegmentMeta>,
}

impl OverlayUndo {
    fn capture(head: &Snapshot, manifest: &Manifest, oids: &[Option<BlobId>]) -> Self {
        let mut entries = Vec::new();
        for (id, cached) in head.documents.iter().enumerate() {
            let doc = &manifest.documents[id];
            let original = cached.as_ref().map(|c| c.oid);
            if original != oids[id] || doc.active != cached.is_some() {
                entries.push((id, cached.clone()));
            }
        }
        let visible: HashSet<_> = manifest.segments.iter().map(|s| s.id).collect();
        let hidden_segments = head
            .segments
            .iter()
            .filter(|s| !visible.contains(&s.id))
            .cloned()
            .collect();
        Self {
            entries,
            hidden_segments,
        }
    }

    fn restore(
        &self,
        directory: &Path,
        manifest: &Manifest,
        oids: &[Option<BlobId>],
        validated: &[segment::Segment],
    ) -> Option<Snapshot> {
        let mut documents = Vec::with_capacity(manifest.documents.len());
        for (doc, oid) in manifest.documents.iter().zip(oids) {
            documents.push(if doc.active {
                Some(CachedDocument {
                    oid: (*oid)?,
                    document: doc.clone(),
                })
            } else {
                None
            });
        }
        for (id, old) in &self.entries {
            *documents.get_mut(*id)? = old.clone();
        }
        let metas = manifest
            .segments
            .iter()
            .chain(&self.hidden_segments)
            .map(|s| (s.id, s.clone()))
            .collect();
        validate_snapshot(
            directory,
            Snapshot {
                checkpoint: None,
                documents,
                segments: Vec::new(),
            },
            metas,
            validated,
        )
    }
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

fn config() -> impl bincode::config::Config {
    bincode::config::standard()
        .with_fixed_int_encoding()
        .with_limit::<268_435_456>()
}

pub(super) fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    // A missing, incompatible or torn cache is a miss, never authority over the
    // published manifest. Bound allocation even for a damaged local cache.
    if fs::metadata(path).ok()?.len() > 268_435_456 {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let payload_len = bytes.len().checked_sub(20)?;
    let (payload, checksum) = bytes.split_at(payload_len);
    if Oid::hash_object(ObjectType::Blob, payload).ok()?.as_bytes() != checksum {
        return None;
    }
    let (value, used) = bincode::serde::decode_from_slice(payload, config()).ok()?;
    (used == payload.len()).then_some(value)
}

pub(super) fn write<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path.parent().context("cache has no parent")?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    let bytes = bincode::serde::encode_to_vec(value, config())?;
    temporary.write_all(&bytes)?;
    temporary.write_all(Oid::hash_object(ObjectType::Blob, &bytes)?.as_bytes())?;
    temporary
        .persist(path)
        .with_context(|| format!("cannot publish {}", path.display()))?;
    // Sidecars are optional, checksummed caches. Active manifest and segment
    // durability is unchanged; no per-sidecar fsync is needed for correctness.
    Ok(())
}

fn state_path(directory: &Path) -> PathBuf {
    directory.join("snapshots/state.bin")
}

fn snapshot_path(directory: &Path, epoch: u64, tree: &str) -> PathBuf {
    directory
        .join("snapshots")
        .join(format!("{epoch:020}-{tree}.bin"))
}

fn state_for(directory: &Path, manifest: &Manifest) -> Result<Option<Published>> {
    let path = state_path(directory);
    let published = read::<Published>(&path)
        .or_else(|| {
            let (mut state, undo, checkpoints): (State, Option<OverlayUndo>, Vec<Checkpoint>) =
                read(&path)?;
            if state.version != 6 {
                return None;
            }
            state.version = CACHE_VERSION;
            Some(Published {
                state,
                undo,
                checkpoints,
                layouts: HashMap::new(),
            })
        })
        .or_else(|| {
            let (mut state, undo): (State, Option<OverlayUndo>) = read(&path)?;
            if state.version != 5 {
                return None;
            }
            state.version = CACHE_VERSION;
            Some(Published {
                state,
                undo,
                checkpoints: Vec::new(),
                layouts: HashMap::new(),
            })
        })
        .or_else(|| {
            let mut state: State = read(&path)?;
            if state.version != 4 {
                return None;
            }
            state.version = CACHE_VERSION;
            Some(Published {
                state,
                undo: None,
                checkpoints: Vec::new(),
                layouts: HashMap::new(),
            })
        });
    Ok(published.filter(|Published { state, .. }| {
        state.version == CACHE_VERSION
            && state.oids.len() == manifest.documents.len()
            && manifest.publication == Some(state.manifest)
            && manifest.registry.as_ref().is_some_and(|registry| {
                registry.epoch == state.epoch
                    && registry.count == manifest.documents.len()
                    && state.registries.get(&registry.count) == Some(&registry.digest)
            })
    }))
}

#[cfg(all(test, unix))]
thread_local! {
    static LAYER_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn snapshot_for(
    directory: &Path,
    state: &State,
    tree: &str,
    manifest: &Manifest,
    validated: &[segment::Segment],
    checkpoints: &[Checkpoint],
) -> Option<Snapshot> {
    if !checkpoints.is_empty() {
        let mut hit = None;
        let view = resolve_chain(directory, state, tree, manifest, validated, |id| {
            if checkpoints.iter().any(|c| c.tree == id) {
                hit = Some(id.to_owned());
                checkpoint_path(directory, state.epoch, id)
            } else {
                snapshot_path(directory, state.epoch, id)
            }
        });
        if view.is_some() || hit.is_none() {
            return view.map(|mut snapshot| {
                snapshot.checkpoint = hit;
                snapshot
            });
        }
    }
    // A damaged checkpoint must not invalidate the immutable history.
    resolve_chain(directory, state, tree, manifest, validated, |id| {
        snapshot_path(directory, state.epoch, id)
    })
}

fn resolve_chain(
    directory: &Path,
    state: &State,
    tree: &str,
    manifest: &Manifest,
    validated: &[segment::Segment],
    mut path: impl FnMut(&str) -> PathBuf,
) -> Option<Snapshot> {
    // Walk newest first. A deletion resolves an ID just as a replacement does.
    let mut snapshot = Snapshot::default();
    let mut seen = HashSet::new();
    let mut resolved = Vec::new();
    let mut metas = HashMap::new();
    let mut next = Some(tree.to_owned());
    while let Some(id) = next {
        if !state.roots.contains_key(&id) || !seen.insert(id.clone()) {
            return None;
        }
        #[cfg(all(test, unix))]
        LAYER_READS.set(LAYER_READS.get() + 1);
        let layer: Layer = read(&path(&id))?;
        if layer.root != manifest.root
            || layer.tree != id
            || layer.registry.epoch != state.epoch
            || layer.registry.count > manifest.documents.len()
            || state.registries.get(&layer.registry.count) != Some(&layer.registry.digest)
        {
            return None;
        }
        if id == tree {
            snapshot.documents.resize(layer.registry.count, None);
            resolved.resize(layer.registry.count, false);
        }
        for (index, value) in layer.changes {
            if index >= layer.registry.count {
                return None;
            }
            if !std::mem::replace(resolved.get_mut(index)?, true) {
                *snapshot.documents.get_mut(index)? = value;
            }
        }
        for meta in layer.segments {
            metas.entry(meta.id).or_insert(meta);
        }
        if layer.parent.is_none() {
            snapshot.checkpoint = Some(id);
        }
        next = layer.parent;
    }
    validate_snapshot(directory, snapshot, metas, validated)
}

fn validate_snapshot(
    directory: &Path,
    mut snapshot: Snapshot,
    mut metas: HashMap<u64, SegmentMeta>,
    validated: &[segment::Segment],
) -> Option<Snapshot> {
    let mut live = HashSet::new();
    for cached in snapshot.documents.iter().flatten() {
        let doc = &cached.document;
        if doc.searchable && live.insert(doc.segment_id) {
            snapshot.segments.push(metas.remove(&doc.segment_id)?);
        }
    }
    snapshot.segments.sort_unstable_by_key(|s| s.id);
    // Validate cached mappings before selecting them; bad/missing caches fall
    // back to normal extraction. The writer lock excludes segment collection.
    let loaded: HashMap<_, _> = validated.iter().map(|s| (s.meta.id, &s.meta)).collect();
    for meta in &snapshot.segments {
        if loaded.get(&meta.id).is_some_and(|known| *known == meta) {
            continue;
        }
        if segment::load(directory, meta).is_err() {
            return None;
        }
    }
    Some(snapshot)
}

pub(super) fn reader_lock(directory: &Path) -> Result<File> {
    let path = directory.join("read.lock");
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?,
        Err(error) => return Err(error.into()),
    };
    file.lock_shared()?;
    Ok(file)
}

/// Metadata equality remains the normal refresh contract. Validate changed
/// files around hashing/extraction so ordinary concurrent edits abort publish.
fn check_source(root: &Path, state: &FileState) -> Result<()> {
    let metadata = fs::metadata(root.join(&state.path))?;
    let modified = metadata
        .modified()?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    if metadata.len() != state.len || modified != state.modified_nanos {
        bail!(
            "source changed while indexing {}; retry the search",
            state.path.display()
        );
    }
    Ok(())
}

// Initial builds retain a bounded subset of small-file contents between
// identity calculation and extraction. Reserve their space from postings.
#[derive(Default)]
struct InitialContents {
    files: Vec<Option<Box<[u8]>>>,
    reserved: usize,
}

fn initial_tree_oids(
    repo: &Repository,
    tree: Option<&git2::Tree<'_>>,
    documents: &[Document],
) -> Result<HashMap<usize, Option<Oid>>> {
    fn directory(
        repo: &Repository,
        path: &Path,
        cache: &mut HashMap<PathBuf, Option<Oid>>,
    ) -> Result<Option<Oid>> {
        if let Some(oid) = cache.get(path) {
            return Ok(*oid);
        }
        let parent = directory(repo, path.parent().unwrap_or(Path::new("")), cache)?;
        let oid = if let Some(parent) = parent {
            let tree = repo.find_tree(parent)?;
            match tree.get_path(Path::new(path.file_name().unwrap())) {
                Ok(entry) if entry.kind() == Some(ObjectType::Tree) => Some(entry.id()),
                Ok(_) => None,
                Err(e) if e.code() == git2::ErrorCode::NotFound => None,
                Err(e) => return Err(e.into()),
            }
        } else {
            None
        };
        cache.insert(path.to_owned(), oid);
        Ok(oid)
    }
    let mut directories = HashMap::from([(PathBuf::new(), tree.map(|t| t.id()))]);
    let mut grouped: HashMap<&Path, Vec<usize>> = HashMap::new();
    for (id, doc) in documents.iter().enumerate() {
        grouped
            .entry(doc.path.parent().unwrap_or(Path::new("")))
            .or_default()
            .push(id);
    }
    let mut result = HashMap::with_capacity(documents.len());
    for (parent, ids) in grouped {
        let tree = directory(repo, parent, &mut directories)?
            .map(|oid| repo.find_tree(oid))
            .transpose()?;
        for id in ids {
            let oid = if let Some(tree) = &tree {
                match tree.get_path(Path::new(documents[id].path.file_name().unwrap())) {
                    Ok(entry) if matches!(entry.filemode(), 0o100644 | 0o100755) => {
                        Some(entry.id())
                    }
                    Ok(_) => None,
                    Err(e) if e.code() == git2::ErrorCode::NotFound => None,
                    Err(e) => return Err(e.into()),
                }
            } else {
                None
            };
            result.insert(id, oid);
        }
    }
    Ok(result)
}

#[derive(Clone)]
struct Source {
    id: u32,
    state: FileState,
    // None reads actual worktree bytes, including any checkout transformations.
    blob: Option<BlobId>,
}

fn extract(
    root: &Path,
    git_dir: &Path,
    directory: &Path,
    budget: MemoryBudget,
    sources: &[Source],
    durable: bool,
    contents: &InitialContents,
) -> Result<Option<(Vec<IndexedFile>, SegmentMeta)>> {
    if sources.is_empty() {
        return Ok(None);
    }
    let workers = budget.workers(sources.len());
    let mut postings =
        PostingsBuilder::new(directory, budget.record_bytes(workers) - contents.reserved);
    let mut searchable = vec![false; sources.len()];
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| -> Result<()> {
        let (sender, receiver) = mpsc::sync_channel(workers);
        for _ in 0..workers {
            let sender = sender.clone();
            let next = &next;
            scope.spawn(move || {
                let mut repository = None;
                loop {
                    let position = next.fetch_add(1, Ordering::Relaxed);
                    let Some(source) = sources.get(position) else {
                        break;
                    };
                    let result = (|| -> Result<()> {
                        let emit = |grams| {
                            sender
                                .send(Ok((position, grams)))
                                .map_err(|_| anyhow::anyhow!("snapshot build cancelled"))
                        };
                        if let Some(oid) = source.blob {
                            if repository.is_none() {
                                repository = Some(Repository::open(git_dir)?);
                            }
                            let blob = repository
                                .as_ref()
                                .unwrap()
                                .find_blob(Oid::from_bytes(&oid)?)?;
                            hash_reader_chunks(blob.content(), emit)?;
                        } else if let Some(bytes) = contents
                            .files
                            .get(source.id as usize)
                            .and_then(Option::as_deref)
                        {
                            // OID and grams come from the same checked byte snapshot.
                            hash_reader_chunks(bytes, emit)?;
                        } else {
                            check_source(root, &source.state)?;
                            hash_file_chunks(&root.join(&source.state.path), emit)?;
                            check_source(root, &source.state)?;
                        }
                        Ok(())
                    })();
                    if let Err(error) = result {
                        let _ = sender.send(Err(error));
                        break;
                    }
                }
            });
        }
        drop(sender);
        for message in receiver {
            let (position, grams) = message?;
            searchable[position] = true;
            postings.extend(sources[position].id, &grams)?;
        }
        Ok(())
    })?;
    let files = sources
        .iter()
        .zip(searchable)
        .map(|(source, searchable)| IndexedFile {
            id: source.id,
            state: source.state.clone(),
            searchable,
        })
        .collect();
    let segment = postings.write_with_durability(next_segment_id(directory), durable)?;
    Ok(Some((files, segment)))
}

fn document(file: IndexedFile, segment_id: u64) -> Document {
    Document {
        path: file.state.path,
        len: file.state.len,
        modified_nanos: file.state.modified_nanos,
        active: true,
        searchable: file.searchable,
        segment_id,
    }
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

fn percent(bytes: u64, rate: u64) -> u64 {
    (u128::from(bytes) * u128::from(rate)).div_ceil(100) as u64
}

// Ordered by introduction into the committed view. A merged prefix keeps
// its position even though its physical segment ID is new.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Layout {
    base: Option<u64>,
    base_bytes: u64,
    workspace: Vec<(u64, u64)>,
}

impl Layout {
    fn sync(&mut self, directory: &Path, state: &State, head: &Snapshot) -> Result<()> {
        if self.base.is_none() {
            let original = state.roots.get(&state.baseline);
            if let Some(meta) = head
                .segments
                .iter()
                .find(|s| original.is_none_or(|paths| paths.contains(&s.lookup)))
            {
                self.base = Some(meta.id);
                self.base_bytes = compaction::bytes(directory, meta)?;
            }
        }
        let mut live: HashSet<_> = head.segments.iter().map(|s| s.id).collect();
        self.workspace.retain(|(id, _)| live.remove(id));
        for meta in &head.segments {
            if Some(meta.id) != self.base && live.contains(&meta.id) {
                self.workspace
                    .push((meta.id, compaction::bytes(directory, meta)?));
            }
        }
        Ok(())
    }

    fn bytes(&self) -> u64 {
        self.workspace.iter().map(|(_, size)| size).sum()
    }

    fn promote(&self) -> bool {
        self.workspace
            .first()
            .is_some_and(|&(_, size)| size >= percent(self.base_bytes, PROMOTION))
    }

    fn due(&self) -> bool {
        self.promote()
            || (self.workspace.len() > 1
                && u128::from(self.bytes()) * 100
                    > u128::from(self.base_bytes) * u128::from(TRIGGER))
    }
}

// Compact only the committed mapping. A successful merge starts a new
// history chain, independent of both the inputs and the worktree overlay.
fn workspace_view(
    directory: &Path,
    manifest: &Manifest,
    layout: &mut Layout,
    head: &Snapshot,
) -> Result<Option<Snapshot>> {
    if !layout.due() {
        return Ok(None);
    }
    let target = layout.bytes() - percent(layout.bytes(), REDUCTION);
    let mut clean = manifest.clone();
    clean.segments.clone_from(&head.segments);
    for (doc, cached) in clean.documents.iter_mut().zip(&head.documents) {
        if let Some(cached) = cached {
            doc.clone_from(&cached.document);
        } else {
            doc.active = false;
        }
    }
    while layout.promote() || layout.bytes() > target {
        if layout.promote() {
            let (oldest, size) = layout.workspace.remove(0);
            if let Some(base) = layout
                .base
                .filter(|id| clean.segments.iter().any(|s| s.id == *id))
            {
                let id = next_segment_id(directory);
                let merged = compaction::merge(directory, &mut clean, &[base, oldest], id)?;
                layout.base = Some(id);
                layout.base_bytes = merged.output_bytes;
            } else {
                // All B documents have already been superseded.
                layout.base = Some(oldest);
                layout.base_bytes = size;
            }
            break;
        }
        if layout.workspace.len() < 2 {
            break;
        }
        let mut bytes = 0;
        let mut inputs = Vec::new();
        // Include enough younger bytes to cover the outstanding reduction.
        // Even incompressible input makes progress by dropping at least one ID.
        let remaining = (layout.bytes() - target).saturating_add(layout.workspace[0].1);
        for &(id, size) in layout.workspace.iter().take(compaction::MAX_MERGE_INPUTS) {
            inputs.push(id);
            bytes += size;
            if inputs.len() >= 2 && bytes >= remaining {
                break;
            }
        }
        let id = next_segment_id(directory);
        let merged = compaction::merge(directory, &mut clean, &inputs, id)?;
        layout
            .workspace
            .splice(..inputs.len(), [(id, merged.output_bytes)]);
    }
    let mut documents = head.documents.clone();
    for (cached, doc) in documents.iter_mut().zip(clean.documents) {
        if let Some(cached) = cached {
            cached.document.segment_id = doc.segment_id;
        }
    }
    Ok(Some(Snapshot {
        checkpoint: None,
        documents,
        segments: clean.segments,
    }))
}

fn update(
    directory: &Path,
    budget: MemoryBudget,
    mut manifest: Manifest,
    current: Vec<FileState>,
    previous: Option<&Manifest>,
    validated: &[segment::Segment],
) -> Result<(Manifest, usize, usize, compaction::Summary)> {
    let initial = previous.is_none();
    // refresh already checked this manifest under the writer lock.
    let cached = previous
        .map(|m| state_for(directory, m))
        .transpose()?
        .flatten();
    let tree_id = manifest.git_tree.clone().context("missing Git tree")?;
    let head = manifest.git_head.clone().context("missing Git HEAD")?;
    let Published {
        mut state,
        undo,
        checkpoints,
        layouts,
    } = cached.unwrap_or_else(|| Published {
        checkpoints: Vec::new(),
        layouts: HashMap::new(),
        undo: None,
        state: State {
            version: CACHE_VERSION,
            epoch: next_segment_id(directory),
            manifest: [0; 20],
            oids: vec![None; manifest.documents.len()],
            baseline: tree_id.clone(),
            active: tree_id.clone(),
            commits: HashMap::new(),
            roots: HashMap::new(),
            registries: HashMap::new(),
        },
    });
    let mut registry = manifest
        .registry
        .clone()
        .filter(|r| r.epoch == state.epoch && state.registries.get(&r.count) == Some(&r.digest))
        .unwrap_or(crate::manifest::RegistryIdentity {
            epoch: state.epoch,
            count: 0,
            digest: [0; 20],
        });
    let old_oids = std::mem::take(&mut state.oids);
    let old_documents = previous.map_or_else(
        || std::borrow::Cow::Owned(manifest.documents.clone()),
        |m| std::borrow::Cow::Borrowed(m.documents.as_slice()),
    );
    let old_states: HashMap<_, _> = manifest
        .source_state
        .iter()
        .map(|s| (s.path.as_path(), s))
        .collect();
    let mut ids: HashMap<_, _> = manifest
        .documents
        .iter()
        .enumerate()
        .map(|(id, doc)| (doc.path.clone(), id as u32))
        .collect();
    for source in &current {
        if !ids.contains_key(&source.path) {
            let id = u32::try_from(manifest.documents.len()).context("too many documents")?;
            ids.insert(source.path.clone(), id);
            manifest.documents.push(Document {
                path: source.path.clone(),
                len: source.len,
                modified_nanos: source.modified_nanos,
                active: false,
                searchable: false,
                segment_id: 0,
            });
        }
    }
    for document in &manifest.documents[registry.count..] {
        let mut bytes = registry.digest.to_vec();
        bytes.extend(bincode::serde::encode_to_vec(&document.path, config())?);
        registry.digest = blob_id(Oid::hash_object(ObjectType::Blob, &bytes)?);
        registry.count += 1;
    }
    state.registries.insert(registry.count, registry.digest);
    manifest.registry = Some(registry.clone());
    let current_by_id: HashMap<_, _> = current.iter().map(|s| (ids[&s.path] as usize, s)).collect();
    let mut contents = InitialContents::default();
    let mut buffered = HashSet::new();
    if initial {
        let limit = (budget.record_bytes(budget.workers(current.len())) / 4).min(32 * 1024 * 1024);
        // Favor small files to eliminate more opens and metadata operations.
        let mut order: Vec<_> = current.iter().collect();
        order.sort_unstable_by_key(|source| source.len);
        for source in order {
            if source.len > 1024 * 1024 {
                break;
            }
            let bytes = source.len as usize + 1;
            if contents.reserved + bytes > limit {
                break;
            }
            contents.reserved += bytes;
            buffered.insert(ids[&source.path] as usize);
        }
        contents.files = (0..manifest.documents.len()).map(|_| None).collect();
    }
    let hashes: Vec<_> = current
        .par_iter()
        .map(|source| -> Result<_> {
            let id = ids[&source.path] as usize;
            let unchanged = old_states
                .get(source.path.as_path())
                .is_some_and(|old| *old == source);
            let mut bytes = None;
            let oid = if unchanged && let Some(oid) = old_oids.get(id).copied().flatten() {
                oid
            } else {
                check_source(&manifest.root, source)?;
                if buffered.contains(&id) {
                    let mut data = Vec::with_capacity(source.len as usize + 1);
                    File::open(manifest.root.join(&source.path))?
                        .take(source.len + 1)
                        .read_to_end(&mut data)?;
                    check_source(&manifest.root, source)?;
                    anyhow::ensure!(
                        data.len() as u64 == source.len,
                        "file changed while reading: {}",
                        source.path.display()
                    );
                    let oid = blob_id(Oid::hash_object(ObjectType::Blob, &data)?);
                    bytes = Some(data.into_boxed_slice());
                    oid
                } else {
                    let oid = blob_id(Oid::hash_file(
                        ObjectType::Blob,
                        manifest.root.join(&source.path),
                    )?);
                    check_source(&manifest.root, source)?;
                    oid
                }
            };
            Ok((id, oid, unchanged, bytes))
        })
        .collect::<Result<_>>()?;
    let mut working_oids = vec![None; manifest.documents.len()];
    // Legacy migration can reuse a document only if its old metadata still
    // describes the bytes just hashed. Never hash new bytes as an old version.
    let mut previous_oids = old_oids;
    previous_oids.resize(manifest.documents.len(), None);
    for (id, oid, unchanged, bytes) in hashes {
        if let Some(slot) = contents.files.get_mut(id) {
            *slot = bytes;
        }
        working_oids[id] = Some(oid);
        if unchanged && old_documents.get(id).is_some_and(|d| d.active) {
            previous_oids[id] = Some(oid);
        }
    }
    let repo = Repository::discover(&manifest.root)?;
    // Both an overlay refresh and a new child commit can use the last
    // publication. Other branches still resolve their own immutable layers.
    let resolve = |id: &str| {
        if id == state.active
            && let (Some(undo), Some(old)) = (&undo, previous)
            && let Some(mut snapshot) = undo.restore(directory, old, &previous_oids, validated)
        {
            snapshot.checkpoint = Some(id.to_owned());
            return Some(snapshot);
        }
        snapshot_for(directory, &state, id, &manifest, validated, &checkpoints)
    };
    let cached_base = resolve(&tree_id);
    let base_missing = cached_base.is_none();
    let mut base = cached_base.unwrap_or_default();
    // Prefer a known Git parent on branch switches. Otherwise skip directly
    // from the last observed tree. Never link a damaged layer to a descendant.
    let parent = if base_missing && !state.roots.contains_key(&tree_id) && !state.roots.is_empty() {
        let commit = repo.find_commit(Oid::from_str(&head)?)?;
        Some(
            commit
                .parent_ids()
                .find_map(|id| state.commits.get(&id.to_string()))
                .unwrap_or(&state.active)
                .clone(),
        )
    } else {
        None
    };
    let mut prior_base = parent.as_deref().and_then(resolve);
    let tree = repo.find_tree(Oid::from_str(&tree_id)?)?;
    let workdir = repo
        .workdir()
        .context("Git repository has no worktree")?
        .canonicalize()?;
    let prefix = manifest
        .root
        .strip_prefix(&workdir)
        .context("search root is outside Git worktree")?;
    let mut metas: HashMap<_, _> = manifest
        .segments
        .iter()
        .chain(&base.segments)
        .chain(prior_base.iter().flat_map(|base| &base.segments))
        .map(|meta| (meta.id, meta.clone()))
        .collect();
    // Diff paths are relative to the searched subtree, so they map directly
    // to document IDs without repository-prefix allocations per document.
    let scoped = |tree: &git2::Tree<'_>| -> Result<Option<git2::Tree<'_>>> {
        if prefix.as_os_str().is_empty() {
            return Ok(Some(repo.find_tree(tree.id())?));
        }
        match tree.get_path(prefix) {
            Ok(entry) if entry.kind() == Some(ObjectType::Tree) => {
                Ok(Some(repo.find_tree(entry.id())?))
            }
            Ok(_) => Ok(None),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    };
    let target_tree = scoped(&tree)?;
    let mut changes = if initial {
        initial_tree_oids(&repo, target_tree.as_ref(), &manifest.documents)?
    } else {
        HashMap::new()
    };
    let mut displaced = HashMap::new();
    let mut inherited = None;
    if base_missing
        && let Some(prior) = &mut prior_base
        && let Some(parent) = parent
        && let Ok(prior_tree) = repo.find_tree(Oid::from_str(&parent)?)
    {
        let prior_tree = scoped(&prior_tree)?;
        if prior_tree.is_some() || target_tree.is_some() {
            let diff = repo.diff_tree_to_tree(prior_tree.as_ref(), target_tree.as_ref(), None)?;
            for delta in diff.deltas() {
                if let Some(path) = delta.old_file().path()
                    && let Some(&id) = ids.get(path)
                {
                    changes.insert(id as usize, None);
                }
                let file = delta.new_file();
                if let Some(path) = file.path()
                    && let Some(&id) = ids.get(path)
                {
                    let oid = match file.mode() {
                        git2::FileMode::Blob | git2::FileMode::BlobExecutable
                            if !file.id().is_zero() =>
                        {
                            Some(file.id())
                        }
                        _ => None,
                    };
                    changes.insert(id as usize, oid);
                }
            }
        }
        // The prior snapshot remains on disk. Transfer its validated mapping
        // in memory; unchanged entries require neither cloning nor hashing.
        base.checkpoint = prior.checkpoint.take();
        base.documents = std::mem::take(&mut prior.documents);
        for &id in changes.keys() {
            if let Some(slot) = base.documents.get_mut(id)
                && let Some(cached) = slot.take()
            {
                displaced.insert(id, cached);
            }
        }
        inherited = Some(parent);
    }
    base.documents.resize(manifest.documents.len(), None);
    let mut pending_base = Vec::new();
    for (id, doc) in manifest.documents.iter().enumerate() {
        if !base_missing || base.documents[id].is_some() {
            continue;
        }
        // Only unresolved entries need a path lookup. Older manifests can
        // contain duplicate IDs; retain the latest registry entry.
        if ids[&doc.path] as usize != id {
            continue;
        }
        let git_oid = match changes.get(&id) {
            Some(Some(oid)) => *oid,
            Some(None) => continue,
            None => {
                let Some(tree) = &target_tree else { continue };
                match tree.get_path(&doc.path) {
                    Ok(entry) if matches!(entry.filemode(), 0o100644 | 0o100755) => entry.id(),
                    Ok(_) => continue,
                    Err(e) if e.code() == git2::ErrorCode::NotFound => continue,
                    Err(e) => return Err(e.into()),
                }
            }
        };
        let oid = blob_id(git_oid);
        let reusable = old_documents
            .get(id)
            .filter(|doc| doc.active && previous_oids[id] == Some(oid))
            .cloned()
            .or_else(|| {
                displaced
                    .get(&id)
                    .or_else(|| {
                        prior_base
                            .as_ref()
                            .and_then(|base| base.documents.get(id))
                            .and_then(Option::as_ref)
                    })
                    .filter(|cached| cached.oid == oid)
                    .map(|cached| cached.document.clone())
            });
        if let Some(document) = reusable {
            base.documents[id] = Some(CachedDocument { oid, document });
        } else {
            let source = if working_oids[id] == Some(oid) {
                Source {
                    id: id as u32,
                    state: (*current_by_id[&id]).clone(),
                    blob: None,
                }
            } else {
                let blob = repo.find_blob(git_oid)?;
                Source {
                    id: id as u32,
                    state: FileState {
                        path: doc.path.clone(),
                        len: blob.size() as u64,
                        modified_nanos: 0,
                    },
                    blob: Some(oid),
                }
            };
            pending_base.push(source);
            // Filled with the new segment reference after extraction.
            base.documents[id] = Some(CachedDocument {
                oid,
                document: doc.clone(),
            });
        }
        changes.insert(id, Some(git_oid));
    }
    let durable = initial || !compaction::small_base(directory, &manifest)?;
    if let Some((files, meta)) = extract(
        &manifest.root,
        repo.path(),
        directory,
        budget,
        &pending_base,
        durable,
        &contents,
    )? {
        for file in files {
            let id = file.id as usize;
            base.documents[id].as_mut().unwrap().document = document(file, meta.id);
        }
        metas.insert(meta.id, meta);
    }
    let mut base_ids: HashSet<_> = base
        .documents
        .iter()
        .flatten()
        .filter(|d| d.document.searchable)
        .map(|d| d.document.segment_id)
        .collect();
    base.segments = metas
        .values()
        .filter(|s| base_ids.contains(&s.id))
        .cloned()
        .collect();
    base.segments.sort_unstable_by_key(|s| s.id);
    // Also reclaim redundant views written by older versions. Even on a
    // dirty worktree the replacement root must describe the committed tree.
    let mut replace_history = !checkpoints.is_empty();
    let mut layout = base
        .checkpoint
        .as_ref()
        .and_then(|id| layouts.get(id))
        .cloned()
        .unwrap_or_default();
    layout.sync(directory, &state, &base)?;
    // Editing O or revisiting an existing checkpoint must not trigger another
    // round of synchronous maintenance for the same committed state.
    if base.checkpoint.as_deref() != Some(&tree_id)
        && let Some(view) = workspace_view(directory, &manifest, &mut layout, &base)?
    {
        base_ids = view.segments.iter().map(|s| s.id).collect();
        for meta in &view.segments {
            metas.entry(meta.id).or_insert_with(|| meta.clone());
        }
        base = view;
        replace_history = true;
    }

    for document in &mut manifest.documents {
        document.active = false;
    }
    let mut pending_work = Vec::new();
    let mut reused = 0;
    for source in &current {
        let id = ids[&source.path] as usize;
        let oid = working_oids[id].unwrap();
        let reusable = base.documents[id]
            .as_ref()
            .filter(|cached| cached.oid == oid)
            .map(|cached| &cached.document)
            .or_else(|| {
                old_documents
                    .get(id)
                    .filter(|doc| doc.active && previous_oids[id] == Some(oid))
            });
        if let Some(document) = reusable {
            let active = &mut manifest.documents[id];
            active.active = true;
            active.len = source.len;
            active.modified_nanos = source.modified_nanos;
            active.searchable = document.searchable;
            active.segment_id = document.segment_id;
            if !old_states
                .get(source.path.as_path())
                .is_some_and(|old| *old == source)
            {
                reused += 1;
            }
        } else {
            pending_work.push(Source {
                id: id as u32,
                state: source.clone(),
                blob: None,
            });
        }
    }
    if let Some((files, meta)) = extract(
        &manifest.root,
        repo.path(),
        directory,
        budget,
        &pending_work,
        durable,
        &contents,
    )? {
        for file in files {
            let id = file.id as usize;
            manifest.documents[id] = document(file, meta.id);
        }
        metas.insert(meta.id, meta);
    }
    let indexed = pending_base.len() + pending_work.len();
    let active_ids: HashSet<_> = manifest
        .documents
        .iter()
        .filter(|d| d.active && d.searchable)
        .map(|d| d.segment_id)
        .collect();
    manifest.segments = metas
        .into_values()
        .filter(|s| active_ids.contains(&s.id))
        .collect();
    manifest.segments.sort_unstable_by_key(|s| s.id);
    // Keep the commit baseline separate. Compact only the workspace overlay,
    // so a large abandoned edit never rewrites its immutable baseline.
    let overlay: Vec<_> = manifest
        .segments
        .iter()
        .filter(|s| !base_ids.contains(&s.id))
        .map(|s| s.id)
        .collect();
    let summary = if !pending_work.is_empty() && overlay.len() > MAX_OVERLAY_SEGMENTS {
        let inputs = &overlay[..overlay.len().min(compaction::MAX_MERGE_INPUTS)];
        compaction::merge(directory, &mut manifest, inputs, next_segment_id(directory))?
    } else {
        compaction::Summary::default()
    };
    // Keep O out of the historical mapping, including on a merge.
    manifest.source_state = current;
    if !initial {
        manifest.generation += 1;
    }
    let undo = OverlayUndo::capture(&base, &manifest, &working_oids);
    state.oids = working_oids;
    let encoded_manifest = manifest::encode(&manifest)?;
    manifest.publication = manifest::publication(&encoded_manifest);
    state.manifest = manifest
        .publication
        .context("missing publication identity")?;
    state.active.clone_from(&tree_id);
    state.commits.insert(head, tree_id.clone());
    let mut published = Published {
        state,
        undo: Some(undo),
        checkpoints,
        layouts,
    };
    if replace_history {
        replace_root(directory, &manifest, &mut published, base, layout)?;
    } else {
        let state = &mut published.state;
        published.layouts.retain(|tree, _| *tree == state.baseline);
        published.layouts.insert(tree_id.clone(), layout);
        if base_missing {
            let mut changes: Vec<_> = changes
                .into_keys()
                .map(|id| (id, base.documents[id].take()))
                .filter(|(_, value)| inherited.is_some() || value.is_some())
                .collect();
            changes.sort_unstable_by_key(|(id, _)| *id);
            let introduced: HashSet<_> = changes
                .iter()
                .filter_map(|(_, value)| {
                    let doc = &value.as_ref()?.document;
                    doc.searchable.then_some(doc.segment_id)
                })
                .collect();
            base.segments.retain(|meta| introduced.contains(&meta.id));
            state.roots.insert(
                tree_id.clone(),
                base.segments
                    .iter()
                    .flat_map(|s| [s.lookup.clone(), s.postings.clone()])
                    .collect(),
            );
            let layer = Layer {
                root: manifest.root.clone(),
                tree: tree_id.clone(),
                parent: inherited,
                registry,
                changes,
                segments: base.segments,
            };
            write(&snapshot_path(directory, state.epoch, &tree_id), &layer)?;
        }
    }
    write(&state_path(directory), &published)?;
    write_manifest_bytes(
        &directory.join(manifest::FILE_NAME),
        &encoded_manifest,
        durable,
    )?;
    collect_garbage_with_state(directory, &manifest, &published)?;
    Ok((manifest, indexed, reused, summary))
}

// Materialize a standalone committed snapshot before retiring its ancestors.
// Files are unlinked only after the state and active manifest have both landed.
fn replace_root(
    directory: &Path,
    manifest: &Manifest,
    published: &mut Published,
    head: Snapshot,
    layout: Layout,
) -> Result<()> {
    let state = &mut published.state;
    let tree = &state.active;
    let layer = Layer {
        root: manifest.root.clone(),
        tree: tree.clone(),
        parent: None,
        registry: manifest.registry.clone().context("missing registry")?,
        changes: head
            .documents
            .into_iter()
            .enumerate()
            .filter(|(_, value)| value.is_some())
            .collect(),
        segments: head.segments,
    };
    write(&snapshot_path(directory, state.epoch, tree), &layer)?;
    state.baseline.clone_from(tree);
    state.roots.clear();
    state.roots.insert(
        tree.clone(),
        layer
            .segments
            .iter()
            .flat_map(|s| [s.lookup.clone(), s.postings.clone()])
            .collect(),
    );
    state.commits.retain(|_, id| id == tree);
    state
        .registries
        .retain(|count, _| *count == layer.registry.count);
    published.checkpoints.clear();
    published.layouts.clear();
    published.layouts.insert(tree.clone(), layout);
    Ok(())
}

pub(super) fn compacted(directory: &Path, manifest: &mut Manifest) -> Result<Vec<u8>> {
    let old = manifest::read(&directory.join(manifest::FILE_NAME))?;
    let encoded = manifest::encode(manifest)?;
    manifest.publication = manifest::publication(&encoded);
    if let Some(mut published) = state_for(directory, &old)?
        && let Some(publication) = manifest.publication
    {
        published.state.manifest = publication;
        // A clean manual merge is itself a committed view. A mixed merge
        // must preserve the original HEAD mapping for undo.
        if let Some(undo) = &published.undo
            && undo.entries.is_empty()
            && let Some(head) = undo.restore(directory, manifest, &published.state.oids, &[])
        {
            let mut layout = Layout::default();
            if let Some(first) = manifest.segments.first() {
                layout.base = Some(first.id);
                layout.base_bytes = compaction::bytes(directory, first)?;
            }
            layout.sync(directory, &published.state, &head)?;
            replace_root(directory, manifest, &mut published, head, layout)?;
        }
        published.undo = None;
        write(&state_path(directory), &published)?;
    }
    Ok(encoded)
}

/// Writers hold write.lock; readers hold read.lock only while opening mmaps.
/// Unix mappings survive unlink. Other platforms defer segment reclamation.
pub(super) fn collect_garbage(directory: &Path, manifest: &Manifest) -> Result<()> {
    let Some(published) = state_for(directory, manifest)? else {
        return Ok(());
    };
    collect_garbage_with_state(directory, manifest, &published)
}

fn collect_garbage_with_state(
    directory: &Path,
    manifest: &Manifest,
    published: &Published,
) -> Result<()> {
    let Published {
        state,
        undo,
        checkpoints,
        ..
    } = published;
    {
        let mut live: HashSet<PathBuf> = manifest
            .segments
            .iter()
            .flat_map(|s| [s.lookup.clone(), s.postings.clone()])
            .collect();
        // An overlay can hide every document in a W checkpoint.
        if let Some(patch) = undo {
            for meta in &patch.hidden_segments {
                live.insert(meta.lookup.clone());
                live.insert(meta.postings.clone());
            }
        }
        let mut roots = HashSet::from([state_path(directory)]);
        for checkpoint in checkpoints {
            roots.insert(checkpoint_path(directory, state.epoch, &checkpoint.tree));
            live.extend(checkpoint.files.iter().cloned());
        }
        for (tree, segments) in &state.roots {
            roots.insert(snapshot_path(directory, state.epoch, tree));
            live.extend(segments.iter().cloned());
        }
        let guard = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("read.lock"))?;
        guard.lock()?;
        #[cfg(unix)]
        if let Ok(entries) = fs::read_dir(directory.join("segments")) {
            for entry in entries {
                let entry = entry?;
                let path = PathBuf::from("segments").join(entry.file_name());
                if matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("lookup" | "postings")
                ) && !live.contains(&path)
                {
                    fs::remove_file(entry.path())?;
                }
            }
        }
        for entry in fs::read_dir(directory.join("snapshots"))? {
            let entry = entry?;
            if entry.path().extension().is_some_and(|e| e == "bin")
                && !roots.contains(&entry.path())
            {
                fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn cached_index() -> (tempfile::TempDir, PathBuf, DiskIndex) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let directory = temp.path().join("index");
        let repo = Repository::init(&root).unwrap();
        fs::write(root.join("x"), "original needle\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("x")).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let signature = git2::Signature::now("Test", "test@example.invalid").unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "initial", &tree, &[])
            .unwrap();
        super::super::build(&root, Some(&directory), "32".parse().unwrap()).unwrap();
        let loaded = super::super::load(&root, Some(&directory)).unwrap();
        (temp, directory, loaded)
    }

    #[test]
    fn byte_policy_uses_strict_trigger_and_inclusive_oldest_threshold() {
        let mut layout = Layout {
            base: Some(1),
            base_bytes: 1000,
            workspace: vec![(10, 299), (2, 701)],
        };
        assert!(!layout.due());
        layout.workspace[1].1 += 1;
        assert!(layout.due());
        assert!(!layout.promote(), "younger segment must wait");
        layout.workspace = vec![(10, 699)];
        assert!(!layout.due());
        layout.workspace[0].1 += 1;
        assert!(layout.promote());
        assert_eq!(percent(101, REDUCTION), 31);
    }

    #[test]
    fn v6_upgrade_preserves_history_before_first_byte_check() {
        let (_temp, directory, mut index) = cached_index();
        let mut old = state_for(&directory, &index.manifest).unwrap().unwrap();
        old.state.version = 6;
        write(
            &state_path(&directory),
            &(&old.state, old.undo, old.checkpoints),
        )
        .unwrap();
        fs::write(index.manifest.root.join("x"), "dirty version").unwrap();
        super::super::refresh(&mut index, Some(&directory), "32".parse().unwrap()).unwrap();
        let upgraded = state_for(&directory, &index.manifest).unwrap().unwrap();
        assert_eq!(upgraded.state.epoch, old.state.epoch);
        assert_eq!(upgraded.state.roots, old.state.roots);
        assert!(upgraded.layouts[&old.state.active].base_bytes > 0);
    }

    #[test]
    fn overlay_undo_restores_hidden_segment_without_layer_reads() {
        let (_temp, directory, mut index) = cached_index();
        let root = index.manifest.root.clone();
        let original = index.manifest.segments.clone();
        let budget = "32".parse().unwrap();
        let refresh = |index: &mut DiskIndex| {
            super::super::refresh(index, Some(&directory), budget).unwrap();
            assert_eq!(LAYER_READS.get(), 0);
        };
        LAYER_READS.set(0);
        fs::write(root.join("x"), "new content").unwrap();
        fs::write(root.join("y"), "untracked").unwrap();
        refresh(&mut index);
        let published = state_for(&directory, &index.manifest).unwrap().unwrap();
        let undo = published.undo.unwrap();
        assert_eq!(undo.entries.len(), 2);
        assert_eq!(undo.hidden_segments, original);
        fs::write(root.join("x"), "another edit").unwrap();
        refresh(&mut index);
        fs::remove_file(root.join("x")).unwrap();
        refresh(&mut index);
        fs::remove_file(root.join("y")).unwrap();
        fs::write(root.join("x"), "original needle\n").unwrap();
        refresh(&mut index);
        assert_eq!(index.manifest.segments, original);
        let published = state_for(&directory, &index.manifest).unwrap().unwrap();
        assert!(published.undo.unwrap().entries.is_empty());
    }

    #[test]
    fn explicit_compaction_invalidates_overlay_undo_until_next_refresh() {
        let (_temp, directory, mut index) = cached_index();
        let root = index.manifest.root.clone();
        let original = index.manifest.segments.clone();
        let budget = "32".parse().unwrap();
        fs::write(root.join("y"), "extra content").unwrap();
        super::super::refresh(&mut index, Some(&directory), budget).unwrap();
        super::super::compact(&root, Some(&directory), false).unwrap();
        let mut compacted = super::super::load(&root, Some(&directory)).unwrap();
        assert_ne!(compacted.manifest.segments, original);
        LAYER_READS.set(0);
        fs::remove_file(root.join("y")).unwrap();
        super::super::refresh(&mut compacted, Some(&directory), budget).unwrap();
        assert_eq!(LAYER_READS.get(), 1);
        assert_eq!(compacted.manifest.segments, original);
        fs::write(root.join("x"), "new overlay").unwrap();
        super::super::refresh(&mut compacted, Some(&directory), budget).unwrap();
        assert_eq!(LAYER_READS.get(), 1);
    }

    #[test]
    fn v5_upgrade_preserves_undo_and_history() {
        let (_temp, directory, mut index) = cached_index();
        let budget = "32".parse().unwrap();
        let path = index.manifest.root.join("x");
        let original = index.manifest.segments.clone();
        fs::write(&path, "dirty version").unwrap();
        super::super::refresh(&mut index, Some(&directory), budget).unwrap();
        let mut old = state_for(&directory, &index.manifest).unwrap().unwrap();
        old.state.version = 5;
        write(&state_path(&directory), &(&old.state, old.undo)).unwrap();
        LAYER_READS.set(0);
        fs::write(path, "original needle\n").unwrap();
        super::super::refresh(&mut index, Some(&directory), budget).unwrap();
        assert_eq!(LAYER_READS.get(), 0);
        assert_eq!(index.manifest.segments, original);
        let upgraded = state_for(&directory, &index.manifest).unwrap().unwrap();
        assert_eq!(upgraded.state.epoch, old.state.epoch);
        assert!(upgraded.checkpoints.is_empty());
    }

    #[test]
    fn v4_replays_once_and_keeps_the_baseline() {
        let (_temp, directory, mut index) = cached_index();
        let mut old = state_for(&directory, &index.manifest)
            .unwrap()
            .unwrap()
            .state;
        old.version = 4;
        write(&state_path(&directory), &old).unwrap();
        LAYER_READS.set(0);
        for contents in ["edited", "edited again"] {
            fs::write(index.manifest.root.join("x"), contents).unwrap();
            super::super::refresh(&mut index, Some(&directory), "32".parse().unwrap()).unwrap();
            assert_eq!(LAYER_READS.get(), 1);
        }
        let published = state_for(&directory, &index.manifest).unwrap().unwrap();
        assert_eq!(published.state.epoch, old.epoch);
        assert_eq!(published.state.baseline, old.baseline);
        assert!(published.undo.is_some());
    }

    #[test]
    fn unchanged_search_keeps_manifest_records_mapped() {
        let (_temp, directory, index) = cached_index();
        let mut query =
            super::super::load_for_search(&index.manifest.root, Some(&directory)).unwrap();
        assert!(query.manifest.documents.is_empty());
        assert!(query.manifest.source_state.is_empty());
        assert!(matches!(
            super::super::refresh(&mut query, Some(&directory), "32".parse().unwrap()).unwrap(),
            RefreshOutcome::Unchanged
        ));
        assert!(query.mapped.is_some());
        assert!(query.manifest.publication.is_none());
        assert_eq!(query.document_path(0).unwrap(), Path::new("x"));
        fs::write(query.manifest.root.join("z"), "new query content\n").unwrap();
        super::super::refresh(&mut query, Some(&directory), "32".parse().unwrap()).unwrap();
        assert!(query.mapped.is_none());
        assert!(query.manifest.publication.is_some());
        assert_eq!(query.all_document_ids(), vec![0, 1]);
    }

    #[test]
    fn refresh_installs_the_published_view_for_immediate_queries() {
        let (_temp, directory, mut index) = cached_index();
        fs::write(index.manifest.root.join("z"), "distinctive quasar token\n").unwrap();
        super::super::refresh(&mut index, Some(&directory), "32".parse().unwrap()).unwrap();
        assert_eq!(
            index.manifest,
            manifest::read(&directory.join(manifest::FILE_NAME)).unwrap()
        );
        assert_eq!(index.all_document_ids(), vec![0, 1]);
        let gram = ngram::covering_hashes(b"distinctive quasar token", 1)[0];
        assert!(index.postings(gram).unwrap().contains(&1));
    }

    #[test]
    fn publication_mismatch_and_interrupted_publish_disable_cache() {
        let (_temp, directory, index) = cached_index();
        let mut published = state_for(&directory, &index.manifest).unwrap().unwrap();
        let mut next = index.manifest.clone();
        next.generation += 1;
        next.publication = manifest::publication(&manifest::encode(&next).unwrap());
        assert!(state_for(&directory, &next).unwrap().is_none());
        // Model state published before the new active manifest.
        published.state.manifest = next.publication.unwrap();
        write(&state_path(&directory), &published).unwrap();
        assert!(state_for(&directory, &index.manifest).unwrap().is_none());
        assert!(state_for(&directory, &next).unwrap().is_some());
    }

    #[test]
    fn registry_mismatch_and_same_id_different_segment_metadata_are_rejected() {
        let (_temp, directory, index) = cached_index();
        let state = state_for(&directory, &index.manifest)
            .unwrap()
            .unwrap()
            .state;
        let tree = &state.active;
        let path = snapshot_path(&directory, state.epoch, tree);
        let mut snapshot: Layer = read(&path).unwrap();
        snapshot.registry.digest[0] ^= 1;
        write(&path, &snapshot).unwrap();
        assert!(
            snapshot_for(
                &directory,
                &state,
                tree,
                &index.manifest,
                &index.segments,
                &[]
            )
            .is_none()
        );
        snapshot.registry.digest[0] ^= 1;
        // Matching ID alone must never bypass opening a distinct segment.
        snapshot.segments[0].lookup = "segments/missing.lookup".into();
        write(&path, &snapshot).unwrap();
        assert!(
            snapshot_for(
                &directory,
                &state,
                tree,
                &index.manifest,
                &index.segments,
                &[]
            )
            .is_none()
        );
    }

    #[test]
    fn mapped_readers_survive_refresh_and_openers_block_collection() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let directory = temp.path().join("index");
        let repo = Repository::init(&root).unwrap();
        let commit = || {
            let mut index = repo.index().unwrap();
            index.add_path(Path::new("x")).unwrap();
            index.add_path(Path::new("z")).unwrap();
            index.write().unwrap();
            let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
            let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
            let parents: Vec<_> = parent.iter().collect();
            let signature = git2::Signature::now("Test", "test@example.invalid").unwrap();
            repo.commit(
                Some("HEAD"),
                &signature,
                &signature,
                "version",
                &tree,
                &parents,
            )
            .unwrap();
        };
        fs::write(root.join("z"), "stable file").unwrap();
        fs::write(root.join("x"), "original needle\n").unwrap();
        commit();
        let budget = "32".parse().unwrap();
        super::super::build(&root, Some(&directory), budget).unwrap();
        let original = super::super::load(&root, Some(&directory)).unwrap();
        let old_path = directory.join(&original.manifest.segments[0].lookup);
        LAYER_READS.set(0);
        for version in 0..12 {
            fs::write(root.join("x"), format!("changed version {version}\n")).unwrap();
            commit();
            let mut current = super::super::load(&root, Some(&directory)).unwrap();
            super::super::refresh(&mut current, Some(&directory), budget).unwrap();
        }
        assert_eq!(
            LAYER_READS.get(),
            0,
            "child commits should reuse the active parent"
        );
        assert!(!old_path.exists(), "rolled base must be unlinked");
        let current = super::super::load(&root, Some(&directory)).unwrap();
        let state = state_for(&directory, &current.manifest)
            .unwrap()
            .unwrap()
            .state;
        let mut tree = state.active;
        for _ in 1..state.roots.len() {
            let layer: Layer = read(&snapshot_path(&directory, state.epoch, &tree)).unwrap();
            assert_eq!(layer.changes.len(), 1);
            tree = layer.parent.unwrap();
        }
        assert_eq!(tree, state.baseline);
        let gram = ngram::covering_hashes(b"original needle", 1)[0];
        assert_eq!(original.postings(gram).unwrap(), vec![0]);
        let reader = reader_lock(&directory).unwrap();
        let writer = File::open(directory.join("read.lock")).unwrap();
        assert!(writer.try_lock().is_err());
        drop(reader);
        writer.try_lock().unwrap();
    }
}

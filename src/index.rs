use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use crate::manifest::{self, FileState};
pub use crate::manifest::{Document, Manifest};
use anyhow::{Context, Result, bail};
use ignore::{DirEntry, WalkBuilder, WalkState};
use rayon::prelude::*;

use crate::{
    build::{CHUNK_BYTES, MemoryBudget, PostingsBuilder},
    compaction, git_state, ngram, segment,
};

#[cfg(target_os = "macos")]
mod bulk;

#[cfg(target_os = "macos")]
pub(crate) mod events;

mod snapshots;

const VERSION: u32 = 11;
// Small snapshots do not amortize the parallel walker's worker startup and
// shutdown costs. This hint only selects how to walk; every file is checked.
const MAX_SERIAL_WALK_FILES: usize = 512;

// Each walker owns its batch and publishes it once, when traversal finishes.
// File metadata checks must not contend on a shared lock for every file.
struct FileCollector<'a> {
    root: &'a Path,
    batches: &'a Mutex<Vec<Result<Vec<FileState>>>>,
    files: Result<Vec<FileState>>,
}

impl FileCollector<'_> {
    fn visit(&mut self, entry: std::result::Result<DirEntry, ignore::Error>) -> WalkState {
        let state = entry
            .map_err(anyhow::Error::from)
            .and_then(|entry| file_state(self.root, &entry));
        match state {
            Ok(Some(state)) => {
                if let Ok(files) = &mut self.files {
                    files.push(state);
                }
            }
            Ok(None) => {}
            Err(error) => {
                self.files = Err(error);
                return WalkState::Quit;
            }
        }
        WalkState::Continue
    }
}

impl Drop for FileCollector<'_> {
    fn drop(&mut self) {
        self.batches
            .lock()
            .unwrap()
            .push(std::mem::replace(&mut self.files, Ok(Vec::new())));
    }
}

pub struct BuildSummary {
    pub files: usize,
    pub bytes: u64,
    pub ngrams: usize,
    pub index_dir: PathBuf,
}

pub struct Stats {
    pub snapshot_cache: Option<snapshots::Stats>,
    pub root: PathBuf,
    pub files: usize,
    pub source_bytes: u64,
    pub ngrams: u64,
    pub index_bytes: u64,
    pub segments: usize,
    pub git_tree: Option<String>,
    pub middle_segments: usize,
    pub middle_bytes: u64,
    pub base_bytes: u64,
    pub generational: bool,
    pub full_compaction_threshold_bytes: u64,
    pub maintenance_due: bool,
}

pub enum RefreshOutcome {
    Unchanged,
    CommitAdvanced {
        loaded: bool,
    },
    Rebuilt,
    Incremental {
        changed: usize,
        compaction: compaction::Summary,
    },
    Snapshot {
        changed: usize,
        indexed: usize,
        reused: usize,
        compaction: compaction::Summary,
    },
}

pub struct DiskIndex {
    pub manifest: Manifest,
    segments: Vec<segment::Segment>,
    mapped: Option<manifest::view::View>,
}

struct IndexedFile {
    id: u32,
    state: FileState,
    searchable: bool,
    reader: manifest::ReaderProfile,
}

pub fn resolve_root(path: &Path) -> Result<PathBuf> {
    path.canonicalize()
        .with_context(|| format!("cannot access search root {}", path.display()))
}

pub fn resolve_index_dir(root: &Path, requested: Option<&Path>) -> PathBuf {
    match requested {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => root.join(path),
        None => root.join(".coderg-index"),
    }
}

pub fn build(
    path: &Path,
    requested_index_dir: Option<&Path>,
    budget: MemoryBudget,
) -> Result<BuildSummary> {
    let root = resolve_root(path)?;
    let index_dir = resolve_index_dir(&root, requested_index_dir);
    prepare_index_dir(&root, &index_dir)?;
    let _writer = writer_lock(&index_dir)?;
    build_under_writer_lock(root, &index_dir, budget)
}

/// Called only after the initial search load failed and released its reader lock.
pub fn recover_for_search(
    path: &Path,
    requested_index_dir: Option<&Path>,
    budget: MemoryBudget,
) -> Result<DiskIndex> {
    let root = resolve_root(path)?;
    let index_dir = resolve_index_dir(&root, requested_index_dir);
    prepare_index_dir(&root, &index_dir)?;
    let _writer = writer_lock(&index_dir)?;
    // Another process may have published a usable index while we waited.
    match load_for_search(&root, Some(&index_dir)) {
        Ok(index) => return Ok(index),
        Err(error) => eprintln!("coderg: building index ({error})"),
    }
    build_under_writer_lock(root, &index_dir, budget)?;
    load_for_search(path, Some(&index_dir))
}

fn build_under_writer_lock(
    root: PathBuf,
    index_dir: &Path,
    budget: MemoryBudget,
) -> Result<BuildSummary> {
    #[cfg(target_os = "macos")]
    let cursor = events::Cursor::capture(&root);
    let source_state = collect_files(&root, index_dir, None)?;
    #[cfg(target_os = "macos")]
    let large = source_state.len() > events::THRESHOLD;
    let repository_state = git_state::identity(&root)?;
    let mut manifest = Manifest {
        registry: None,
        publication: None,
        version: VERSION,
        root,
        generation: 1,
        git_repository: false,
        git_head: None,
        git_tree: None,
        source_state,
        documents: Vec::new(),
        segments: Vec::new(),
    };
    update_identity(&mut manifest, repository_state);
    let result = if manifest.git_tree.is_some() {
        snapshots::build(index_dir, budget, manifest)
    } else {
        rebuild(index_dir, budget, manifest, true)
    }?;
    #[cfg(target_os = "macos")]
    if large && let Some(cursor) = cursor {
        cursor.save_current(index_dir);
    }
    Ok(result)
}

// The caller holds the writer lock and supplies the current source snapshot.
fn rebuild(
    index_dir: &Path,
    budget: MemoryBudget,
    mut manifest: Manifest,
    durable: bool,
) -> Result<BuildSummary> {
    let segment_id = next_segment_id(index_dir);
    let (indexed, postings) = extract_files(
        &manifest.root,
        index_dir,
        budget,
        manifest
            .source_state
            .iter()
            .cloned()
            .enumerate()
            .map(|(id, state)| (id as u32, state)),
    )?;
    let segment = postings.write_with_durability(segment_id, durable)?;
    let sync_on_growth =
        !durable && compaction::bytes(index_dir, &segment)? >= compaction::MIN_GENERATIONAL_BYTES;
    if sync_on_growth {
        segment::sync_files(index_dir, &segment)?;
    }
    let ngrams = segment.ngrams as usize;
    manifest.documents = indexed
        .iter()
        .map(|file| Document {
            path: file.state.path.clone(),
            len: file.state.len,
            modified_nanos: file.state.modified_nanos,
            active: true,
            searchable: file.searchable,
            reader: file.reader,
            segment_id,
        })
        .collect();
    manifest.segments = vec![segment];
    write_manifest_file(
        &index_dir.join(manifest::FILE_NAME),
        &manifest,
        durable || sync_on_growth,
    )?;
    Ok(BuildSummary {
        files: manifest
            .documents
            .iter()
            .filter(|document| document.searchable)
            .count(),
        bytes: searchable_bytes(&manifest),
        ngrams,
        index_dir: index_dir.to_owned(),
    })
}

pub fn refresh(
    index: &mut DiskIndex,
    requested_index_dir: Option<&Path>,
    budget: MemoryBudget,
) -> Result<RefreshOutcome> {
    let root = index.manifest.root.clone();
    let index_dir = resolve_index_dir(&root, requested_index_dir);
    let mut identity = git_state::identity(&root)?;
    let mut current_state = collect_files(&root, &index_dir, Some(index.source_len()))?;
    if index.same_source(&current_state)? && same_identity(&index.manifest, &identity) {
        return Ok(RefreshOutcome::Unchanged);
    }

    index.materialize()?;

    // Only writers lock. If the published snapshot has not changed, the first
    // scan is still relative to the correct indexed state. Like any worktree
    // scan, it does not freeze source edits made after that scan.
    let _writer = writer_lock(&index_dir)?;
    if !same_publication(&index_dir, &index.manifest)? {
        *index = load(&root, requested_index_dir)?;
        identity = git_state::identity(&root)?;
        current_state = collect_files(&root, &index_dir, Some(index.source_len()))?;
    }
    publish_refresh(index, &index_dir, current_state, identity, budget)
}

// Both full walks and event-based refreshes publish under the writer lock.
fn publish_refresh(
    index: &mut DiskIndex,
    index_dir: &Path,
    current_state: Vec<FileState>,
    identity: Option<git_state::GitIdentity>,
    budget: MemoryBudget,
) -> Result<RefreshOutcome> {
    if identity
        .as_ref()
        .is_some_and(|identity| identity.tree.is_some())
    {
        return snapshots::refresh(index, index_dir, current_state, identity, budget);
    }
    if current_state == index.manifest.source_state {
        if same_identity(&index.manifest, &identity) {
            return Ok(RefreshOutcome::Unchanged);
        }
        let mut manifest = index.manifest.clone();
        manifest.generation += 1;
        update_identity(&mut manifest, identity);
        write_manifest_file(
            &index_dir.join(manifest::FILE_NAME),
            &manifest,
            !compaction::small_base(index_dir, &manifest)?,
        )?;
        return Ok(RefreshOutcome::CommitAdvanced { loaded: false });
    }
    // Always compare with the complete indexed worktree, including dirty
    // content. Git status against the new HEAD cannot describe that diff.
    write_incremental(index, index_dir, current_state, identity, budget)
}

fn same_publication(directory: &Path, loaded: &Manifest) -> Result<bool> {
    let path = directory.join(manifest::FILE_NAME);
    if let Some(identity) = loaded.publication {
        // The loaded payload was checksum-verified. Writers replace manifests
        // atomically, never in place: the same content identity can reuse that
        // validated in-memory object. A changed identity triggers a full load.
        let mut header = [0; 28];
        File::open(path)?.read_exact(&mut header)?;
        return Ok(manifest::publication(&header) == Some(identity));
    }
    Ok(false)
}

fn same_identity(manifest: &Manifest, identity: &Option<git_state::GitIdentity>) -> bool {
    manifest.git_repository == identity.is_some()
        && manifest.git_head.as_ref() == identity.as_ref().and_then(|state| state.head.as_ref())
        && manifest.git_tree.as_ref() == identity.as_ref().and_then(|state| state.tree.as_ref())
}

fn update_identity(manifest: &mut Manifest, identity: Option<git_state::GitIdentity>) {
    manifest.git_repository = identity.is_some();
    manifest.git_head = identity.as_ref().and_then(|state| state.head.clone());
    manifest.git_tree = identity.and_then(|state| state.tree);
}

/// Explicit maintenance operates on indexed content, without scanning source.
/// The writer lock also protects document ownership and segment ID allocation.
pub fn compact(
    path: &Path,
    requested_index_dir: Option<&Path>,
    dry_run: bool,
) -> Result<compaction::Summary> {
    let root = resolve_root(path)?;
    let index_dir = resolve_index_dir(&root, requested_index_dir);
    let _writer = if dry_run {
        None
    } else {
        Some(writer_lock(&index_dir)?)
    };
    let mut manifest = load(&root, requested_index_dir)?.manifest;
    let had_multiple_segments = manifest.segments.len() > 1;
    compaction::prune(&mut manifest);
    let single_segment = compaction::small_base(&index_dir, &manifest)?;
    let inputs: Vec<_> = manifest
        .segments
        .iter()
        .skip(usize::from(!single_segment))
        .take(if single_segment {
            usize::MAX
        } else {
            compaction::MAX_MERGE_INPUTS
        })
        .map(|meta| meta.id)
        .collect();
    if inputs.len() < 2 && !(single_segment && had_multiple_segments) {
        return Ok(compaction::Summary::default());
    }
    if dry_run {
        return compaction::describe(&index_dir, &manifest, &inputs);
    }
    let summary = if single_segment {
        compaction::merge_to_base(&index_dir, &mut manifest, || next_segment_id(&index_dir))?
    } else {
        let id = next_segment_id(&index_dir);
        compaction::merge(&index_dir, &mut manifest, &inputs, id)?
    };
    manifest.generation += 1;
    let encoded = snapshots::compacted(&index_dir, &mut manifest)?;
    write_manifest_bytes(&index_dir.join(manifest::FILE_NAME), &encoded, true)?;
    snapshots::collect_garbage(&index_dir, &manifest)?;
    Ok(summary)
}

fn write_incremental(
    index: &DiskIndex,
    index_dir: &Path,
    current_state: Vec<FileState>,
    identity: Option<git_state::GitIdentity>,
    budget: MemoryBudget,
) -> Result<RefreshOutcome> {
    let mut manifest = index.manifest.clone();
    let changed = changed_file_count(&manifest.source_state, &current_state);
    let small = compaction::small_base(index_dir, &manifest)?;
    let old_states: HashMap<&Path, &FileState> = manifest
        .source_state
        .iter()
        .map(|state| (state.path.as_path(), state))
        .collect();
    let current_paths: HashSet<&Path> = current_state
        .iter()
        .map(|state| state.path.as_path())
        .collect();
    let mut active_by_path: HashMap<PathBuf, u32> = manifest
        .documents
        .iter()
        .enumerate()
        .filter(|(_, document)| document.active)
        .map(|(id, document)| (document.path.clone(), id as u32))
        .collect();

    for document in &mut manifest.documents {
        if document.active && !current_paths.contains(document.path.as_path()) {
            document.active = false;
        }
    }
    let mut pending = Vec::new();
    for state in &current_state {
        let unchanged = old_states
            .get(state.path.as_path())
            .is_some_and(|old| *old == state);
        if unchanged {
            continue;
        }
        let id = match active_by_path.get(&state.path) {
            Some(&id) => id,
            None => {
                let id = u32::try_from(manifest.documents.len())
                    .context("too many documents for a u32 document ID")?;
                manifest.documents.push(Document {
                    path: state.path.clone(),
                    len: state.len,
                    modified_nanos: state.modified_nanos,
                    active: true,
                    searchable: false,
                    reader: Default::default(),
                    segment_id: 0,
                });
                active_by_path.insert(state.path.clone(), id);
                id
            }
        };
        pending.push((id, state.clone()));
    }

    let segment_id = next_segment_id(index_dir);
    let (indexed, changes) = extract_files(&manifest.root, index_dir, budget, pending)?;
    let has_changes = !indexed.is_empty();
    for file in indexed {
        let document = &mut manifest.documents[file.id as usize];
        document.path = file.state.path;
        document.len = file.state.len;
        document.modified_nanos = file.state.modified_nanos;
        document.active = true;
        document.searchable = file.searchable;
        document.reader = file.reader;
        document.segment_id = segment_id;
    }
    manifest.generation += 1;
    update_identity(&mut manifest, identity);
    manifest.source_state = current_state;
    let summary = if small {
        if has_changes {
            manifest
                .segments
                .push(changes.write_with_durability(segment_id, false)?);
        }
        // Count every appended segment, including obsolete versions, just as
        // the old update path retained them until a rebuild. B is excluded.
        if compaction::small_rebuild_due(index_dir, &manifest)? {
            rebuild(index_dir, budget, manifest, false)?;
            return Ok(RefreshOutcome::Rebuilt);
        }
        compaction::Summary::default()
    } else {
        if has_changes {
            manifest.segments.push(changes.write(segment_id)?);
        }
        compaction::prune(&mut manifest);
        let inputs = compaction::automatic_plan(index_dir, &manifest)?;
        if inputs.is_empty() {
            compaction::Summary::default()
        } else {
            let id = next_segment_id(index_dir);
            compaction::merge(index_dir, &mut manifest, &inputs, id)?
        }
    };
    write_manifest_file(&index_dir.join(manifest::FILE_NAME), &manifest, !small)?;
    Ok(RefreshOutcome::Incremental {
        changed,
        compaction: summary,
    })
}

fn extract_files<I>(
    root: &Path,
    index_dir: &Path,
    budget: MemoryBudget,
    files: I,
) -> Result<(Vec<IndexedFile>, PostingsBuilder)>
where
    I: IntoIterator<Item = (u32, FileState)>,
{
    let files: Vec<_> = files.into_iter().collect();
    let workers = budget.workers(files.len());
    let mut postings = PostingsBuilder::new(index_dir, budget.record_bytes(workers));
    if files.is_empty() {
        return Ok((Vec::new(), postings));
    }
    let mut profiles = vec![None; files.len()];
    let next_file = AtomicUsize::new(0);
    std::thread::scope(|scope| -> Result<()> {
        let (sender, receiver) = mpsc::sync_channel(workers);
        for _ in 0..workers {
            let sender = sender.clone();
            let files = &files;
            let next_file = &next_file;
            // Separate producers let the collector use Rayon's parallel sort
            // without blocking Rayon workers on a full channel or a mutex.
            scope.spawn(move || {
                loop {
                    let position = next_file.fetch_add(1, Ordering::Relaxed);
                    let Some((_, state)) = files.get(position) else {
                        break;
                    };
                    let path = root.join(&state.path);
                    let result = hash_file_chunks(&path, |hashes, reader| {
                        sender
                            .send(Ok((position, hashes, reader)))
                            .map_err(|_| anyhow::anyhow!("index build cancelled"))
                    });
                    if let Err(error) = result {
                        let _ = sender.send(Err(error));
                        break;
                    }
                }
            });
        }
        drop(sender);
        for batch in receiver {
            let (position, hashes, reader) = batch?;
            profiles[position] = Some(reader);
            postings.extend(files[position].0, &hashes)?;
        }
        Ok(())
    })?;
    let indexed = files
        .into_iter()
        .zip(profiles)
        .map(|((id, state), profile)| IndexedFile {
            id,
            state,
            searchable: profile.is_some(),
            reader: profile.unwrap_or_default(),
        })
        .collect();
    Ok((indexed, postings))
}

fn hash_file_chunks(
    path: &Path,
    mut emit: impl FnMut(Vec<ngram::GramHash>, manifest::ReaderProfile) -> Result<()>,
) -> Result<()> {
    let file = File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    hash_reader_chunks(
        std::io::BufReader::with_capacity(CHUNK_BYTES, file),
        &mut emit,
    )
    .with_context(|| format!("cannot read {}", path.display()))
}

fn hash_reader_chunks(
    file: impl Read,
    mut emit: impl FnMut(Vec<ngram::GramHash>, manifest::ReaderProfile) -> Result<()>,
) -> Result<()> {
    read_chunks(file, |bytes, reader| {
        emit(ngram::hashes_for_chunk(bytes), reader)
    })
}

fn read_chunks(
    file: impl Read,
    mut emit: impl FnMut(&[u8], manifest::ReaderProfile) -> Result<()>,
) -> Result<()> {
    let mut file = crate::input::decode(file);
    let mut profile = crate::input::ProfileBuilder::default();
    let mut bytes = [0; CHUNK_BYTES];
    let mut retained = 0;
    loop {
        let mut len = retained;
        while len < bytes.len() {
            match file.read(&mut bytes[len..]) {
                Ok(0) => break,
                Ok(count) => {
                    if let Some(nul) = profile.observe(&bytes[len..len + count]) {
                        // The first search fill covers at least the first index
                        // chunk. Only earlier reads (e.g. the BOM probe) can
                        // have yielded lines there. Later chunks overlap and
                        // can straddle search fills: keep the entire prefix
                        // up to the NUL to avoid dropping candidate grams.
                        let end = if retained == 0 { len } else { len + nul };
                        if let Some(last) = memchr::memrchr(b'\n', &bytes[..end]) {
                            emit(&bytes[..=last], profile.reader)?;
                        } else if retained != 0 {
                            // The NUL may be in a final partial line after a full chunk.
                            emit(&[], profile.reader)?;
                        }
                        return Ok(());
                    }
                    len += count;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(error.into());
                }
            }
        }
        if retained > 0 && len == retained {
            break;
        }
        emit(&bytes[..len], profile.reader)?;
        if len < bytes.len() {
            break;
        }
        // The predicate for any gram depends only on its own bytes. Retaining
        // MAX_GRAM - 1 bytes preserves every gram spanning a chunk boundary.
        retained = ngram::MAX_GRAM - 1;
        bytes.copy_within(len - retained..len, 0);
    }
    Ok(())
}

pub fn load(path: &Path, requested_index_dir: Option<&Path>) -> Result<DiskIndex> {
    let root = resolve_root(path)?;
    let index_dir = resolve_index_dir(&root, requested_index_dir);
    // Protect the manifest-to-mmap opening window from snapshot garbage collection.
    // Once mapped, immutable files may be unlinked safely on Unix.
    let _reader = snapshots::reader_lock(&index_dir)?;
    load_under_reader_lock(&root, &index_dir)
}

fn load_under_reader_lock(root: &Path, index_dir: &Path) -> Result<DiskIndex> {
    let manifest = manifest::read(&index_dir.join(manifest::FILE_NAME))
        .with_context(|| "index not found; run `coderg index` or omit --no-refresh")?;
    if manifest.version != VERSION || manifest.root != root {
        bail!("index format or root mismatch; rebuild the index");
    }
    let segments = manifest
        .segments
        .iter()
        .map(|meta| segment::load(index_dir, meta))
        .collect::<Result<_>>()?;
    Ok(DiskIndex {
        manifest,
        segments,
        mapped: None,
    })
}

/// Use the nearest default index within this checkout. Explicit directories
/// may also point to a parent index, but never repurpose an unrelated index.
pub fn open_for_scope(
    scope: &Path,
    directory: Option<&Path>,
    no_refresh: bool,
    budget: MemoryBudget,
) -> Result<DiskIndex> {
    let mut root = scope;
    if directory.is_none() {
        for ancestor in scope.ancestors() {
            if resolve_index_dir(ancestor, None)
                .join(manifest::FILE_NAME)
                .is_file()
            {
                root = ancestor;
                break;
            }
            if ancestor.join(".git").exists() {
                break;
            }
        }
    }
    let dir = resolve_index_dir(root, directory);
    match load_mapped(&dir) {
        Ok(index) => {
            let stored = &index.manifest.root;
            if stored == root || (directory.is_some() && scope.ancestors().any(|p| p == stored)) {
                return Ok(index);
            }
            bail!("index root mismatch for {}", scope.display());
        }
        Err(error) if no_refresh => return Err(error),
        Err(_) => {}
    }
    // Segment loading may have failed after a valid parent manifest was read.
    // Recover that index at its original root, never at the narrower scope.
    if directory.is_some()
        && let Ok((manifest, _)) = manifest::view::View::open(&dir.join(manifest::FILE_NAME))
    {
        root = scope
            .ancestors()
            .find(|p| *p == manifest.root)
            .context("index root does not contain the search directory")?;
    }
    recover_for_search(root, directory, budget)
}

pub fn load_for_search(path: &Path, requested_index_dir: Option<&Path>) -> Result<DiskIndex> {
    let root = resolve_root(path)?;
    let index = load_mapped(&resolve_index_dir(&root, requested_index_dir))?;
    if index.manifest.root != root {
        bail!("index root mismatch; rebuild the index");
    }
    Ok(index)
}

/// Search-only loader: header and segment directory are owned, file records
/// remain mapped. Maintenance/statistics continue to use the full loader.
fn load_mapped(directory: &Path) -> Result<DiskIndex> {
    let _reader = snapshots::reader_lock(directory)?;
    let (manifest, mapped) = manifest::view::View::open(&directory.join(manifest::FILE_NAME))?;
    if manifest.version != VERSION {
        bail!("index format mismatch; rebuild the index");
    }
    let segments = manifest
        .segments
        .iter()
        .map(|meta| segment::load(directory, meta))
        .collect::<Result<_>>()?;
    Ok(DiskIndex {
        manifest,
        segments,
        mapped: Some(mapped),
    })
}

// Posting headers contain byte lengths, not document counts. Decode a bounded
// batch before ordering by frequency so an empty intersection can still skip
// the rest of a long query.
fn intersect_segment(
    keys: &[ngram::GramHash],
    mut load: impl FnMut(ngram::GramHash) -> Result<Vec<u32>>,
) -> Result<Vec<u32>> {
    const BATCH: usize = 8;
    let mut candidates: Option<Vec<u32>> = None;
    for batch in keys.chunks(BATCH) {
        let mut lists = Vec::with_capacity(batch.len());
        for &key in batch {
            let ids = load(key)?;
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            lists.push(ids);
        }
        lists.sort_unstable_by_key(Vec::len);
        for mut ids in lists {
            let Some(current) = candidates.as_mut() else {
                candidates = Some(ids);
                continue;
            };
            if ids.len() < current.len() {
                std::mem::swap(current, &mut ids);
            }
            if ids.len() / current.len() > 8 {
                current.retain(|id| ids.binary_search(id).is_ok());
            } else {
                let mut rest = ids.as_slice();
                current.retain(|id| {
                    while rest.first().is_some_and(|next| next < id) {
                        rest = &rest[1..];
                    }
                    rest.first() == Some(id)
                });
            }
            if current.is_empty() {
                return Ok(Vec::new());
            }
        }
    }
    Ok(candidates.unwrap_or_default())
}

impl DiskIndex {
    fn source_len(&self) -> usize {
        self.mapped
            .as_ref()
            .map_or(self.manifest.source_state.len(), |v| v.source_len())
    }

    fn same_source(&self, current: &[FileState]) -> Result<bool> {
        self.mapped.as_ref().map_or_else(
            || Ok(current == self.manifest.source_state),
            |v| v.same_source(current),
        )
    }

    fn materialize(&mut self) -> Result<()> {
        if let Some(mapped) = &self.mapped {
            self.manifest = mapped.materialize()?;
            self.mapped = None;
        }
        Ok(())
    }

    pub fn document_path(&self, id: u32) -> Result<&Path> {
        if let Some(mapped) = &self.mapped {
            return mapped.document_path(id);
        }
        self.manifest
            .documents
            .get(id as usize)
            .map(|d| d.path.as_path())
            .context("invalid document ID; rebuild the index")
    }

    fn is_live(&self, id: u32, segment: Option<u64>) -> Result<bool> {
        if let Some(mapped) = &self.mapped {
            return mapped.is_live(id, segment);
        }
        let doc = self
            .manifest
            .documents
            .get(id as usize)
            .context("invalid document ID; rebuild the index")?;
        Ok(doc.active && doc.searchable && segment.is_none_or(|id| id == doc.segment_id))
    }

    pub fn postings(&self, hash: ngram::GramHash) -> Result<Vec<u32>> {
        self.postings_all(&[hash])
    }

    pub fn postings_all(&self, keys: &[ngram::GramHash]) -> Result<Vec<u32>> {
        // A live document belongs to exactly one segment. Intersect there
        // before consulting the manifest, never combining different revisions.
        let mut current = Vec::new();
        for segment in &self.segments {
            let ids = if let [key] = keys {
                segment.postings(*key)?
            } else {
                intersect_segment(keys, |key| segment.postings(key))?
            };
            for id in ids {
                if self.is_live(id, Some(segment.meta.id))? {
                    current.push(id);
                }
            }
        }
        if self.segments.len() > 1 {
            current.sort_unstable();
        }
        Ok(current)
    }

    pub fn reader_profile(&self, id: u32) -> Result<manifest::ReaderProfile> {
        if let Some(view) = &self.mapped {
            return view.reader_profile(id);
        }
        self.manifest
            .documents
            .get(id as usize)
            .map(|d| d.reader)
            .context("invalid document ID")
    }

    pub fn long_line_ids(&self) -> Cow<'_, [u32]> {
        if let Some(view) = &self.mapped {
            return Cow::Borrowed(&view.long_line_ids);
        }
        self.manifest
            .documents
            .iter()
            .enumerate()
            .filter(|(_, d)| d.active && d.searchable && d.reader.growth != 0)
            .map(|(id, _)| id as u32)
            .collect()
    }

    pub fn all_document_ids(&self) -> Vec<u32> {
        if let Some(mapped) = &self.mapped {
            return mapped.active_document_ids();
        }
        self.manifest
            .documents
            .iter()
            .enumerate()
            .filter(|(_, d)| d.active && d.searchable)
            .map(|(id, _)| id as u32)
            .collect()
    }
}

fn write_manifest_file(path: &Path, manifest: &Manifest, durable: bool) -> Result<()> {
    write_manifest_bytes(path, &manifest::encode(manifest)?, durable)
}

fn write_manifest_bytes(path: &Path, bytes: &[u8], durable: bool) -> Result<()> {
    // NamedTempFile::persist replaces atomically on supported platforms,
    // including Windows. An interrupted publication leaves the old root valid.
    let parent = path.parent().context("manifest has no parent directory")?;
    #[cfg(unix)]
    if durable {
        File::open(parent.join("segments"))?.sync_all()?;
    }
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut writer = BufWriter::new(temporary.as_file_mut());
        writer.write_all(bytes)?;
        writer.flush()?;
    }
    if durable {
        temporary.as_file().sync_all()?;
    }
    temporary
        .persist(path)
        .with_context(|| format!("cannot publish {}", path.display()))?;
    #[cfg(unix)]
    if durable {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn writer_lock(index_dir: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(index_dir.join("write.lock"))
        .context("cannot open index writer lock")?;
    use std::{
        fs::TryLockError,
        time::{Duration, Instant},
    };

    let timeout_ms = match std::env::var("CODERG_WRITE_LOCK_TIMEOUT_MS") {
        Ok(value) => value
            .parse::<u64>()
            .context("invalid CODERG_WRITE_LOCK_TIMEOUT_MS")?,
        Err(std::env::VarError::NotPresent) => 120_000,
        Err(error) => return Err(error).context("invalid CODERG_WRITE_LOCK_TIMEOUT_MS"),
    };
    let timeout = Duration::from_millis(timeout_ms);
    let start = Instant::now();
    let mut delay = Duration::from_millis(1);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::Error(error)) => {
                return Err(error).context("cannot lock index writer");
            }
            Err(TryLockError::WouldBlock) => {}
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            bail!(
                "timed out after {timeout_ms} ms waiting for {}",
                index_dir.join("write.lock").display()
            );
        }
        std::thread::sleep(delay.min(remaining));
        delay = (delay * 2).min(Duration::from_millis(50));
    }
}

fn prepare_index_dir(root: &Path, index_dir: &Path) -> Result<()> {
    if index_dir == root {
        bail!("the index directory cannot be the search root");
    }
    fs::create_dir_all(index_dir).with_context(|| format!("cannot create {}", index_dir.display()))
}

fn next_segment_id(index_dir: &Path) -> u64 {
    let mut id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    while index_dir
        .join("segments")
        .join(format!("{id:020}.lookup"))
        .exists()
    {
        id = id.wrapping_add(1);
    }
    id
}

fn collect_files(
    root: &Path,
    index_dir: &Path,
    previous_file_count: Option<usize>,
) -> Result<Vec<FileState>> {
    collect_selected(root, index_dir, previous_file_count, |_| true)
}

fn collect_selected(
    root: &Path,
    index_dir: &Path,
    previous_file_count: Option<usize>,
    selected: impl Fn(&Path) -> bool + Send + Sync + 'static,
) -> Result<Vec<FileState>> {
    let mut builder = WalkBuilder::new(root);
    builder.hidden(false).follow_links(false);
    let index_dir = index_dir.to_path_buf();
    let visit = move |path: &Path| {
        path != index_dir && path.file_name().is_none_or(|name| name != ".git") && selected(path)
    };
    let serial_size = previous_file_count.filter(|&count| count <= MAX_SERIAL_WALK_FILES);
    #[cfg(target_os = "macos")]
    if serial_size.is_none()
        && let Some(mut files) = bulk::collect(&builder, root, &visit)
    {
        files.par_sort_unstable_by(|left, right| left.path.cmp(&right.path));
        return Ok(files);
    }
    builder.filter_entry(move |entry| visit(entry.path()));
    if let Some(file_count) = serial_size {
        let mut files = Vec::with_capacity(file_count);
        for entry in builder.build() {
            if let Some(state) = file_state(root, &entry?)? {
                files.push(state);
            }
        }
        files.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        return Ok(files);
    }
    builder.threads(rayon::current_num_threads());
    let batches = Mutex::new(Vec::new());
    builder.build_parallel().run(|| {
        let mut collector = FileCollector {
            root,
            batches: &batches,
            files: Ok(Vec::new()),
        };
        Box::new(move |entry| collector.visit(entry))
    });
    let batches = batches
        .into_inner()
        .unwrap()
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
    let mut files = Vec::with_capacity(batches.iter().map(Vec::len).sum());
    for batch in batches {
        files.extend(batch);
    }
    files.par_sort_unstable_by(|left, right| left.path.cmp(&right.path));
    Ok(files)
}

fn file_state(root: &Path, entry: &DirEntry) -> Result<Option<FileState>> {
    if !entry.file_type().is_some_and(|kind| kind.is_file()) {
        return Ok(None);
    }
    let path = entry.path().strip_prefix(root)?.to_path_buf();
    let (len, modified_nanos) = metadata_fields(&entry.metadata()?);
    Ok(Some(FileState {
        path,
        len,
        modified_nanos,
    }))
}

fn metadata_fields(metadata: &fs::Metadata) -> (u64, u128) {
    let modified_nanos = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    (metadata.len(), modified_nanos)
}

fn changed_file_count(old: &[FileState], current: &[FileState]) -> usize {
    let old: HashMap<&Path, &FileState> = old
        .iter()
        .map(|state| (state.path.as_path(), state))
        .collect();
    let current_paths: HashSet<&Path> = current.iter().map(|state| state.path.as_path()).collect();
    let changed = current
        .iter()
        .filter(|state| {
            old.get(state.path.as_path())
                .is_none_or(|prior| *prior != *state)
        })
        .count();
    changed
        + old
            .keys()
            .filter(|path| !current_paths.contains(**path))
            .count()
}

fn searchable_bytes(manifest: &Manifest) -> u64 {
    manifest
        .documents
        .iter()
        .filter(|document| document.active && document.searchable)
        .map(|document| document.len)
        .sum()
}

pub fn stats(path: &Path, requested_index_dir: Option<&Path>) -> Result<Stats> {
    let root = resolve_root(path)?;
    let directory = resolve_index_dir(&root, requested_index_dir);
    let _reader = snapshots::reader_lock(&directory)?;
    let index = load_under_reader_lock(&root, &directory)?;
    let index_dir = directory;
    let mut index_bytes = fs::metadata(index_dir.join(manifest::FILE_NAME))?.len();
    for segment in &index.manifest.segments {
        index_bytes += fs::metadata(index_dir.join(&segment.lookup))?.len();
        index_bytes += fs::metadata(index_dir.join(&segment.postings))?.len();
    }
    let snapshot_cache = snapshots::stats(&index_dir, &index.manifest)?;
    let middle_bytes = index
        .manifest
        .segments
        .iter()
        .skip(1)
        .map(|meta| compaction::bytes(&index_dir, meta))
        .sum::<Result<u64>>()?;
    let base_bytes = index
        .manifest
        .segments
        .first()
        .map(|meta| compaction::bytes(&index_dir, meta))
        .transpose()?
        .unwrap_or(0);
    let middle_segments = index.manifest.segments.len().saturating_sub(1);
    let (base_bytes, middle_bytes, middle_segments) =
        snapshot_cache
            .as_ref()
            .map_or((base_bytes, middle_bytes, middle_segments), |cache| {
                (
                    cache.base_bytes,
                    cache.overlay_bytes,
                    cache.overlay_segments,
                )
            });
    let maintenance_due = snapshot_cache.as_ref().map_or_else(
        || {
            if base_bytes < compaction::MIN_GENERATIONAL_BYTES {
                middle_bytes >= compaction::SMALL_REBUILD_BYTES
            } else {
                middle_segments > compaction::MAX_MIDDLE_SEGMENTS
                    || middle_bytes >= compaction::full_compaction_threshold(base_bytes)
            }
        },
        |cache| cache.maintenance_due || cache.overlay_segments > 8,
    );
    Ok(Stats {
        root: index.manifest.root.clone(),
        files: index
            .manifest
            .documents
            .iter()
            .filter(|document| document.active && document.searchable)
            .count(),
        source_bytes: searchable_bytes(&index.manifest),
        ngrams: index
            .manifest
            .segments
            .iter()
            .map(|segment| segment.ngrams)
            .sum(),
        index_bytes,
        segments: index.manifest.segments.len(),
        git_tree: index.manifest.git_tree.clone(),
        middle_segments,
        middle_bytes,
        base_bytes,
        generational: snapshot_cache.is_some() || base_bytes >= compaction::MIN_GENERATIONAL_BYTES,
        full_compaction_threshold_bytes: compaction::full_compaction_threshold(base_bytes),
        maintenance_due,
        snapshot_cache,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_intersection_handles_skew_and_stops_before_the_next_batch() {
        let ids = intersect_segment(&[1, 2, 3], |key| {
            Ok(match key {
                1 => (0..1000).collect(),
                2 => vec![2, 7, 999, 1001],
                3 => vec![0, 7, 999],
                _ => unreachable!(),
            })
        })
        .unwrap();
        assert_eq!(ids, [7, 999]);
        let keys: Vec<_> = (0..128).collect();
        assert!(
            intersect_segment(&keys, |key| {
                assert!(key < 8);
                Ok(vec![key])
            })
            .unwrap()
            .is_empty()
        );
        assert!(
            intersect_segment(&keys, |key| {
                assert_eq!(key, 0);
                Ok(vec![])
            })
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn conjunction_only_returns_live_ids_in_document_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let budget = "16".parse().unwrap();
        fs::write(root.join("a"), "old")?;
        fs::write(root.join("b"), "red and tan")?;
        fs::write(root.join("c"), "red")?;
        fs::write(root.join("d"), "red tan")?;
        build(root, None, budget)?;
        let mut index = load_for_search(root, None)?;
        fs::write(root.join("a"), "tan and red")?;
        fs::write(root.join("c"), "only tan")?;
        fs::remove_file(root.join("d"))?;
        refresh(&mut index, None, budget)?;
        let keys = [b"red", b"tan"].map(|s| ngram::best_hash(s).unwrap());
        for index in [load(root, None)?, load_for_search(root, None)?] {
            assert!(index.segments.len() > 1);
            let ids = index.postings_all(&keys)?;
            assert!(ids.is_sorted());
            let paths = ids
                .into_iter()
                .map(|id| index.document_path(id))
                .collect::<Result<Vec<_>>>()?;
            assert_eq!(paths, [Path::new("a"), Path::new("b")]);
        }
        Ok(())
    }

    // One byte per possible on-disk key. Keep the shortest gram so cumulative
    // counts are exact even when different lengths collide after compaction.
    #[test]
    #[ignore = "set CODERG_CORPUS to a source tree; requires 4 GiB for key lengths"]
    fn profile_sparse_keys() -> Result<()> {
        use std::sync::atomic::AtomicU8;

        let root = resolve_root(Path::new(
            &std::env::var_os("CODERG_CORPUS").context("set CODERG_CORPUS")?,
        ))?;
        let files = collect_files(&root, &resolve_index_dir(&root, None), None)?;
        let mut lengths = Vec::new();
        lengths.resize_with(usize::try_from(1u64 << 32)?, || AtomicU8::new(u8::MAX));
        files.par_iter().try_for_each(|file| -> Result<()> {
            read_chunks(File::open(root.join(&file.path))?, |bytes, _| {
                ngram::for_each_key_length(bytes, |key, len| {
                    let slot = &lengths[key as usize];
                    let len = len as u8;
                    if len < slot.load(Ordering::Relaxed) {
                        slot.fetch_min(len, Ordering::Relaxed);
                    }
                });
                Ok(())
            })
        })?;
        let mut counts = [0u64; 256];
        for len in lengths {
            counts[len.into_inner() as usize] += 1;
        }
        let mut total = 0;
        println!("max_len,new_keys,total_keys");
        for (len, count) in counts
            .iter()
            .enumerate()
            .take(ngram::MAX_GRAM + 1)
            .skip(ngram::MIN_GRAM)
        {
            total += count;
            println!("{len},{count},{total}");
        }
        Ok(())
    }

    #[test]
    fn reader_profile_excludes_chunk_overlap_and_stops_at_the_first_nul() {
        for (length, growth, late_nul) in [
            (65_535, 0, false),
            (65_536, 1, true),
            (196_607, 1, true),
            (196_608, 2, true),
        ] {
            let mut bytes = vec![b'x'; length];
            bytes.push(0);
            bytes.extend(vec![b'x'; 200_000]);
            let mut profile = None;
            read_chunks(bytes.as_slice(), |_, reader| {
                profile = Some(reader);
                Ok(())
            })
            .unwrap();
            assert_eq!(
                profile,
                Some(manifest::ReaderProfile { growth, late_nul }),
                "NUL at {length}"
            );
        }
    }

    #[test]
    fn chunked_hashes_match_whole_files_including_boundaries() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("source");
        let mut random = 12345_u32;
        let bytes: Vec<_> = (0..CHUNK_BYTES * 5 + 17)
            .map(|_| {
                random ^= random << 13;
                random ^= random >> 17;
                random ^= random << 5;
                (random % 255 + 1) as u8
            })
            .collect();
        for len in [
            0,
            1,
            2,
            3,
            24,
            CHUNK_BYTES - 1,
            CHUNK_BYTES,
            CHUNK_BYTES + 1,
            bytes.len(),
        ] {
            fs::write(&path, &bytes[..len]).unwrap();
            let mut actual = ngram::GramHashSet::default();
            let mut batches = 0;
            hash_file_chunks(&path, |hashes, _| {
                actual.extend(hashes);
                batches += 1;
                Ok(())
            })
            .unwrap();
            assert!(batches >= 1, "even an empty text file is searchable");
            assert_eq!(
                actual,
                ngram::hashes_for_document(&bytes[..len]),
                "length {len}"
            );
        }
        for nul_position in [0, 8191, 8192, CHUNK_BYTES + 1] {
            let mut bytes = bytes.clone();
            bytes[nul_position] = 0;
            fs::write(&path, &bytes).unwrap();
            let mut actual = ngram::GramHashSet::default();
            hash_file_chunks(&path, |hashes, _| {
                actual.extend(hashes);
                Ok(())
            })
            .unwrap();
            if nul_position < CHUNK_BYTES {
                assert!(actual.is_empty());
            } else {
                assert_eq!(actual, ngram::hashes_for_document(&bytes[..CHUNK_BYTES]));
            }
        }
    }

    #[test]
    fn read_failure_keeps_published_index_and_cancels_workers() {
        let directory = tempfile::tempdir().unwrap();
        let manifest = directory.path().join(manifest::FILE_NAME);
        fs::write(&manifest, "previous manifest").unwrap();
        let result = extract_files(
            directory.path(),
            directory.path(),
            "16".parse().unwrap(),
            (0..100).map(|id| (id, state(&format!("missing-{id}"), 0))),
        );
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(manifest).unwrap(), "previous manifest");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn serial_and_parallel_snapshots_agree_even_with_a_stale_size_hint() {
        let root = tempfile::tempdir().unwrap();
        let index_dir = root.path().join("custom-index");
        for directory in [".git", "custom-index", ".hidden", "nested"] {
            fs::create_dir(root.path().join(directory)).unwrap();
        }
        fs::write(root.path().join(".ignore"), "*.skip\n!keep.skip\n").unwrap();
        for path in [
            ".git/config",
            "custom-index/manifest.bin",
            ".hidden/source.rs",
            "nested/source.rs",
            "nested/hidden.skip",
            "nested/keep.skip",
        ] {
            fs::write(root.path().join(path), "contents\n").unwrap();
        }
        // The old snapshot can be tiny even after a large directory is added.
        for number in 0..600 {
            fs::write(root.path().join(format!("nested/{number:04}.rs")), "x\n").unwrap();
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("nested", root.path().join("linked-dir")).unwrap();
            std::os::unix::fs::symlink("nested/source.rs", root.path().join("linked-file"))
                .unwrap();
        }

        let serial = collect_files(root.path(), &index_dir, Some(0)).unwrap();
        let parallel = collect_files(root.path(), &index_dir, None).unwrap();
        assert_eq!(serial, parallel);
        assert_eq!(serial.len(), 604);
        let paths: Vec<_> = serial.iter().map(|file| file.path.as_path()).collect();
        assert!(paths.contains(&Path::new(".hidden/source.rs")));
        assert!(paths.contains(&Path::new("nested/keep.skip")));
        assert!(!paths.contains(&Path::new("nested/hidden.skip")));

        let missing = root.path().join("missing");
        assert!(collect_files(&missing, &index_dir, Some(0)).is_err());
        assert!(collect_files(&missing, &index_dir, None).is_err());
    }

    #[test]
    fn counts_added_changed_and_deleted_files() {
        let old = vec![state("a", 1), state("b", 2), state("gone", 3)];
        let current = vec![state("a", 1), state("b", 4), state("new", 1)];
        assert_eq!(changed_file_count(&old, &current), 3);
    }

    fn state(path: &str, len: u64) -> FileState {
        FileState {
            path: PathBuf::from(path),
            len,
            modified_nanos: 0,
        }
    }
}

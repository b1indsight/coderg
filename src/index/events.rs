//! One-shot macOS history replay. Only a checksummed cursor survives the search.
use super::*;
use std::{
    os::unix::fs::MetadataExt,
    time::{Duration, Instant},
};

mod stream;

pub(super) const THRESHOLD: usize = 20_000;
const REPLAY_DELAY: Duration = Duration::from_millis(20);
const TIMEOUT: Duration = Duration::from_secs(1);
const CHECKPOINT: &str = "fsevents.bin";

type Stamp = (u64, u64, i64, i64);

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Cursor {
    id: u64,
    root: (u64, u64),
    rules: Vec<(PathBuf, Stamp)>,
}

impl Cursor {
    pub(super) fn capture(root: &Path) -> Option<Self> {
        let id = stream::current_id();
        let meta = fs::metadata(root).ok()?;
        // Parent and global ignore rules can change outside the watched tree.
        let mut rules = Vec::new();
        let mut check = |path: PathBuf| {
            if let Ok(meta) = fs::metadata(&path) {
                rules.push((path, manifest::view::file_stamp(&meta)));
            }
        };
        for parent in root.ancestors().skip(1) {
            check(parent.join(".ignore"));
            check(parent.join(".gitignore"));
        }
        if let Some(global) = ignore::gitignore::gitconfig_excludes_path() {
            check(global);
        }
        if let Ok(repo) = git2::Repository::discover(root) {
            check(repo.commondir().join("info/exclude"));
        }
        Some(Self {
            id,
            root: (meta.dev(), meta.ino()),
            rules,
        })
    }

    fn save(self, directory: &Path, stamp: Stamp) {
        let checkpoint = Checkpoint {
            stamp,
            cursor: self,
        };
        let _ = snapshots::write(&directory.join(CHECKPOINT), &checkpoint);
    }

    // Called with the writer lock while publishing a new manifest.
    pub(super) fn save_current(self, directory: &Path) {
        if let Ok(meta) = fs::metadata(directory.join(manifest::FILE_NAME)) {
            self.save(directory, manifest::view::file_stamp(&meta));
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Checkpoint {
    stamp: Stamp,
    cursor: Cursor,
}

pub(crate) struct Replay {
    pub(crate) directory: PathBuf,
    cursor: Cursor,
    search_start: Instant,
}

impl Replay {
    pub(crate) fn begin(
        index: &DiskIndex,
        requested: Option<&Path>,
        search_start: Instant,
    ) -> Option<Self> {
        if index.source_len() <= THRESHOLD {
            return None;
        }
        let root = &index.manifest.root;
        Some(Self {
            cursor: Cursor::capture(root)?,
            directory: resolve_index_dir(root, requested),
            search_start,
        })
    }

    // Save the pre-search cursor so racing writes remain eligible next time.
    pub(crate) fn remember(self, index: &DiskIndex) {
        if let Some(view) = &index.mapped {
            self.cursor.save(&self.directory, view.stamp);
        } else if let Ok(_lock) = writer_lock(&self.directory)
            && same_publication(&self.directory, &index.manifest).unwrap_or(false)
        {
            self.cursor.save_current(&self.directory);
        }
    }

    /// Search the snapshot while waiting for recent writes to enter FSEvents history.
    pub(crate) fn overlap<T>(
        &self,
        index: &DiskIndex,
        search: impl FnOnce() -> T,
    ) -> Option<(T, HashSet<PathBuf>)> {
        let now = &self.cursor;
        let checkpoint: Checkpoint = snapshots::read(&self.directory.join(CHECKPOINT))?;
        if checkpoint.stamp != index.mapped.as_ref()?.stamp
            || checkpoint.cursor.id == 0
            || checkpoint.cursor.id > now.id
            || checkpoint.cursor.root != now.root
            || checkpoint.cursor.rules != now.rules
        {
            return None;
        }
        let root = &index.manifest.root;
        let directory = self.directory.canonicalize().ok()?;
        if root.starts_with(&directory) || now.root.0 != fs::metadata(&directory).ok()?.dev() {
            return None;
        }
        std::thread::scope(|scope| {
            let worker = std::thread::Builder::new()
                .spawn_scoped(scope, || {
                    // Index loading and regex compilation already count toward this delay.
                    if let Some(remaining) = REPLAY_DELAY.checked_sub(self.search_start.elapsed()) {
                        std::thread::sleep(remaining);
                    }
                    stream::changed_paths(root, &directory, checkpoint.cursor.id, TIMEOUT)
                })
                .ok()?;
            let result = search();
            Some((result, worker.join().ok()??))
        })
    }
}

/// Apply replayed paths and leave the index ready to query. `None` means
/// the replay no longer describes this index and a full refresh is needed.
pub(crate) fn refresh_paths(
    index: &mut DiskIndex,
    directory: &Path,
    paths: &HashSet<PathBuf>,
    budget: MemoryBudget,
) -> Result<Option<RefreshOutcome>> {
    let root = &index.manifest.root;
    let identity = git_state::identity(root)?;
    if !same_identity(&index.manifest, &identity) {
        return Ok(None);
    }
    if paths.is_empty() {
        return Ok(Some(RefreshOutcome::Unchanged));
    }
    let mut selected = HashSet::new();
    for path in paths {
        selected.extend(path.ancestors().map(|p| root.join(p)));
    }
    let changed = collect_selected(root, directory, Some(paths.len()), move |p| {
        selected.contains(p)
    })?;
    index.materialize()?;
    let mut current = index.manifest.source_state.clone();
    // A missing name was deleted, renamed away, or excluded by ignore rules.
    current.retain(|s| !paths.contains(&s.path));
    current.extend(changed);
    current.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    if current == index.manifest.source_state {
        return Ok(Some(RefreshOutcome::Unchanged));
    }
    let writer = writer_lock(directory)?;
    if !same_publication(directory, &index.manifest)? {
        return Ok(None);
    }
    publish_refresh(index, directory, writer, current, identity, budget).map(Some)
}

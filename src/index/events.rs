//! One-shot macOS history replay. Only a checksummed cursor survives the search.
use super::*;
use std::{
    ffi::{CStr, CString, c_char, c_void},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    sync::Mutex,
    time::{Duration, Instant},
};

pub(crate) const THRESHOLD: usize = 20_000;
const REPLAY_DELAY: Duration = Duration::from_millis(20);
const TIMEOUT: Duration = Duration::from_secs(1);
const CHECKPOINT: &str = "fsevents.bin";

unsafe extern "C" {
    fn FSEventsGetCurrentEventId() -> u64;
    fn coderg_replay(
        root: *const c_char,
        since: u64,
        timeout_ns: u64,
        emit: extern "C" fn(*mut c_void, *const c_char, u32),
        context: *mut c_void,
    ) -> bool;
}

type Stamp = (u64, u64, i64, i64);

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Cursor {
    id: u64,
    root: (u64, u64),
    rules: Vec<(PathBuf, Stamp)>,
}

impl Cursor {
    pub(super) fn capture(root: &Path) -> Option<Self> {
        // SAFETY: no arguments, process-global read of the host event counter.
        let id = unsafe { FSEventsGetCurrentEventId() };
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
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Checkpoint {
    stamp: Stamp,
    cursor: Cursor,
}

// Called with the writer lock while publishing a new manifest.
pub(super) fn save_current(directory: &Path, cursor: Cursor) {
    if let Ok(meta) = fs::metadata(directory.join(manifest::FILE_NAME)) {
        let checkpoint = Checkpoint {
            stamp: manifest::view::file_stamp(&meta),
            cursor,
        };
        let _ = snapshots::write(&directory.join(CHECKPOINT), &checkpoint);
    }
}

pub(crate) struct Pending {
    pub(crate) cursor: Cursor,
    search_start: Instant,
}

pub(crate) fn begin(index: &DiskIndex, search_start: Instant) -> Option<Pending> {
    if index.source_len() <= THRESHOLD {
        return None;
    }
    Some(Pending {
        cursor: Cursor::capture(&index.manifest.root)?,
        search_start,
    })
}

pub(crate) fn remember(index: &DiskIndex, directory: &Path, cursor: Cursor) {
    // Store the ID from BEFORE the scan, never the newest callback ID.
    // Racing writes must be eligible for replay on the next invocation.
    if let Some(view) = &index.mapped {
        let checkpoint = Checkpoint {
            stamp: view.stamp,
            cursor,
        };
        let _ = snapshots::write(&directory.join(CHECKPOINT), &checkpoint);
    } else if let Ok(_lock) = writer_lock(directory)
        && same_publication(directory, &index.manifest).unwrap_or(false)
    {
        save_current(directory, cursor);
    }
}

struct Log<'a> {
    root: &'a Path,
    directory: &'a Path,
    paths: Mutex<Option<HashSet<PathBuf>>>,
}

impl Log<'_> {
    fn record(&self, path: &Path, flags: u32) {
        let Ok(mut log) = self.paths.lock() else {
            return;
        };
        let Some(paths) = log.as_mut() else { return };
        // MustScanSubDirs, dropped events, wrapped IDs, root or mount changes.
        if flags & 0xef != 0 {
            *log = None;
            return;
        }
        if path.starts_with(self.directory) {
            return;
        }
        let Ok(relative) = path.strip_prefix(self.root) else {
            *log = None;
            return;
        };
        // A directory move, hard link or rule change can affect other paths.
        const FILE: u32 = 0x10000;
        const DIRECTORY_OR_HARDLINK: u32 = 0x320000;
        if flags & FILE == 0
            || flags & DIRECTORY_OR_HARDLINK != 0
            || relative.components().any(|part| {
                matches!(
                    part.as_os_str().as_bytes(),
                    b".git" | b".ignore" | b".gitignore"
                )
            })
        {
            *log = None;
        } else {
            paths.insert(relative.to_owned());
        }
    }
}

extern "C" fn receive(context: *mut c_void, path: *const c_char, flags: u32) {
    // SAFETY: coderg_replay drains its serial callback queue before returning.
    // The C string belongs to this callback and Log outlives the call.
    let (log, path) = unsafe { (&*context.cast::<Log<'_>>(), CStr::from_ptr(path)) };
    log.record(
        Path::new(std::ffi::OsStr::from_bytes(path.to_bytes())),
        flags,
    );
}

fn replay(log: &Log<'_>, since: u64, timeout: Duration) -> Option<()> {
    let start = Instant::now();
    let root = CString::new(log.root.as_os_str().as_bytes()).ok()?;
    // SAFETY: the root path, callback context and referenced paths are valid
    // throughout this synchronous call. Only the mutex-protected set changes.
    let ok = unsafe {
        coderg_replay(
            root.as_ptr(),
            since,
            timeout.saturating_sub(start.elapsed()).as_nanos() as u64,
            receive,
            std::ptr::from_ref(log).cast_mut().cast(),
        )
    };
    (ok && start.elapsed() <= timeout).then_some(())
}

/// Search the snapshot while waiting for recent writes to enter FSEvents history.
pub(crate) fn overlap<T>(
    index: &DiskIndex,
    directory: &Path,
    pending: &Pending,
    search: impl FnOnce() -> T,
) -> Option<(T, HashSet<PathBuf>)> {
    let now = &pending.cursor;
    let checkpoint: Checkpoint = snapshots::read(&directory.join(CHECKPOINT))?;
    if checkpoint.stamp != index.mapped.as_ref()?.stamp
        || checkpoint.cursor.id == 0
        || checkpoint.cursor.id > now.id
        || checkpoint.cursor.root != now.root
        || checkpoint.cursor.rules != now.rules
    {
        return None;
    }
    let root = &index.manifest.root;
    let directory = directory.canonicalize().ok()?;
    if root.starts_with(&directory) || now.root.0 != fs::metadata(&directory).ok()?.dev() {
        return None;
    }
    let log = Log {
        root,
        directory: &directory,
        paths: Mutex::new(Some(HashSet::new())),
    };
    let result = std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .spawn_scoped(scope, || {
                // Index loading and regex compilation already count toward this delay.
                if let Some(remaining) = REPLAY_DELAY.checked_sub(pending.search_start.elapsed()) {
                    std::thread::sleep(remaining);
                }
                replay(&log, checkpoint.cursor.id, TIMEOUT)
            })
            .ok()?;
        let result = search();
        worker.join().ok()??;
        Some(result)
    })?;
    Some((result, log.paths.into_inner().ok()??))
}

/// Reuse the ignore walker, pruning unrelated directories. A missing name
/// removes the old state (deleted, renamed away, or no longer searchable).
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
    current.retain(|s| !paths.contains(&s.path));
    current.extend(changed);
    current.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    if current == index.manifest.source_state {
        return Ok(Some(RefreshOutcome::Unchanged));
    }
    let _writer = writer_lock(directory)?;
    if !same_publication(directory, &index.manifest)? {
        return Ok(None);
    }
    publish_refresh(index, directory, current, identity, budget).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_completes_without_writing_a_marker() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        // This directory deliberately does not exist. Replay only needs the root.
        let directory = root.join(".coderg-index");
        let log = Log {
            root: &root,
            directory: &directory,
            paths: Mutex::new(Some(HashSet::new())),
        };
        let cursor = Cursor::capture(&root).unwrap();
        assert!(replay(&log, cursor.id, Duration::from_secs(5)).is_some());
        assert!(!directory.exists());
    }

    #[test]
    fn replay_rejects_expired_deadline() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let directory = root.join(".coderg-index");
        fs::create_dir(&directory).unwrap();
        let log = Log {
            root: &root,
            directory: &directory,
            paths: Mutex::new(Some(HashSet::new())),
        };
        let cursor = Cursor::capture(&root).unwrap();
        assert!(replay(&log, cursor.id, Duration::ZERO).is_none());
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
    }

    #[test]
    fn log_coalesces_files_and_invalidates_ambiguous_batches() {
        let root = Path::new("/project");
        let directory = root.join(".coderg-index");
        let log = Log {
            root,
            directory: &directory,
            paths: Mutex::new(Some(HashSet::new())),
        };
        log.record(&directory.join(CHECKPOINT), 0x10000);
        log.record(&directory.join("segments"), 0x20000);
        log.record(&root.join("sub/file"), 0x10100);
        log.record(&root.join("sub/file"), 0x11000);
        assert_eq!(
            log.paths.lock().unwrap().as_ref().unwrap(),
            &HashSet::from([PathBuf::from("sub/file")])
        );
        for (name, flags) in [
            ("sub/.ignore", 0x10000),
            (".gitignore", 0x10000),
            ("sub", 0x20000),
            ("lost", 0x10002),
            ("other", 0x10001),
        ] {
            *log.paths.lock().unwrap() = Some(HashSet::new());
            log.record(&root.join(name), flags);
            log.record(&root.join("after"), 0x10000);
            assert!(log.paths.lock().unwrap().is_none());
        }
    }
}

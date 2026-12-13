//! The serial FSEvents queue owns the log until replay has drained.
use dispatch2::{DispatchQueue, DispatchRetained, DispatchSemaphore, DispatchTime};
use objc2_core_foundation::{CFArray, CFString};
use objc2_core_services::*;
use std::{
    collections::HashSet,
    ffi::{CStr, OsStr, c_char, c_void},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::NonNull,
    time::{Duration, Instant},
};

pub(super) fn current_id() -> u64 {
    // SAFETY: no arguments, process-global read of the host event counter.
    unsafe { FSEventsGetCurrentEventId() }
}

pub(super) fn changed_paths(
    root: &Path,
    directory: &Path,
    since: u64,
    timeout: Duration,
) -> Option<HashSet<PathBuf>> {
    let mut log = Log::new(root, directory);
    replay(&mut log, since, timeout)?;
    log.paths
}

struct Log<'a> {
    root: &'a Path,
    directory: &'a Path,
    paths: Option<HashSet<PathBuf>>,
    history: DispatchRetained<DispatchSemaphore>,
}

impl<'a> Log<'a> {
    fn new(root: &'a Path, directory: &'a Path) -> Self {
        Self {
            root,
            directory,
            paths: Some(HashSet::new()),
            history: DispatchSemaphore::new(0),
        }
    }

    fn record(&mut self, path: &Path, flags: u32) {
        let Some(paths) = &mut self.paths else { return };
        const INVALID: u32 = kFSEventStreamEventFlagMustScanSubDirs
            | kFSEventStreamEventFlagUserDropped
            | kFSEventStreamEventFlagKernelDropped
            | kFSEventStreamEventFlagEventIdsWrapped
            | kFSEventStreamEventFlagRootChanged
            | kFSEventStreamEventFlagMount
            | kFSEventStreamEventFlagUnmount;
        if flags & INVALID != 0 {
            self.paths = None;
            return;
        }
        if path.starts_with(self.directory) {
            return;
        }
        let Ok(relative) = path.strip_prefix(self.root) else {
            self.paths = None;
            return;
        };
        // A directory move, hard link or rule change can affect other paths.
        const DIRECTORY_OR_HARDLINK: u32 = kFSEventStreamEventFlagItemIsDir
            | kFSEventStreamEventFlagItemIsHardlink
            | kFSEventStreamEventFlagItemIsLastHardlink;
        if flags & kFSEventStreamEventFlagItemIsFile == 0
            || flags & DIRECTORY_OR_HARDLINK != 0
            || relative.components().any(|part| {
                matches!(
                    part.as_os_str().as_bytes(),
                    b".git" | b".ignore" | b".gitignore"
                )
            })
        {
            self.paths = None;
        } else {
            paths.insert(relative.to_owned());
        }
    }
}

unsafe extern "C-unwind" fn receive(
    _: ConstFSEventStreamRef,
    info: *mut c_void,
    count: usize,
    paths: NonNull<c_void>,
    flags: NonNull<u32>,
    _: NonNull<u64>,
) {
    // SAFETY: replay gives this serial queue exclusive access to the log.
    // Without UseCFTypes, FSEvents supplies count C strings and flag words.
    let (log, paths, flags) = unsafe {
        (
            &mut *info.cast::<Log<'_>>(),
            std::slice::from_raw_parts(paths.cast::<*const c_char>().as_ptr(), count),
            std::slice::from_raw_parts(flags.as_ptr(), count),
        )
    };
    for (&path, &flags) in paths.iter().zip(flags) {
        if flags & kFSEventStreamEventFlagHistoryDone != 0 {
            log.history.signal();
        } else {
            // SAFETY: the NUL-terminated path is valid during this callback.
            let bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
            log.record(Path::new(OsStr::from_bytes(bytes)), flags);
        }
    }
}

fn replay(log: &mut Log<'_>, since: u64, timeout: Duration) -> Option<()> {
    let start = Instant::now();
    let deadline = DispatchTime::try_from(timeout).ok()?;
    let roots = CFArray::from_retained_objects(&[CFString::from_str(log.root.to_str()?)]);
    let queue = DispatchQueue::new("coderg.replay", None);
    let history = log.history.clone();
    let mut context = FSEventStreamContext {
        version: 0,
        info: std::ptr::from_mut(log).cast(),
        retain: None,
        release: None,
        copyDescription: None,
    };
    let flags = kFSEventStreamCreateFlagFileEvents
        | kFSEventStreamCreateFlagNoDefer
        | kFSEventStreamCreateFlagWatchRoot;
    // SAFETY: roots contains only CFStrings. The stream borrows log until
    // invalidation and the queue barrier, including on timeout or failed start.
    let completed = unsafe {
        let stream = FSEventStreamCreate(
            None,
            Some(receive),
            &mut context,
            roots.as_opaque(),
            since,
            0.01,
            flags,
        );
        if stream.is_null() {
            return None;
        }
        FSEventStreamSetDispatchQueue(stream, Some(&queue));
        let started = FSEventStreamStart(stream);
        let done = started && history.wait(deadline) == 0;
        if started {
            FSEventStreamStop(stream);
        }
        FSEventStreamInvalidate(stream);
        queue.exec_sync(|| {});
        FSEventStreamRelease(stream);
        done
    };
    (completed && start.elapsed() <= timeout).then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_completes_without_an_index_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let directory = root.join(".coderg-index");
        // The root creation itself can invalidate incremental refresh, even
        // when the stream delivered HistoryDone successfully.
        let mut log = Log::new(&root, &directory);
        assert!(replay(&mut log, current_id(), Duration::from_secs(5)).is_some());
        assert!(!directory.exists());
    }

    #[test]
    fn replay_rejects_expired_deadline() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let directory = root.join(".coderg-index");
        let mut log = Log::new(&root, &directory);
        assert!(replay(&mut log, current_id(), Duration::ZERO).is_none());
    }

    #[test]
    fn log_coalesces_files_and_invalidates_ambiguous_batches() {
        let root = Path::new("/project");
        let directory = root.join(".coderg-index");
        let mut log = Log::new(root, &directory);
        let file = kFSEventStreamEventFlagItemIsFile;
        let dir = kFSEventStreamEventFlagItemIsDir;
        log.record(&directory.join("manifest.bin"), file);
        log.record(&directory.join("segments"), dir);
        log.record(
            &root.join("sub/file"),
            file | kFSEventStreamEventFlagItemCreated,
        );
        log.record(
            &root.join("sub/file"),
            file | kFSEventStreamEventFlagItemModified,
        );
        assert_eq!(
            log.paths.as_ref().unwrap(),
            &HashSet::from([PathBuf::from("sub/file")])
        );
        for (name, flags) in [
            ("sub/.ignore", file),
            (".gitignore", file),
            ("sub", dir),
            ("linked", file | kFSEventStreamEventFlagItemIsHardlink),
            ("lost", file | kFSEventStreamEventFlagUserDropped),
            ("other", file | kFSEventStreamEventFlagMustScanSubDirs),
        ] {
            log.paths = Some(HashSet::new());
            log.record(&root.join(name), flags);
            log.record(&root.join("after"), file);
            assert!(log.paths.is_none());
        }
    }
}

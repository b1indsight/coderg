//! Enumerate names, file types and metadata in one pass on macOS.
use super::{FileState, metadata_fields};
use ignore::{IncrementalIgnore, WalkBuilder};
use std::{
    ffi::OsStr,
    fs::{self, OpenOptions},
    mem::{offset_of, size_of},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawFd},
    path::{Path, PathBuf},
    sync::Mutex,
};

struct Worker {
    matcher: IncrementalIgnore,
    buffer: Vec<u8>,
    files: Vec<FileState>,
}

/// A failed directory read invalidates the entire attempt. The caller retries
/// with the ordinary walker, which also handles single-file roots.
pub(super) fn collect(
    builder: &WalkBuilder,
    root: &Path,
    visit: &(dyn Fn(&Path) -> bool + Sync),
) -> Option<Vec<FileState>> {
    let matcher = builder.build_matchers().pop()?;
    let workers: Vec<_> = (0..rayon::current_num_threads())
        .map(|_| {
            Mutex::new(Some(Worker {
                matcher: matcher.clone(),
                buffer: vec![0; 64 * 1024],
                files: Vec::new(),
            }))
        })
        .collect();
    rayon::scope(|scope| walk(scope, &workers, root, PathBuf::new(), visit));
    let mut files = Vec::new();
    for worker in workers {
        files.extend(worker.into_inner().unwrap()?.files);
    }
    Some(files)
}

fn walk<'s>(
    scope: &rayon::Scope<'s>,
    workers: &'s [Mutex<Option<Worker>>],
    root: &'s Path,
    dir: PathBuf,
    visit: &'s (dyn Fn(&Path) -> bool + Sync),
) {
    // A scoped task runs on a Rayon worker. Keep its directory matchers and
    // scratch buffer across tasks, without locking for each file.
    let mut slot = workers[rayon::current_thread_index().unwrap()]
        .lock()
        .unwrap();
    let Some(Worker {
        matcher,
        buffer,
        files,
    }) = slot.as_mut()
    else {
        return;
    };
    let absolute = root.join(&dir);
    let result = read_directory(&absolute, buffer, |entry| {
        let name = entry.name;
        let is_dir = entry.kind == VDIR;
        if !is_dir && entry.kind != VREG {
            return Some(());
        }
        let path = dir.join(name);
        // IncrementalIgnore applies hierarchical ignore rules, but does not
        // apply WalkBuilder::filter_entry (index, .git and replay selection).
        if !visit(&absolute.join(name)) || matcher.matched(&path, is_dir).is_ignore() {
            return Some(());
        }
        if is_dir {
            scope.spawn(move |scope| walk(scope, workers, root, path, visit));
        } else {
            let (len, modified_nanos) = entry.file_metadata(&absolute)?;
            files.push(FileState {
                path,
                len,
                modified_nanos,
            });
        }
        Some(())
    });
    if result.is_none() {
        *slot = None;
    }
}

const VREG: u32 = 1;
const VDIR: u32 = 2;
// From Darwin's sys/attr.h. libc does not expose this attribute yet.
const ATTR_CMN_ERROR: u32 = 0x2000_0000;
const COMMON: u32 =
    ATTR_CMN_ERROR | libc::ATTR_CMN_NAME | libc::ATTR_CMN_OBJTYPE | libc::ATTR_CMN_MODTIME;

// Darwin packs the requested attributes in bitmap order, aligned to four
// bytes. FSOPT_PACK_INVAL_ATTRS reserves slots even for unavailable values.
#[repr(C, packed(4))]
struct Record {
    length: u32,
    returned: libc::attribute_set_t,
    error: u32,
    name: libc::attrreference_t,
    kind: u32,
    modified: libc::timespec,
}

fn read_directory(
    dir: &Path,
    buffer: &mut [u8],
    mut visit: impl FnMut(Entry<'_>) -> Option<()>,
) -> Option<()> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
        .ok()?;
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS | COMMON,
        volattr: 0,
        dirattr: 0,
        fileattr: libc::ATTR_FILE_DATALENGTH,
        forkattr: 0,
    };
    loop {
        // SAFETY: the directory descriptor stays open and both mutable
        // pointers refer to initialized storage of the requested sizes.
        let count = unsafe {
            libc::getattrlistbulk(
                file.as_raw_fd(),
                (&raw mut attrs).cast(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                libc::FSOPT_PACK_INVAL_ATTRS.into(),
            )
        };
        if count <= 0 {
            return (count == 0).then_some(());
        }
        let mut rest = &buffer[..];
        for _ in 0..count {
            let (entry, tail) = parse(rest)?;
            visit(entry)?;
            rest = tail;
        }
    }
}

struct Entry<'a> {
    name: &'a OsStr,
    kind: u32,
    metadata: Option<(u64, u128)>,
}

impl Entry<'_> {
    fn file_metadata(&self, dir: &Path) -> Option<(u64, u128)> {
        self.metadata.or_else(|| {
            let meta = fs::symlink_metadata(dir.join(self.name)).ok()?;
            meta.is_file().then(|| metadata_fields(&meta))
        })
    }
}

fn parse(bytes: &[u8]) -> Option<(Entry<'_>, &[u8])> {
    // SAFETY: Record contains only integer fields. The bounds check covers
    // the entire fixed portion, and the buffer need not be aligned.
    let header = bytes.get(..size_of::<Record>())?;
    let r = unsafe { header.as_ptr().cast::<Record>().read_unaligned() };
    let (record, tail) = bytes.split_at_checked(r.length as usize)?;
    let required = libc::ATTR_CMN_NAME | libc::ATTR_CMN_OBJTYPE;
    if r.error != 0 || r.returned.commonattr & required != required || r.kind == 0 {
        return None;
    }
    let start = offset_of!(Record, name).checked_add_signed(r.name.attr_dataoffset as isize)?;
    if start < header.len() {
        return None;
    }
    let name = record
        .get(start..)?
        .get(..r.name.attr_length as usize)?
        .strip_suffix(&[0])?;
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0)
    {
        return None;
    }
    // Directories omit the file-only length slot even with PACK_INVAL_ATTRS.
    let metadata = r.metadata(&record[header.len()..start]);
    Some((
        Entry {
            name: OsStr::from_bytes(name),
            kind: r.kind,
            metadata,
        },
        tail,
    ))
}

impl Record {
    fn metadata(&self, fields: &[u8]) -> Option<(u64, u128)> {
        let modified = self.modified;
        if self.returned.commonattr & libc::ATTR_CMN_MODTIME == 0
            || self.returned.fileattr & libc::ATTR_FILE_DATALENGTH == 0
            || !(0..1_000_000_000).contains(&modified.tv_nsec)
        {
            return None;
        }
        let nanos = modified.tv_sec as i128 * 1_000_000_000 + modified.tv_nsec as i128;
        let size =
            libc::off_t::from_ne_bytes(fields.get(..size_of::<libc::off_t>())?.try_into().ok()?);
        Some((u64::try_from(size).ok()?, nanos.max(0) as u128))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::collect_files;
    use std::collections::HashMap;

    #[test]
    fn reads_files_and_directories_across_batches() {
        let dir = tempfile::tempdir().unwrap();
        let mut expected = HashMap::new();
        for i in 0..32 {
            let name = format!("源文件-{i}.rs");
            let path = dir.path().join(&name);
            fs::write(&path, vec![b'a'; i]).unwrap();
            expected.insert(name, metadata_fields(&fs::symlink_metadata(path).unwrap()));
        }
        fs::create_dir(dir.path().join("nested")).unwrap();
        let mut nested = false;
        read_directory(dir.path(), &mut [0; 512], |entry| {
            let name = entry.name;
            if name == "nested" {
                assert!(entry.kind == VDIR);
                nested = true;
            } else {
                assert!(entry.kind == VREG);
                assert_eq!(entry.metadata, expected.remove(name.to_str().unwrap()));
            }
            Some(())
        })
        .unwrap();
        assert!(nested && expected.is_empty());
    }

    #[test]
    fn malformed_record_lengths_invalidate_the_walk() {
        let mut buffer = [0; size_of::<Record>()];
        for length in [0u32, 4, u32::MAX] {
            buffer[..4].copy_from_slice(&length.to_ne_bytes());
            assert!(parse(&buffer).is_none());
        }
    }

    #[test]
    fn hierarchical_filters_match_serial_walk_without_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let index = root.join("custom-index");
        for dir in [".git/info", "custom-index", "src/deep", ".hidden", "skip"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(temp.path().join(".ignore"), "*.outside\n").unwrap();
        fs::write(root.join(".git/info/exclude"), "*.local\n").unwrap();
        fs::write(root.join(".gitignore"), "*.tmp\nskip/\n").unwrap();
        fs::write(root.join("src/.gitignore"), "!keep.tmp\n").unwrap();
        for path in [
            "custom-index/data",
            ".hidden/file",
            "skip/file",
            "src/deep/test.local",
            "src/deep/keep.tmp",
            "src/deep/test.tmp",
            "src/deep/test.outside",
        ] {
            fs::write(root.join(path), "data").unwrap();
        }
        std::os::unix::fs::symlink("src", root.join("link")).unwrap();
        std::os::unix::fs::symlink(".hidden/file", root.join("file-link")).unwrap();
        let mut builder = WalkBuilder::new(&root);
        builder.hidden(false);
        let mut files = collect(&builder, &root, &|path| {
            path != index && path.file_name().unwrap() != ".git"
        })
        .unwrap();
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(files, collect_files(&root, &index, Some(0)).unwrap());
        let paths: Vec<_> = files.iter().map(|f| f.path.to_str().unwrap()).collect();
        assert_eq!(
            paths,
            [
                ".gitignore",
                ".hidden/file",
                "src/.gitignore",
                "src/deep/keep.tmp"
            ]
        );
    }

    #[test]
    fn missing_file_attributes_use_individual_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, "data").unwrap();
        let entry = Entry {
            name: OsStr::new("file"),
            kind: VREG,
            metadata: None,
        };
        assert_eq!(
            entry.file_metadata(dir.path()),
            Some(metadata_fields(&fs::symlink_metadata(&path).unwrap()))
        );
        assert!(entry.file_metadata(&path).is_none());
    }

    #[test]
    fn single_file_uses_the_regular_walker() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path();
        assert!(collect(&WalkBuilder::new(path), path, &|_| true).is_none());
        let files = collect_files(path, &path.with_extension("idx"), None).unwrap();
        assert_eq!(files.len(), 1);
    }
}

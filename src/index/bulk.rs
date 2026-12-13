//! Batch metadata lookups for files already selected by the ignore walker.
use super::{FileState, metadata_fields};
use rayon::prelude::*;
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io,
    mem::{offset_of, size_of},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawFd},
    path::Path,
};

type Pending<'a> = HashMap<&'a OsStr, (&'a mut u64, &'a mut u128)>;

pub(super) fn fill_metadata(root: &Path, files: &mut [FileState]) -> io::Result<()> {
    let mut groups: HashMap<&Path, Pending<'_>> = HashMap::new();
    for file in files {
        let (Some(dir), Some(name)) = (file.path.parent(), file.path.file_name()) else {
            // A walk rooted at a single file has an empty relative path.
            (file.len, file.modified_nanos) = metadata_fields(&fs::symlink_metadata(root)?);
            continue;
        };
        groups
            .entry(dir)
            .or_default()
            .insert(name, (&mut file.len, &mut file.modified_nanos));
    }
    groups.into_par_iter().try_for_each_init(
        || vec![0; 64 * 1024],
        |buffer, (dir, mut pending)| {
            let dir = root.join(dir);
            read_directory(&dir, &mut pending, buffer);
            // Unsupported filesystems, incomplete attributes, and names missing
            // from the second enumeration all use the original metadata path.
            for (name, (len, modified)) in pending {
                (*len, *modified) = metadata_fields(&fs::symlink_metadata(dir.join(name))?);
            }
            Ok(())
        },
    )
}

const COMMON: u32 = libc::ATTR_CMN_NAME | libc::ATTR_CMN_OBJTYPE | libc::ATTR_CMN_MODTIME;

// Darwin packs the requested attributes in bitmap order, aligned to four
// bytes. FSOPT_PACK_INVAL_ATTRS reserves slots even for unavailable values.
#[repr(C, packed(4))]
struct Record {
    length: u32,
    returned: libc::attribute_set_t,
    name: libc::attrreference_t,
    kind: u32,
    modified: libc::timespec,
    size: libc::off_t,
}

fn read_directory(dir: &Path, pending: &mut Pending<'_>, buffer: &mut [u8]) {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
    else {
        return;
    };
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS | COMMON,
        volattr: 0,
        dirattr: 0,
        fileattr: libc::ATTR_FILE_DATALENGTH,
        forkattr: 0,
    };
    while !pending.is_empty() {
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
            break;
        }
        let mut rest = &buffer[..];
        for _ in 0..count {
            let Some(tail) = parse(rest, pending) else {
                return;
            };
            rest = tail;
            if pending.is_empty() {
                return;
            }
        }
    }
}

fn parse<'a>(bytes: &'a [u8], pending: &mut Pending<'_>) -> Option<&'a [u8]> {
    // SAFETY: Record contains only integer fields. The bounds check covers
    // the entire fixed portion, and the buffer need not be aligned.
    let header = bytes.get(..size_of::<Record>())?;
    let r = unsafe { header.as_ptr().cast::<Record>().read_unaligned() };
    let (record, tail) = bytes.split_at_checked(r.length as usize)?;
    if record.len() < header.len() {
        return None;
    }
    const VREG: u32 = 1;
    if r.returned.commonattr & COMMON == COMMON
        && r.returned.fileattr & libc::ATTR_FILE_DATALENGTH != 0
        && r.kind == VREG
    {
        let start = offset_of!(Record, name).checked_add_signed(r.name.attr_dataoffset as isize)?;
        let modified = r.modified;
        if start < header.len() || !(0..1_000_000_000).contains(&modified.tv_nsec) {
            return None;
        }
        let length = r.name.attr_length as usize;
        let name = record.get(start..)?.get(..length)?.strip_suffix(&[0])?;
        let size = u64::try_from(r.size).ok()?;
        let nanos = modified.tv_sec as i128 * 1_000_000_000 + modified.tv_nsec as i128;
        if let Some((len, modified)) = pending.remove(OsStr::from_bytes(name)) {
            *len = size;
            *modified = nanos.max(0) as u128;
        }
    }
    Some(tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_only_requested_names_across_multiple_reads() {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<_> = (0..32).map(|i| format!("源文件-{i}.rs")).collect();
        let mut actual = vec![(0, 0); names.len()];
        let mut expected = Vec::new();
        let mut pending = Pending::new();
        for (i, (name, (len, modified))) in names.iter().zip(&mut actual).enumerate() {
            let path = dir.path().join(name);
            fs::write(&path, vec![b'a'; i]).unwrap();
            expected.push(metadata_fields(&fs::symlink_metadata(path).unwrap()));
            pending.insert(OsStr::new(name), (len, modified));
        }
        fs::write(dir.path().join("ignored"), "skip").unwrap();
        fs::create_dir(dir.path().join("nested")).unwrap();
        read_directory(dir.path(), &mut pending, &mut [0; 512]);
        assert!(
            pending.is_empty(),
            "all selected names should use bulk metadata"
        );
        assert_eq!(actual, expected);
    }

    #[test]
    fn malformed_record_lengths_leave_names_pending() {
        let mut len = 0;
        let mut modified = 0;
        let mut pending = Pending::from([(OsStr::new("file"), (&mut len, &mut modified))]);
        let mut buffer = [0; size_of::<Record>()];
        for length in [0u32, 4, u32::MAX] {
            buffer[..4].copy_from_slice(&length.to_ne_bytes());
            assert!(parse(&buffer, &mut pending).is_none());
        }
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn missing_names_are_checked_individually() {
        let dir = tempfile::tempdir().unwrap();
        let mut files = [FileState {
            path: "deleted".into(),
            len: 1,
            modified_nanos: 2,
        }];
        let error = fill_metadata(dir.path(), &mut files).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }
}

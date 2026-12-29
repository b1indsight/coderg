//! Read-only search view of the existing fixed-integer binary layouts.
//! Only the small header and segment directory are deserialized. File records
//! stay mapped; integrity verification is deferred until cache state is used.
use super::*;
#[cfg(unix)]
use memmap2::{Mmap, MmapOptions};
#[cfg(not(unix))]
use std::io::Read;
use std::{fs::File, ops::Range};

#[cfg(unix)]
type Bytes = Mmap;
#[cfg(not(unix))]
type Bytes = Vec<u8>;

#[derive(Deserialize)]
struct Header {
    version: u32,
    root: PathBuf,
    generation: u64,
    git_repository: bool,
    git_head: Option<String>,
    git_tree: Option<String>,
}

struct DocumentSlot {
    path: Range<usize>,
    tail: usize,
}

#[cfg(target_os = "macos")]
pub fn file_stamp(meta: &std::fs::Metadata) -> (u64, u64, i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino(), meta.mtime(), meta.mtime_nsec())
}

pub struct View {
    #[cfg(target_os = "macos")]
    pub stamp: (u64, u64, i64, i64),
    bytes: Bytes,
    source_offset: usize,
    source_count: usize,
    documents: Vec<DocumentSlot>,
    pub long_line_ids: Vec<u32>,
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Cursor<'_> {
    fn take(&mut self, count: usize) -> Result<Range<usize>> {
        let end = self
            .at
            .checked_add(count)
            .context("manifest offset overflow")?;
        if end > self.bytes.len() {
            bail!("truncated manifest record");
        }
        let range = self.at..end;
        self.at = end;
        Ok(range)
    }

    fn u64(&mut self) -> Result<u64> {
        let range = self.take(8)?;
        Ok(u64::from_le_bytes(self.bytes[range].try_into()?))
    }

    fn count(&mut self, minimum: usize) -> Result<usize> {
        let count = usize::try_from(self.u64()?)?;
        if count > (self.bytes.len() - self.at) / minimum {
            bail!("manifest record count exceeds payload");
        }
        Ok(count)
    }

    fn path(&mut self) -> Result<Range<usize>> {
        let len = usize::try_from(self.u64()?)?;
        let range = self.take(len)?;
        std::str::from_utf8(&self.bytes[range.clone()])?;
        Ok(range)
    }
}

impl View {
    pub fn open(path: &Path) -> Result<(Manifest, Self)> {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        let len = metadata.len();
        if len == 0 || len > 1_073_741_824 {
            bail!("invalid manifest size");
        }
        // Writers atomically replace manifests and never modify mapped bytes.
        #[cfg(unix)]
        let bytes = unsafe { MmapOptions::new().map(&file)? };
        // Do not hold a mapping that could prevent atomic replacement on other
        // platforms. The same record view still avoids owned deserialization.
        #[cfg(not(unix))]
        let bytes = {
            let mut bytes = Vec::with_capacity(len as usize);
            (&file).read_to_end(&mut bytes)?;
            bytes
        };
        if !bytes.starts_with(MAGIC) {
            bail!("unsupported manifest header; rebuild the index");
        }
        let payload = bytes.get(28..).context("truncated manifest identity")?;
        let (registry, used): (Option<RegistryIdentity>, usize) =
            bincode::serde::decode_from_slice(payload, config())?;
        let mut at = 28 + used;
        let (header, used): (Header, usize) =
            bincode::serde::decode_from_slice(&bytes[at..], config())?;
        at += used;
        let mut cursor = Cursor { bytes: &bytes, at };
        let source_count = cursor.count(32)?;
        let source_offset = cursor.at;
        for _ in 0..source_count {
            cursor.path()?;
            cursor.take(24)?; // length and mtime; no FileState allocation
        }
        let count = cursor.count(44)?;
        let mut documents = Vec::with_capacity(count);
        let mut long_line_ids = Vec::new();
        for id in 0..count {
            let path = cursor.path()?;
            let tail = cursor.take(36)?.start;
            if bytes[tail + 24] > 1 || bytes[tail + 25] > 1 || bytes[tail + 27] > 1 {
                bail!("invalid document flags");
            }
            // Collect these during the layout scan to avoid walking the
            // entire manifest again when a binary candidate needs them.
            if bytes[tail + 24] != 0 && bytes[tail + 25] != 0 && bytes[tail + 26] != 0 {
                long_line_ids.push(id as u32);
            }
            documents.push(DocumentSlot { path, tail });
        }
        let (segments, used): (Vec<SegmentMeta>, usize) =
            bincode::serde::decode_from_slice(&bytes[cursor.at..], config())?;
        if cursor.at + used != bytes.len() {
            bail!("trailing data in binary manifest");
        }
        let manifest = Manifest {
            registry,
            publication: None, // Untrusted until materialize verifies the payload.
            version: header.version,
            root: header.root,
            generation: header.generation,
            git_repository: header.git_repository,
            git_head: header.git_head,
            git_tree: header.git_tree,
            source_state: Vec::new(),
            documents: Vec::new(),
            segments,
        };
        Ok((
            manifest,
            Self {
                #[cfg(target_os = "macos")]
                stamp: file_stamp(&metadata),
                bytes,
                source_offset,
                source_count,
                documents,
                long_line_ids,
            },
        ))
    }

    pub fn materialize(&self) -> Result<Manifest> {
        decode(&self.bytes)
    }

    pub fn source_len(&self) -> usize {
        self.source_count
    }

    pub fn same_source(&self, current: &[FileState]) -> Result<bool> {
        if current.len() != self.source_count {
            return Ok(false);
        }
        let mut cursor = Cursor {
            bytes: &self.bytes,
            at: self.source_offset,
        };
        for state in current {
            let path = cursor.path()?;
            let len = cursor.u64()?;
            let modified = cursor.take(16)?;
            if state.path.to_str().map(str::as_bytes) != Some(&self.bytes[path])
                || state.len != len
                || state.modified_nanos != u128::from_le_bytes(self.bytes[modified].try_into()?)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn document_path(&self, id: u32) -> Result<&Path> {
        let slot = self
            .documents
            .get(id as usize)
            .context("invalid document ID")?;
        Ok(Path::new(std::str::from_utf8(
            &self.bytes[slot.path.clone()],
        )?))
    }

    pub fn is_live(&self, id: u32, segment: Option<u64>) -> Result<bool> {
        let slot = self
            .documents
            .get(id as usize)
            .context("invalid document ID")?;
        if self.bytes[slot.tail + 24] == 0 || self.bytes[slot.tail + 25] == 0 {
            return Ok(false);
        }
        Ok(match segment {
            None => true,
            Some(id) => {
                id == u64::from_le_bytes(self.bytes[slot.tail + 28..slot.tail + 36].try_into()?)
            }
        })
    }

    pub fn reader_profile(&self, id: u32) -> Result<ReaderProfile> {
        let tail = self
            .documents
            .get(id as usize)
            .context("invalid document ID")?
            .tail;
        Ok(ReaderProfile {
            growth: self.bytes[tail + 26],
            late_nul: self.bytes[tail + 27] != 0,
        })
    }

    pub fn active_document_ids(&self) -> Vec<u32> {
        self.documents
            .iter()
            .enumerate()
            .filter(|(_, slot)| self.bytes[slot.tail + 24] != 0 && self.bytes[slot.tail + 25] != 0)
            .map(|(id, _)| id as u32)
            .collect()
    }
}

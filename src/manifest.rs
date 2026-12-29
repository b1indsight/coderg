//! Manifest wire schema. Changing binary field order/types requires a new magic.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[path = "manifest/view.rs"]
pub mod view;

pub const FILE_NAME: &str = "manifest.bin";
const MAGIC: &[u8; 8] = b"CDRGMF03";

fn config() -> impl bincode::config::Config {
    bincode::config::standard()
        .with_little_endian()
        .with_fixed_int_encoding()
        .with_limit::<1_073_741_824>()
}

pub fn encode(manifest: &Manifest) -> Result<Vec<u8>> {
    let payload = bincode::serde::encode_to_vec(manifest, config())?;
    let mut bytes = MAGIC.to_vec();
    bytes.extend(git2::Oid::hash_object(git2::ObjectType::Blob, &payload)?.as_bytes());
    bytes.extend(payload);
    Ok(bytes)
}

pub fn publication(bytes: &[u8]) -> Option<[u8; 20]> {
    bytes.strip_prefix(MAGIC)?.get(..20)?.try_into().ok()
}

pub fn decode(bytes: &[u8]) -> Result<Manifest> {
    if let Some(data) = bytes.strip_prefix(MAGIC) {
        if data.len() < 20 {
            bail!("truncated manifest identity");
        }
        let (identity, payload) = data.split_at(20);
        if git2::Oid::hash_object(git2::ObjectType::Blob, payload)?.as_bytes() != identity {
            bail!("manifest checksum mismatch");
        }
        let (mut manifest, consumed): (Manifest, usize) =
            bincode::serde::decode_from_slice(payload, config())?;
        if consumed != payload.len() {
            bail!("trailing data in binary manifest");
        }
        manifest.publication = Some(identity.try_into()?);
        Ok(manifest)
    } else {
        bail!("unsupported manifest header; rebuild the index")
    }
}

pub fn read(path: &Path) -> Result<Manifest> {
    decode(&fs::read(path)?).with_context(|| format!("cannot decode manifest {}", path.display()))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryIdentity {
    pub epoch: u64,
    pub count: usize,
    pub digest: [u8; 20],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub registry: Option<RegistryIdentity>,
    // Valid only after checksum validation on load or publication preparation.
    #[serde(skip)]
    pub publication: Option<[u8; 20]>,
    pub version: u32,
    pub root: PathBuf,
    pub generation: u64,
    pub git_repository: bool,
    pub git_head: Option<String>,
    pub git_tree: Option<String>,
    pub source_state: Vec<FileState>,
    pub documents: Vec<Document>,
    pub segments: Vec<SegmentMeta>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileState {
    pub path: PathBuf,
    pub len: u64,
    pub modified_nanos: u128,
}

/// State needed to replay ripgrep's buffer growth in path order.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReaderProfile {
    pub growth: u8,
    pub late_nul: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document {
    pub path: PathBuf,
    pub len: u64,
    pub modified_nanos: u128,
    pub active: bool,
    pub searchable: bool,
    pub reader: ReaderProfile,
    pub segment_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentMeta {
    pub id: u64,
    pub lookup: PathBuf,
    pub postings: PathBuf,
    pub ngrams: u64,
}

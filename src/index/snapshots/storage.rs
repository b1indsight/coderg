use super::*;

pub(super) fn config() -> impl bincode::config::Config {
    bincode::config::standard()
        .with_fixed_int_encoding()
        .with_limit::<268_435_456>()
}

pub(in crate::index) fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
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

pub(in crate::index) fn write<T: Serialize>(path: &Path, value: &T) -> Result<()> {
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

pub(super) fn state_path(directory: &Path) -> PathBuf {
    directory.join("snapshots/state.bin")
}

pub(super) fn snapshot_path(directory: &Path, epoch: u64, tree: &str) -> PathBuf {
    directory
        .join("snapshots")
        .join(format!("{epoch:020}-{tree}.bin"))
}

pub(super) fn state_for(directory: &Path, manifest: &Manifest) -> Option<Published> {
    let path = state_path(directory);
    let published = read::<Published>(&path);
    published.filter(|Published { state, .. }| {
        state.version == CACHE_VERSION
            && state.oids.len() == manifest.documents.len()
            && manifest.publication == Some(state.manifest)
            && manifest.registry.as_ref().is_some_and(|registry| {
                registry.epoch == state.epoch
                    && registry.count == manifest.documents.len()
                    && state.registries.get(&registry.count) == Some(&registry.digest)
            })
    })
}

pub(in crate::index) fn reader_lock(directory: &Path) -> Result<File> {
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

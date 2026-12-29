use super::*;

pub(super) fn register(
    manifest: &mut Manifest,
    state: &mut State,
    current: &[FileState],
) -> Result<HashMap<PathBuf, u32>> {
    let mut registry = manifest
        .registry
        .clone()
        .filter(|r| r.epoch == state.epoch && state.registries.get(&r.count) == Some(&r.digest))
        .unwrap_or(crate::manifest::RegistryIdentity {
            epoch: state.epoch,
            count: 0,
            digest: [0; 20],
        });
    let mut ids: HashMap<_, _> = manifest
        .documents
        .iter()
        .enumerate()
        .map(|(id, doc)| (doc.path.clone(), id as u32))
        .collect();
    for source in current {
        if !ids.contains_key(&source.path) {
            let id = u32::try_from(manifest.documents.len()).context("too many documents")?;
            ids.insert(source.path.clone(), id);
            manifest.documents.push(Document {
                path: source.path.clone(),
                len: source.len,
                modified_nanos: source.modified_nanos,
                active: false,
                searchable: false,
                reader: Default::default(),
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
    manifest.registry = Some(registry);

    Ok(ids)
}

pub(super) struct Files<'a> {
    pub(super) ids: HashMap<PathBuf, u32>,
    pub(super) old_states: HashMap<&'a Path, &'a FileState>,
    pub(super) old_documents: &'a [Document],
    pub(super) current_by_id: HashMap<usize, &'a FileState>,
    pub(super) previous_oids: Vec<Option<BlobId>>,
    pub(super) working_oids: Vec<Option<BlobId>>,
    pub(super) contents: InitialContents,
}
pub(super) fn identify<'a>(
    manifest: &Manifest,
    current: &'a [FileState],
    previous: Option<&'a Manifest>,
    old_oids: Vec<Option<BlobId>>,
    ids: HashMap<PathBuf, u32>,
    budget: MemoryBudget,
) -> Result<Files<'a>> {
    let initial = previous.is_none();
    let old_documents = previous.map_or(&[][..], |m| m.documents.as_slice());
    let old_states: HashMap<_, _> = previous
        .into_iter()
        .flat_map(|m| &m.source_state)
        .map(|s| (s.path.as_path(), s))
        .collect();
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
            Ok((id, oid, bytes))
        })
        .collect::<Result<_>>()?;
    let mut working_oids = vec![None; manifest.documents.len()];
    let mut previous_oids = old_oids;
    previous_oids.resize(manifest.documents.len(), None);
    for (id, oid, bytes) in hashes {
        if let Some(slot) = contents.files.get_mut(id) {
            *slot = bytes;
        }
        working_oids[id] = Some(oid);
    }

    Ok(Files {
        ids,
        old_states,
        old_documents,
        current_by_id,
        previous_oids,
        working_oids,
        contents,
    })
}

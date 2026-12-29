use super::*;

/// Metadata equality remains the normal refresh contract. Validate changed
/// files around hashing/extraction so ordinary concurrent edits abort publish.
pub(super) fn check_source(root: &Path, state: &FileState) -> Result<()> {
    let metadata = fs::metadata(root.join(&state.path))?;
    let modified = metadata
        .modified()?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    if metadata.len() != state.len || modified != state.modified_nanos {
        bail!(
            "source changed while indexing {}; retry the search",
            state.path.display()
        );
    }
    Ok(())
}

pub(super) fn initial_tree_oids(
    repo: &Repository,
    tree: Option<&git2::Tree<'_>>,
    documents: &[Document],
) -> Result<HashMap<usize, Option<Oid>>> {
    fn directory(
        repo: &Repository,
        path: &Path,
        cache: &mut HashMap<PathBuf, Option<Oid>>,
    ) -> Result<Option<Oid>> {
        if let Some(oid) = cache.get(path) {
            return Ok(*oid);
        }
        let parent = directory(repo, path.parent().unwrap_or(Path::new("")), cache)?;
        let oid = if let Some(parent) = parent {
            let tree = repo.find_tree(parent)?;
            match tree.get_path(Path::new(path.file_name().unwrap())) {
                Ok(entry) if entry.kind() == Some(ObjectType::Tree) => Some(entry.id()),
                Ok(_) => None,
                Err(e) if e.code() == git2::ErrorCode::NotFound => None,
                Err(e) => return Err(e.into()),
            }
        } else {
            None
        };
        cache.insert(path.to_owned(), oid);
        Ok(oid)
    }
    let mut directories = HashMap::from([(PathBuf::new(), tree.map(|t| t.id()))]);
    let mut grouped: HashMap<&Path, Vec<usize>> = HashMap::new();
    for (id, doc) in documents.iter().enumerate() {
        grouped
            .entry(doc.path.parent().unwrap_or(Path::new("")))
            .or_default()
            .push(id);
    }
    let mut result = HashMap::with_capacity(documents.len());
    for (parent, ids) in grouped {
        let tree = directory(repo, parent, &mut directories)?
            .map(|oid| repo.find_tree(oid))
            .transpose()?;
        for id in ids {
            let oid = if let Some(tree) = &tree {
                match tree.get_path(Path::new(documents[id].path.file_name().unwrap())) {
                    Ok(entry) if matches!(entry.filemode(), 0o100644 | 0o100755) => {
                        Some(entry.id())
                    }
                    Ok(_) => None,
                    Err(e) if e.code() == git2::ErrorCode::NotFound => None,
                    Err(e) => return Err(e.into()),
                }
            } else {
                None
            };
            result.insert(id, oid);
        }
    }
    Ok(result)
}

pub(super) fn extract(
    root: &Path,
    git_dir: &Path,
    directory: &Path,
    budget: MemoryBudget,
    sources: &[Source],
    durable: bool,
    contents: &InitialContents,
) -> Result<Option<(Vec<IndexedFile>, SegmentMeta)>> {
    if sources.is_empty() {
        return Ok(None);
    }
    let workers = budget.workers(sources.len());
    let mut postings =
        PostingsBuilder::new(directory, budget.record_bytes(workers) - contents.reserved);
    let mut profiles = vec![None; sources.len()];
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| -> Result<()> {
        let (sender, receiver) = mpsc::sync_channel(workers);
        for _ in 0..workers {
            let sender = sender.clone();
            let next = &next;
            scope.spawn(move || {
                let mut repository = None;
                loop {
                    let position = next.fetch_add(1, Ordering::Relaxed);
                    let Some(source) = sources.get(position) else {
                        break;
                    };
                    let result = (|| -> Result<()> {
                        let emit = |grams, reader| {
                            sender
                                .send(Ok((position, grams, reader)))
                                .map_err(|_| anyhow::anyhow!("snapshot build cancelled"))
                        };
                        if let Some(oid) = source.blob {
                            if repository.is_none() {
                                repository = Some(Repository::open(git_dir)?);
                            }
                            let blob = repository
                                .as_ref()
                                .unwrap()
                                .find_blob(Oid::from_bytes(&oid)?)?;
                            hash_reader_chunks(blob.content(), emit)?;
                        } else if let Some(bytes) = contents
                            .files
                            .get(source.id as usize)
                            .and_then(Option::as_deref)
                        {
                            // OID and grams come from the same checked byte snapshot.
                            hash_reader_chunks(bytes, emit)?;
                        } else {
                            check_source(root, &source.state)?;
                            hash_file_chunks(&root.join(&source.state.path), emit)?;
                            check_source(root, &source.state)?;
                        }
                        Ok(())
                    })();
                    if let Err(error) = result {
                        let _ = sender.send(Err(error));
                        break;
                    }
                }
            });
        }
        drop(sender);
        for message in receiver {
            let (position, grams, reader) = message?;
            profiles[position] = Some(reader);
            postings.extend(sources[position].id, &grams)?;
        }
        Ok(())
    })?;
    let files = sources
        .iter()
        .zip(profiles)
        .map(|(source, profile)| IndexedFile {
            id: source.id,
            state: source.state.clone(),
            searchable: profile.is_some(),
            reader: profile.unwrap_or_default(),
        })
        .collect();
    let segment = postings.write_with_durability(next_segment_id(directory), durable)?;
    Ok(Some((files, segment)))
}

pub(super) fn document(file: IndexedFile, segment_id: u64) -> Document {
    Document {
        path: file.state.path,
        len: file.state.len,
        modified_nanos: file.state.modified_nanos,
        active: true,
        searchable: file.searchable,
        reader: file.reader,
        segment_id,
    }
}

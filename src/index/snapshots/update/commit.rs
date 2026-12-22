use super::*;

pub(super) enum Origin {
    Cached(Snapshot),
    New(Option<(String, Snapshot)>),
}

impl Update<'_> {
    pub(super) fn resolve_base(
        &self,
        manifest: &Manifest,
        state: &State,
        undo: Option<&OverlayUndo>,
        previous: Option<&Manifest>,
        previous_oids: &[Option<BlobId>],
        validated: &[segment::Segment],
    ) -> Result<Origin> {
        let directory = self.directory;
        let repo = &self.repo;

        let tree_id = self.tree_id;
        let head = self.head;
        // Both an overlay refresh and a new child commit can use the last
        // publication. Other branches still resolve their own immutable layers.
        let resolve = |id: &str| {
            if id == state.active
                && let (Some(undo), Some(old)) = (undo, previous)
                && let Some(mut snapshot) = undo.restore(directory, old, previous_oids, validated)
            {
                snapshot.checkpoint = Some(id.to_owned());
                return Some(snapshot);
            }
            snapshot_for(directory, state, id, manifest, validated)
        };

        if let Some(base) = resolve(tree_id) {
            return Ok(Origin::Cached(base));
        }
        // Prefer a known Git parent on branch switches. Otherwise skip directly
        // from the last observed tree. Never link a damaged layer to a descendant.

        if state.roots.contains_key(tree_id) || state.roots.is_empty() {
            return Ok(Origin::New(None));
        }
        let commit = repo.find_commit(Oid::from_str(head)?)?;
        let parent = commit
            .parent_ids()
            .find_map(|id| state.commits.get(&id.to_string()))
            .unwrap_or(&state.active);
        Ok(Origin::New(
            resolve(parent).map(|base| (parent.clone(), base)),
        ))
    }

    pub(super) fn index_commit(
        &self,
        manifest: &Manifest,
        files: &Files,
        base: &mut Snapshot,

        prior: Option<(String, Snapshot)>,
        metas: &mut HashMap<u64, SegmentMeta>,
    ) -> Result<Delta> {
        let repo = &self.repo;

        let (parent, mut prior_base) = prior.unzip();
        let tree_id = self.tree_id;
        let ids = &files.ids;
        let initial = self.initial;
        let tree = repo.find_tree(Oid::from_str(tree_id)?)?;
        let workdir = repo
            .workdir()
            .context("Git repository has no worktree")?
            .canonicalize()?;
        let prefix = manifest
            .root
            .strip_prefix(&workdir)
            .context("search root is outside Git worktree")?;
        // Diff paths are relative to the searched subtree, so they map directly
        // to document IDs without repository-prefix allocations per document.
        let scoped = |tree: &git2::Tree<'_>| -> Result<Option<git2::Tree<'_>>> {
            if prefix.as_os_str().is_empty() {
                return Ok(Some(repo.find_tree(tree.id())?));
            }
            match tree.get_path(prefix) {
                Ok(entry) if entry.kind() == Some(ObjectType::Tree) => {
                    Ok(Some(repo.find_tree(entry.id())?))
                }
                Ok(_) => Ok(None),
                Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            }
        };
        let target_tree = scoped(&tree)?;
        let mut changes = if initial {
            initial_tree_oids(repo, target_tree.as_ref(), &manifest.documents)?
        } else {
            HashMap::new()
        };
        let mut inherited = None;
        if let Some(prior) = &mut prior_base
            && let Some(parent) = parent
            && let Ok(prior_tree) = repo.find_tree(Oid::from_str(&parent)?)
        {
            let prior_tree = scoped(&prior_tree)?;
            if prior_tree.is_some() || target_tree.is_some() {
                record_diff(
                    repo,
                    prior_tree.as_ref(),
                    target_tree.as_ref(),
                    ids,
                    &mut changes,
                )?;
            }
            // The prior snapshot remains on disk. Transfer its validated mapping
            // in memory; unchanged entries require neither cloning nor hashing.
            base.checkpoint = prior.checkpoint.take();
            base.documents = std::mem::take(&mut prior.documents);
            inherited = Some(parent);
        }

        let pending_base = resolve_documents(
            repo,
            manifest,
            files,
            base,
            prior_base.as_ref(),
            target_tree.as_ref(),
            &mut changes,
        )?;
        if let Some((files, meta)) = extract(
            &manifest.root,
            repo.path(),
            self.directory,
            self.budget,
            &pending_base,
            SegmentOutput {
                durable: self.durable,
                files: base.documents.iter().flatten().count(),
            },
            &files.contents,
        )? {
            for file in files {
                let id = file.id as usize;
                base.documents[id].as_mut().unwrap().document = document(file, meta.id);
            }
            metas.insert(meta.id, meta);
        }
        let base_ids: HashSet<_> = base
            .documents
            .iter()
            .flatten()
            .filter(|d| d.document.searchable)
            .map(|d| d.document.segment_id)
            .collect();
        base.segments = metas
            .values()
            .filter(|s| base_ids.contains(&s.id))
            .cloned()
            .collect();
        base.segments.sort_unstable_by_key(|s| s.id);

        Ok(Delta {
            indexed: pending_base.len(),
            changes,
            inherited,
        })
    }
}

fn resolve_documents(
    repo: &Repository,
    manifest: &Manifest,
    files: &Files,
    base: &mut Snapshot,
    prior_base: Option<&Snapshot>,
    target_tree: Option<&git2::Tree>,
    changes: &mut HashMap<usize, Option<Oid>>,
) -> Result<Vec<Source>> {
    let Files {
        old_documents,
        current_by_id,
        working_oids,
        previous_oids,
        ..
    } = files;
    base.documents.resize(manifest.documents.len(), None);
    let mut pending_base = Vec::new();
    for (id, doc) in manifest.documents.iter().enumerate() {
        let change = changes.get(&id);
        if change.is_none() && base.documents[id].is_some() {
            continue;
        }
        // Clear the inherited entry even if the change deletes the path.
        let displaced = base.documents[id].take();
        let git_oid = match change {
            Some(Some(oid)) => *oid,
            Some(None) => continue,
            None => {
                let Some(tree) = target_tree else { continue };
                match tree.get_path(&doc.path) {
                    Ok(entry) if matches!(entry.filemode(), 0o100644 | 0o100755) => entry.id(),
                    Ok(_) => continue,
                    Err(e) if e.code() == git2::ErrorCode::NotFound => continue,
                    Err(e) => return Err(e.into()),
                }
            }
        };
        let oid = blob_id(git_oid);
        let reusable = old_documents
            .get(id)
            .filter(|doc| doc.active && previous_oids[id] == Some(oid))
            .cloned()
            .or_else(|| {
                displaced
                    .as_ref()
                    .or_else(|| {
                        prior_base
                            .and_then(|base| base.documents.get(id))
                            .and_then(Option::as_ref)
                    })
                    .filter(|cached| cached.oid == oid)
                    .map(|cached| cached.document.clone())
            });
        if let Some(document) = reusable {
            base.documents[id] = Some(CachedDocument { oid, document });
        } else {
            let source = if working_oids[id] == Some(oid) {
                Source {
                    id: id as u32,
                    state: (*current_by_id[&id]).clone(),
                    blob: None,
                }
            } else {
                let blob = repo.find_blob(git_oid)?;
                Source {
                    id: id as u32,
                    state: FileState {
                        path: doc.path.clone(),
                        len: blob.size() as u64,
                        modified_nanos: 0,
                    },
                    blob: Some(oid),
                }
            };
            pending_base.push(source);
            // Filled with the new segment reference after extraction.
            base.documents[id] = Some(CachedDocument {
                oid,
                document: doc.clone(),
            });
        }
        changes.insert(id, Some(git_oid));
    }

    Ok(pending_base)
}
fn record_diff(
    repo: &Repository,
    prior_tree: Option<&git2::Tree>,
    target_tree: Option<&git2::Tree>,
    ids: &HashMap<PathBuf, u32>,
    changes: &mut HashMap<usize, Option<Oid>>,
) -> Result<()> {
    let diff = repo.diff_tree_to_tree(prior_tree, target_tree, None)?;
    for delta in diff.deltas() {
        if let Some(path) = delta.old_file().path()
            && let Some(&id) = ids.get(path)
        {
            changes.insert(id as usize, None);
        }
        let file = delta.new_file();
        if let Some(path) = file.path()
            && let Some(&id) = ids.get(path)
        {
            let oid = match file.mode() {
                git2::FileMode::Blob | git2::FileMode::BlobExecutable if !file.id().is_zero() => {
                    Some(file.id())
                }
                _ => None,
            };
            changes.insert(id as usize, oid);
        }
    }

    Ok(())
}

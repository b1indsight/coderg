use super::*;

// Materialize a standalone committed snapshot before retiring its ancestors.
// Files are unlinked only after the state and active manifest have both landed.
pub(super) fn replace_root(
    directory: &Path,
    manifest: &Manifest,
    published: &mut Published,
    head: Snapshot,
    layout: Layout,
) -> Result<()> {
    let state = &mut published.state;
    let tree = &state.active;
    let layer = Layer {
        root: manifest.root.clone(),
        tree: tree.clone(),
        parent: None,
        registry: manifest.registry.clone().context("missing registry")?,
        changes: head
            .documents
            .into_iter()
            .enumerate()
            .filter(|(_, value)| value.is_some())
            .collect(),
        segments: head.segments,
    };
    write(&snapshot_path(directory, state.epoch, tree), &layer)?;
    state.baseline.clone_from(tree);
    state.roots.clear();
    state.roots.insert(
        tree.clone(),
        layer
            .segments
            .iter()
            .flat_map(|s| [s.lookup.clone(), s.postings.clone()])
            .collect(),
    );
    state.commits.retain(|_, id| id == tree);
    state
        .registries
        .retain(|count, _| *count == layer.registry.count);
    published.layouts.clear();
    published.layouts.insert(tree.clone(), layout);
    Ok(())
}

pub(in crate::index) fn compacted(directory: &Path, manifest: &mut Manifest) -> Result<Vec<u8>> {
    let old = manifest::read(&directory.join(manifest::FILE_NAME))?;
    let encoded = manifest::encode(manifest)?;
    manifest.publication = manifest::publication(&encoded);
    if let Some(mut published) = state_for(directory, &old)
        && let Some(publication) = manifest.publication
    {
        published.state.manifest = publication;
        // A clean manual merge is itself a committed view. A mixed merge
        // must preserve the original HEAD mapping for undo.
        if let Some(undo) = &published.undo
            && undo.entries.is_empty()
            && let Some(head) = undo.restore(directory, manifest, &published.state.oids, &[])
        {
            let mut layout = Layout::default();
            if let Some(first) = manifest.segments.first() {
                layout.base = Some(first.id);
                layout.base_bytes = compaction::bytes(directory, first)?;
            }
            layout.sync(directory, &published.state, &head)?;
            replace_root(directory, manifest, &mut published, head, layout)?;
        }
        published.undo = None;
        write(&state_path(directory), &published)?;
    }
    Ok(encoded)
}

/// Writers hold write.lock; readers hold read.lock only while opening mmaps.
/// Unix mappings survive unlink. Other platforms defer segment reclamation.
pub(in crate::index) fn collect_garbage(directory: &Path, manifest: &Manifest) -> Result<()> {
    let Some(published) = state_for(directory, manifest) else {
        return Ok(());
    };
    collect_garbage_with_state(directory, manifest, &published)
}

pub(super) fn collect_garbage_with_state(
    directory: &Path,
    manifest: &Manifest,
    published: &Published,
) -> Result<()> {
    let Published { state, undo, .. } = published;
    {
        let mut live: HashSet<PathBuf> = manifest
            .segments
            .iter()
            .flat_map(|s| [s.lookup.clone(), s.postings.clone()])
            .collect();
        // An overlay can hide every document in a W checkpoint.
        if let Some(patch) = undo {
            for meta in &patch.hidden_segments {
                live.insert(meta.lookup.clone());
                live.insert(meta.postings.clone());
            }
        }
        let mut roots = HashSet::from([state_path(directory)]);
        for (tree, segments) in &state.roots {
            roots.insert(snapshot_path(directory, state.epoch, tree));
            live.extend(segments.iter().cloned());
        }
        let guard = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("read.lock"))?;
        guard.lock()?;
        #[cfg(unix)]
        if let Ok(entries) = fs::read_dir(directory.join("segments")) {
            for entry in entries {
                let entry = entry?;
                let path = PathBuf::from("segments").join(entry.file_name());
                if matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("lookup" | "postings")
                ) && !live.contains(&path)
                {
                    fs::remove_file(entry.path())?;
                }
            }
        }
        for entry in fs::read_dir(directory.join("snapshots"))? {
            let entry = entry?;
            if entry.path().extension().is_some_and(|e| e == "bin")
                && !roots.contains(&entry.path())
            {
                fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

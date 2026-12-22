use super::*;

impl OverlayUndo {
    pub(super) fn capture(head: &Snapshot, manifest: &Manifest, oids: &[Option<BlobId>]) -> Self {
        let mut entries = Vec::new();
        for (id, cached) in head.documents.iter().enumerate() {
            let doc = &manifest.documents[id];
            let original = cached.as_ref().map(|c| c.oid);
            if original != oids[id] || doc.active != cached.is_some() {
                entries.push((id, cached.clone()));
            }
        }
        let visible: HashSet<_> = manifest.segments.iter().map(|s| s.id).collect();
        let hidden_segments = head
            .segments
            .iter()
            .filter(|s| !visible.contains(&s.id))
            .cloned()
            .collect();
        Self {
            entries,
            hidden_segments,
        }
    }

    pub(super) fn restore(
        &self,
        directory: &Path,
        manifest: &Manifest,
        oids: &[Option<BlobId>],
        validated: &[segment::Segment],
    ) -> Option<Snapshot> {
        let mut documents = Vec::with_capacity(manifest.documents.len());
        for (doc, oid) in manifest.documents.iter().zip(oids) {
            documents.push(if doc.active {
                Some(CachedDocument {
                    oid: (*oid)?,
                    document: doc.clone(),
                })
            } else {
                None
            });
        }
        for (id, old) in &self.entries {
            *documents.get_mut(*id)? = old.clone();
        }
        let metas = manifest
            .segments
            .iter()
            .chain(&self.hidden_segments)
            .map(|s| (s.id, s.clone()))
            .collect();
        validate_snapshot(
            directory,
            Snapshot {
                checkpoint: None,
                documents,
                segments: Vec::new(),
            },
            metas,
            validated,
        )
    }
}

#[cfg(all(test, unix))]
thread_local! {
    pub(super) static LAYER_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn snapshot_for(
    directory: &Path,
    state: &State,
    tree: &str,
    manifest: &Manifest,
    validated: &[segment::Segment],
) -> Option<Snapshot> {
    // Walk newest first. A deletion resolves an ID just as a replacement does.
    let mut snapshot = Snapshot::default();
    let mut seen = HashSet::new();
    let mut resolved = Vec::new();
    let mut metas = HashMap::new();
    let mut next = Some(tree.to_owned());
    while let Some(id) = next {
        if !state.roots.contains_key(&id) || !seen.insert(id.clone()) {
            return None;
        }
        #[cfg(all(test, unix))]
        LAYER_READS.set(LAYER_READS.get() + 1);
        let layer: Layer = read(&snapshot_path(directory, state.epoch, &id))?;
        if layer.root != manifest.root
            || layer.tree != id
            || layer.registry.epoch != state.epoch
            || layer.registry.count > manifest.documents.len()
            || state.registries.get(&layer.registry.count) != Some(&layer.registry.digest)
        {
            return None;
        }
        if id == tree {
            snapshot.documents.resize(layer.registry.count, None);
            resolved.resize(layer.registry.count, false);
        }
        for (index, value) in layer.changes {
            if index >= layer.registry.count {
                return None;
            }
            if !std::mem::replace(resolved.get_mut(index)?, true) {
                *snapshot.documents.get_mut(index)? = value;
            }
        }
        for meta in layer.segments {
            metas.entry(meta.id).or_insert(meta);
        }
        if layer.parent.is_none() {
            snapshot.checkpoint = Some(id);
        }
        next = layer.parent;
    }
    validate_snapshot(directory, snapshot, metas, validated)
}

fn validate_snapshot(
    directory: &Path,
    mut snapshot: Snapshot,
    mut metas: HashMap<u64, SegmentMeta>,
    validated: &[segment::Segment],
) -> Option<Snapshot> {
    let mut live = HashSet::new();
    for cached in snapshot.documents.iter().flatten() {
        let doc = &cached.document;
        if doc.searchable && live.insert(doc.segment_id) {
            snapshot.segments.push(metas.remove(&doc.segment_id)?);
        }
    }
    snapshot.segments.sort_unstable_by_key(|s| s.id);
    // Validate cached mappings before selecting them; bad/missing caches fall
    // back to normal extraction. The writer lock excludes segment collection.
    let loaded: HashMap<_, _> = validated.iter().map(|s| (s.meta.id, &s.meta)).collect();
    for meta in &snapshot.segments {
        if loaded.get(&meta.id).is_some_and(|known| *known == meta) {
            continue;
        }
        if segment::load(directory, meta).is_err() {
            return None;
        }
    }
    Some(snapshot)
}

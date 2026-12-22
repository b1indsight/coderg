use super::*;

impl Update<'_> {
    pub(super) fn overlay(
        &self,
        manifest: &mut Manifest,
        current: &[FileState],
        files: &Files,
        base: &Snapshot,
        mut metas: HashMap<u64, SegmentMeta>,
    ) -> Result<(usize, usize, compaction::Summary)> {
        let directory = self.directory;
        let budget = self.budget;
        let repo = &self.repo;
        let durable = self.durable;
        let Files {
            ids,
            working_oids,
            previous_oids,
            contents,
            old_states,
            old_documents,
            ..
        } = files;
        let base_ids: HashSet<_> = base.segments.iter().map(|s| s.id).collect();
        for document in &mut manifest.documents {
            document.active = false;
        }
        let mut pending_work = Vec::new();
        let mut reused = 0;
        for source in current {
            let id = ids[&source.path] as usize;
            let oid = working_oids[id].unwrap();
            let reusable = base.documents[id]
                .as_ref()
                .filter(|cached| cached.oid == oid)
                .map(|cached| &cached.document)
                .or_else(|| {
                    old_documents
                        .get(id)
                        .filter(|doc| doc.active && previous_oids[id] == Some(oid))
                });
            if let Some(document) = reusable {
                let active = &mut manifest.documents[id];
                active.active = true;
                active.len = source.len;
                active.modified_nanos = source.modified_nanos;
                active.searchable = document.searchable;
                active.segment_id = document.segment_id;
                if !old_states
                    .get(source.path.as_path())
                    .is_some_and(|old| *old == source)
                {
                    reused += 1;
                }
            } else {
                pending_work.push(Source {
                    id: id as u32,
                    state: source.clone(),
                    blob: None,
                });
            }
        }
        if let Some((files, meta)) = extract(
            &manifest.root,
            repo.path(),
            directory,
            budget,
            &pending_work,
            SegmentOutput {
                durable,
                files: current.len(),
            },
            contents,
        )? {
            for file in files {
                let id = file.id as usize;
                manifest.documents[id] = document(file, meta.id);
            }
            metas.insert(meta.id, meta);
        }
        let indexed = pending_work.len();
        let active_ids: HashSet<_> = manifest
            .documents
            .iter()
            .filter(|d| d.active && d.searchable)
            .map(|d| d.segment_id)
            .collect();
        manifest.segments = metas
            .into_values()
            .filter(|s| active_ids.contains(&s.id))
            .collect();
        manifest.segments.sort_unstable_by_key(|s| s.id);
        // Keep the commit baseline separate. Compact only the workspace overlay,
        // so a large abandoned edit never rewrites its immutable baseline.
        let overlay: Vec<_> = manifest
            .segments
            .iter()
            .filter(|s| !base_ids.contains(&s.id))
            .map(|s| s.id)
            .collect();
        let summary = if !pending_work.is_empty() && overlay.len() > MAX_OVERLAY_SEGMENTS {
            let inputs = &overlay[..overlay.len().min(compaction::MAX_MERGE_INPUTS)];
            compaction::merge(directory, manifest, inputs, next_segment_id(directory))?
        } else {
            compaction::Summary::default()
        };

        Ok((indexed, reused, summary))
    }
}

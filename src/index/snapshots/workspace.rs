use super::*;

pub(super) fn percent(bytes: u64, rate: u64) -> u64 {
    (u128::from(bytes) * u128::from(rate)).div_ceil(100) as u64
}

impl Layout {
    pub(super) fn sync(&mut self, directory: &Path, state: &State, head: &Snapshot) -> Result<()> {
        if self.base.is_none() {
            let original = state.roots.get(&state.baseline);
            if let Some(meta) = head
                .segments
                .iter()
                .find(|s| original.is_none_or(|paths| paths.contains(&s.lookup)))
            {
                self.base = Some(meta.id);
                self.base_bytes = compaction::bytes(directory, meta)?;
            }
        }
        let mut live: HashSet<_> = head.segments.iter().map(|s| s.id).collect();
        self.workspace.retain(|(id, _)| live.remove(id));
        for meta in &head.segments {
            if Some(meta.id) != self.base && live.contains(&meta.id) {
                self.workspace
                    .push((meta.id, compaction::bytes(directory, meta)?));
            }
        }
        Ok(())
    }

    pub(super) fn bytes(&self) -> u64 {
        self.workspace.iter().map(|(_, size)| size).sum()
    }

    pub(super) fn promote(&self) -> bool {
        self.workspace
            .first()
            .is_some_and(|&(_, size)| size >= percent(self.base_bytes, PROMOTION))
    }

    pub(super) fn due(&self) -> bool {
        self.promote()
            || (self.workspace.len() > 1
                && u128::from(self.bytes()) * 100
                    > u128::from(self.base_bytes) * u128::from(TRIGGER))
    }
}

// Compact only the committed mapping. A successful merge starts a new
// history chain, independent of both the inputs and the worktree overlay.
pub(super) fn workspace_view(
    directory: &Path,
    manifest: &Manifest,
    layout: &mut Layout,
    head: &Snapshot,
) -> Result<Option<Snapshot>> {
    if !layout.due() {
        return Ok(None);
    }
    let target = layout.bytes() - percent(layout.bytes(), REDUCTION);
    let mut clean = manifest.clone();
    clean.segments.clone_from(&head.segments);
    for (doc, cached) in clean.documents.iter_mut().zip(&head.documents) {
        if let Some(cached) = cached {
            doc.clone_from(&cached.document);
        } else {
            doc.active = false;
        }
    }
    while layout.promote() || layout.bytes() > target {
        if layout.promote() {
            let (oldest, size) = layout.workspace.remove(0);
            if let Some(base) = layout
                .base
                .filter(|id| clean.segments.iter().any(|s| s.id == *id))
            {
                let id = next_segment_id(directory);
                let merged = compaction::merge(directory, &mut clean, &[base, oldest], id)?;
                layout.base = Some(id);
                layout.base_bytes = merged.output_bytes;
            } else {
                // All B documents have already been superseded.
                layout.base = Some(oldest);
                layout.base_bytes = size;
            }
            break;
        }
        if layout.workspace.len() < 2 {
            break;
        }
        let mut bytes = 0;
        let mut inputs = Vec::new();
        // Include enough younger bytes to cover the outstanding reduction.
        // Even incompressible input makes progress by dropping at least one ID.
        let remaining = (layout.bytes() - target).saturating_add(layout.workspace[0].1);
        for &(id, size) in layout.workspace.iter().take(compaction::MAX_MERGE_INPUTS) {
            inputs.push(id);
            bytes += size;
            if inputs.len() >= 2 && bytes >= remaining {
                break;
            }
        }
        let id = next_segment_id(directory);
        let merged = compaction::merge(directory, &mut clean, &inputs, id)?;
        layout
            .workspace
            .splice(..inputs.len(), [(id, merged.output_bytes)]);
    }
    let mut documents = head.documents.clone();
    for (cached, doc) in documents.iter_mut().zip(clean.documents) {
        if let Some(cached) = cached {
            cached.document.segment_id = doc.segment_id;
        }
    }
    Ok(Some(Snapshot {
        checkpoint: None,
        documents,
        segments: clean.segments,
    }))
}

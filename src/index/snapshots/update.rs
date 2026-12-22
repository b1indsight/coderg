use super::*;

mod commit;
mod files;
mod overlay;
use commit::Origin;
use files::{Files, identify, register};

pub(super) fn update(
    directory: &Path,
    budget: MemoryBudget,
    mut manifest: Manifest,
    current: Vec<FileState>,
    previous: Option<&Manifest>,
    validated: &[segment::Segment],
) -> Result<(Manifest, usize, usize, compaction::Summary)> {
    let initial = previous.is_none();
    // refresh already checked this manifest under the writer lock.
    let cached = previous.and_then(|m| state_for(directory, m));
    let tree_id = manifest.git_tree.clone().context("missing Git tree")?;
    let head = manifest.git_head.clone().context("missing Git HEAD")?;
    let Published {
        mut state,
        undo,
        layouts,
    } = cached.unwrap_or_else(|| Published {
        layouts: HashMap::new(),
        undo: None,
        state: State {
            version: CACHE_VERSION,
            epoch: next_segment_id(directory),
            manifest: [0; 20],
            oids: vec![None; manifest.documents.len()],
            baseline: tree_id.clone(),
            active: tree_id.clone(),
            commits: HashMap::new(),
            roots: HashMap::new(),
            registries: HashMap::new(),
        },
    });

    let ids = register(&mut manifest, &mut state, &current)?;
    let files = identify(
        &manifest,
        &current,
        previous,
        std::mem::take(&mut state.oids),
        ids,
        budget,
    )?;
    let ctx = Update {
        directory,

        tree_id: &tree_id,
        head: &head,
        budget,
        initial,
        repo: Repository::discover(&manifest.root)?,
        durable: initial || !compaction::small_base(directory, &manifest)?,
    };

    let origin = ctx.resolve_base(
        &manifest,
        &state,
        undo.as_ref(),
        previous,
        &files.previous_oids,
        validated,
    )?;

    let mut metas: HashMap<_, _> = manifest
        .segments
        .iter()
        .map(|meta| (meta.id, meta.clone()))
        .collect();
    let (mut base, delta) = match origin {
        Origin::Cached(mut base) => {
            base.documents.resize(manifest.documents.len(), None);
            metas.extend(base.segments.iter().map(|s| (s.id, s.clone())));
            (base, None)
        }
        Origin::New(prior) => {
            if let Some((_, snapshot)) = &prior {
                metas.extend(snapshot.segments.iter().map(|s| (s.id, s.clone())));
            }
            let mut base = Snapshot::default();
            let delta = ctx.index_commit(&manifest, &files, &mut base, prior, &mut metas)?;
            (base, Some(delta))
        }
    };
    let mut replace_history = false;
    let mut layout = base
        .checkpoint
        .as_ref()
        .and_then(|id| layouts.get(id))
        .cloned()
        .unwrap_or_default();
    layout.sync(directory, &state, &base)?;
    // Editing O or revisiting an existing checkpoint must not trigger another
    // round of synchronous maintenance for the same committed state.
    if base.checkpoint.as_deref() != Some(&tree_id)
        && let Some(view) = workspace_view(directory, &manifest, &mut layout, &base)?
    {
        for meta in &view.segments {
            metas.entry(meta.id).or_insert_with(|| meta.clone());
        }
        base = view;
        replace_history = true;
    }

    let (overlay_indexed, reused, summary) =
        ctx.overlay(&mut manifest, &current, &files, &base, metas)?;
    let indexed = delta.as_ref().map_or(0, |d| d.indexed) + overlay_indexed;
    let working_oids = files.working_oids;
    let durable = ctx.durable;
    // Keep O out of the historical mapping, including on a merge.
    manifest.source_state = current;
    if !initial {
        manifest.generation += 1;
    }
    let undo = OverlayUndo::capture(&base, &manifest, &working_oids);
    state.oids = working_oids;
    let encoded_manifest = manifest::encode(&manifest)?;
    manifest.publication = manifest::publication(&encoded_manifest);
    state.manifest = manifest
        .publication
        .context("missing publication identity")?;
    state.active.clone_from(&tree_id);
    state.commits.insert(head, tree_id.clone());
    let mut published = Published {
        state,
        undo: Some(undo),
        layouts,
    };
    if replace_history {
        replace_root(directory, &manifest, &mut published, base, layout)?;
    } else {
        let state = &mut published.state;
        published.layouts.retain(|tree, _| *tree == state.baseline);
        published.layouts.insert(tree_id.clone(), layout);
        if let Some(delta) = delta {
            write_delta(directory, &manifest, state, base, delta)?;
        }
    }
    write(&state_path(directory), &published)?;
    write_manifest_bytes(
        &directory.join(manifest::FILE_NAME),
        &encoded_manifest,
        durable,
    )?;
    collect_garbage_with_state(directory, &manifest, &published)?;
    Ok((manifest, indexed, reused, summary))
}

struct Update<'a> {
    tree_id: &'a str,
    head: &'a str,
    directory: &'a Path,
    budget: MemoryBudget,
    repo: Repository,
    initial: bool,
    durable: bool,
}

struct Delta {
    indexed: usize,
    changes: HashMap<usize, Option<Oid>>,
    inherited: Option<String>,
}
fn write_delta(
    directory: &Path,
    manifest: &Manifest,
    state: &mut State,
    mut base: Snapshot,
    delta: Delta,
) -> Result<()> {
    let Delta {
        changes, inherited, ..
    } = delta;
    let tree_id = state.active.clone();
    let registry = manifest.registry.clone().context("missing registry")?;
    let mut changes: Vec<_> = changes
        .into_keys()
        .map(|id| (id, base.documents[id].take()))
        .filter(|(_, value)| inherited.is_some() || value.is_some())
        .collect();
    changes.sort_unstable_by_key(|(id, _)| *id);
    let introduced: HashSet<_> = changes
        .iter()
        .filter_map(|(_, value)| {
            let doc = &value.as_ref()?.document;
            doc.searchable.then_some(doc.segment_id)
        })
        .collect();
    base.segments.retain(|meta| introduced.contains(&meta.id));
    state.roots.insert(
        tree_id.clone(),
        base.segments
            .iter()
            .flat_map(|s| [s.lookup.clone(), s.postings.clone()])
            .collect(),
    );
    let layer = Layer {
        root: manifest.root.clone(),
        tree: tree_id.clone(),
        parent: inherited,
        registry,
        changes,
        segments: base.segments,
    };
    write(&snapshot_path(directory, state.epoch, &tree_id), &layer)?;

    Ok(())
}

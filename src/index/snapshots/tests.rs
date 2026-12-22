use super::*;

fn cached_index() -> (tempfile::TempDir, PathBuf, DiskIndex) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let directory = temp.path().join("index");
    let repo = Repository::init(&root).unwrap();
    fs::write(root.join("x"), "original needle\n").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(Path::new("x")).unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let signature = git2::Signature::now("Test", "test@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &signature, &signature, "initial", &tree, &[])
        .unwrap();
    super::super::build(&root, Some(&directory), "32".parse().unwrap()).unwrap();
    let loaded = super::super::load(&root, Some(&directory)).unwrap();
    (temp, directory, loaded)
}

#[test]
fn byte_policy_uses_strict_trigger_and_inclusive_oldest_threshold() {
    let mut layout = Layout {
        base: Some(1),
        base_bytes: 1000,
        workspace: vec![(10, 299), (2, 701)],
    };
    assert!(!layout.due());
    layout.workspace[1].1 += 1;
    assert!(layout.due());
    assert!(!layout.promote(), "younger segment must wait");
    layout.workspace = vec![(10, 699)];
    assert!(!layout.due());
    layout.workspace[0].1 += 1;
    assert!(layout.promote());
    assert_eq!(percent(101, REDUCTION), 31);
}

#[test]
fn obsolete_state_starts_a_new_epoch() {
    let (_temp, directory, mut index) = cached_index();
    let mut old = state_for(&directory, &index.manifest).unwrap();
    old.state.version = CACHE_VERSION - 1;

    write(&state_path(&directory), &old).unwrap();
    assert!(state_for(&directory, &index.manifest).is_none());
    fs::write(index.manifest.root.join("x"), "dirty version").unwrap();
    super::super::refresh(&mut index, Some(&directory), "32".parse().unwrap()).unwrap();
    let upgraded = state_for(&directory, &index.manifest).unwrap();

    assert_ne!(upgraded.state.epoch, old.state.epoch);
    assert_eq!(upgraded.state.version, CACHE_VERSION);
}
#[test]
fn overlay_undo_restores_hidden_segment_without_layer_reads() {
    let (_temp, directory, mut index) = cached_index();
    let root = index.manifest.root.clone();
    let original = index.manifest.segments.clone();
    let budget = "32".parse().unwrap();
    let refresh = |index: &mut DiskIndex| {
        super::super::refresh(index, Some(&directory), budget).unwrap();
        assert_eq!(LAYER_READS.get(), 0);
    };
    LAYER_READS.set(0);
    fs::write(root.join("x"), "new content").unwrap();
    fs::write(root.join("y"), "untracked").unwrap();
    refresh(&mut index);
    let published = state_for(&directory, &index.manifest).unwrap();
    let undo = published.undo.unwrap();
    assert_eq!(undo.entries.len(), 2);
    assert_eq!(undo.hidden_segments, original);
    fs::write(root.join("x"), "another edit").unwrap();
    refresh(&mut index);
    fs::remove_file(root.join("x")).unwrap();
    refresh(&mut index);
    fs::remove_file(root.join("y")).unwrap();
    fs::write(root.join("x"), "original needle\n").unwrap();
    refresh(&mut index);
    assert_eq!(index.manifest.segments, original);
    let published = state_for(&directory, &index.manifest).unwrap();
    assert!(published.undo.unwrap().entries.is_empty());
}

#[test]
fn explicit_compaction_invalidates_overlay_undo_until_next_refresh() {
    let (_temp, directory, mut index) = cached_index();
    let root = index.manifest.root.clone();
    let original = index.manifest.segments.clone();
    let budget = "32".parse().unwrap();
    fs::write(root.join("y"), "extra content").unwrap();
    super::super::refresh(&mut index, Some(&directory), budget).unwrap();
    super::super::compact(&root, Some(&directory), false).unwrap();
    let mut compacted = super::super::load(&root, Some(&directory)).unwrap();
    assert_ne!(compacted.manifest.segments, original);
    LAYER_READS.set(0);
    fs::remove_file(root.join("y")).unwrap();
    super::super::refresh(&mut compacted, Some(&directory), budget).unwrap();
    assert_eq!(LAYER_READS.get(), 1);
    assert_eq!(compacted.manifest.segments, original);
    fs::write(root.join("x"), "new overlay").unwrap();
    super::super::refresh(&mut compacted, Some(&directory), budget).unwrap();
    assert_eq!(LAYER_READS.get(), 1);
}

#[test]
fn unchanged_search_keeps_manifest_records_mapped() {
    let (_temp, directory, index) = cached_index();
    let mut query = super::super::load_for_search(&index.manifest.root, Some(&directory)).unwrap();
    assert!(query.manifest.documents.is_empty());
    assert!(query.manifest.source_state.is_empty());
    assert!(matches!(
        super::super::refresh(&mut query, Some(&directory), "32".parse().unwrap()).unwrap(),
        RefreshOutcome::Unchanged
    ));
    assert!(query.mapped.is_some());
    assert!(query.manifest.publication.is_none());
    assert_eq!(query.document_path(0).unwrap(), Path::new("x"));
    fs::write(query.manifest.root.join("z"), "new query content\n").unwrap();
    super::super::refresh(&mut query, Some(&directory), "32".parse().unwrap()).unwrap();
    assert!(query.mapped.is_none());
    assert!(query.manifest.publication.is_some());
    assert_eq!(query.all_document_ids(), vec![0, 1]);
}

#[test]
fn refresh_installs_the_published_view_for_immediate_queries() {
    let (_temp, directory, mut index) = cached_index();
    fs::write(index.manifest.root.join("z"), "distinctive quasar token\n").unwrap();
    super::super::refresh(&mut index, Some(&directory), "32".parse().unwrap()).unwrap();
    assert_eq!(
        index.manifest,
        manifest::read(&directory.join(manifest::FILE_NAME)).unwrap()
    );
    assert_eq!(index.all_document_ids(), vec![0, 1]);
    let gram = ngram::covering_hashes(b"distinctive quasar token", 1)[0];
    assert!(index.postings(gram).unwrap().contains(&1));
}

#[test]
fn publication_mismatch_and_interrupted_publish_disable_cache() {
    let (_temp, directory, index) = cached_index();
    let mut published = state_for(&directory, &index.manifest).unwrap();
    let mut next = index.manifest.clone();
    next.generation += 1;
    next.publication = manifest::publication(&manifest::encode(&next).unwrap());
    assert!(state_for(&directory, &next).is_none());
    // Model state published before the new active manifest.
    published.state.manifest = next.publication.unwrap();
    write(&state_path(&directory), &published).unwrap();
    assert!(state_for(&directory, &index.manifest).is_none());
    assert!(state_for(&directory, &next).is_some());
}

#[test]
fn registry_mismatch_and_same_id_different_segment_metadata_are_rejected() {
    let (_temp, directory, index) = cached_index();
    let state = state_for(&directory, &index.manifest).unwrap().state;
    let tree = &state.active;
    let path = snapshot_path(&directory, state.epoch, tree);
    let mut snapshot: Layer = read(&path).unwrap();
    snapshot.registry.digest[0] ^= 1;
    write(&path, &snapshot).unwrap();
    assert!(snapshot_for(&directory, &state, tree, &index.manifest, &index.segments,).is_none());
    snapshot.registry.digest[0] ^= 1;
    // Matching ID alone must never bypass opening a distinct segment.
    snapshot.segments[0].lookup = "segments/missing.lookup".into();
    write(&path, &snapshot).unwrap();
    assert!(snapshot_for(&directory, &state, tree, &index.manifest, &index.segments,).is_none());
}

#[test]
fn mapped_readers_survive_refresh_and_openers_block_collection() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let directory = temp.path().join("index");
    let repo = Repository::init(&root).unwrap();
    let commit = || {
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("x")).unwrap();
        index.add_path(Path::new("z")).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
        let parents: Vec<_> = parent.iter().collect();
        let signature = git2::Signature::now("Test", "test@example.invalid").unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "version",
            &tree,
            &parents,
        )
        .unwrap();
    };
    fs::write(root.join("z"), "stable file").unwrap();
    fs::write(root.join("x"), "original needle\n").unwrap();
    commit();
    let budget = "32".parse().unwrap();
    super::super::build(&root, Some(&directory), budget).unwrap();
    let original = super::super::load(&root, Some(&directory)).unwrap();
    let old_path = directory.join(&original.manifest.segments[0].lookup);
    LAYER_READS.set(0);
    for version in 0..12 {
        fs::write(root.join("x"), format!("changed version {version}\n")).unwrap();
        commit();
        let mut current = super::super::load(&root, Some(&directory)).unwrap();
        super::super::refresh(&mut current, Some(&directory), budget).unwrap();
    }
    assert_eq!(
        LAYER_READS.get(),
        0,
        "child commits should reuse the active parent"
    );
    assert!(!old_path.exists(), "rolled base must be unlinked");
    let current = super::super::load(&root, Some(&directory)).unwrap();
    let state = state_for(&directory, &current.manifest).unwrap().state;
    let mut tree = state.active;
    for _ in 1..state.roots.len() {
        let layer: Layer = read(&snapshot_path(&directory, state.epoch, &tree)).unwrap();
        assert_eq!(layer.changes.len(), 1);
        tree = layer.parent.unwrap();
    }
    assert_eq!(tree, state.baseline);
    let gram = ngram::covering_hashes(b"original needle", 1)[0];
    assert_eq!(original.postings(gram).unwrap(), vec![0]);
    let reader = reader_lock(&directory).unwrap();
    let writer = File::open(directory.join("read.lock")).unwrap();
    assert!(writer.try_lock().is_err());
    drop(reader);
    writer.try_lock().unwrap();
}

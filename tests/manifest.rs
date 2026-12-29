use std::{fs, path::Path, process::Command};

#[allow(dead_code)]
#[path = "../src/manifest.rs"]
mod format;

fn fixture() -> format::Manifest {
    format::Manifest {
        registry: None,
        publication: None,
        version: 11,
        root: "/repo".into(),
        generation: 8,
        git_repository: true,
        git_head: Some("head".into()),
        git_tree: None,
        source_state: vec![format::FileState {
            path: "目录/source.rs".into(),
            len: 123,
            modified_nanos: u128::MAX,
        }],
        documents: vec![format::Document {
            path: "目录/source.rs".into(),
            len: 123,
            modified_nanos: u128::MAX,
            active: true,
            searchable: false,
            reader: format::ReaderProfile {
                growth: 2,
                late_nul: true,
            },
            segment_id: 7,
        }],
        segments: vec![format::SegmentMeta {
            id: 7,
            lookup: "segments/7.lookup".into(),
            postings: "segments/7.postings".into(),
            ngrams: 42,
        }],
    }
}

#[test]
fn binary_preserves_all_fields_and_rejects_json() {
    let mut value = fixture();
    let bytes = format::encode(&value).unwrap();
    assert_eq!(&bytes[..8], b"CDRGMF03");
    value.publication = format::publication(&bytes);
    assert_eq!(format::decode(&bytes).unwrap(), value);
    assert!(format::decode(&serde_json::to_vec(&value).unwrap()).is_err());
}

#[test]
fn mapped_query_view_preserves_plain_and_git_semantics_without_owned_records() {
    let temp = tempfile::tempdir().unwrap();
    for cached in [false, true] {
        let mut value = fixture();
        value.documents[0].searchable = true;
        let mut inactive = value.documents[0].clone();
        inactive.path = "inactive".into();
        inactive.active = false;
        value.documents.push(inactive);
        if cached {
            value.registry = Some(format::RegistryIdentity {
                epoch: 12,
                count: value.documents.len(),
                digest: [3; 20],
            });
        }
        let path = temp
            .path()
            .join(if cached { "git.bin" } else { "plain.bin" });
        let bytes = format::encode(&value).unwrap();
        fs::write(&path, &bytes).unwrap();
        let (header, view) = format::view::View::open(&path).unwrap();
        assert!(header.documents.is_empty());
        assert!(header.source_state.is_empty());
        assert!(header.publication.is_none());
        assert_eq!(header.segments, value.segments);
        assert_eq!(view.source_len(), 1);
        assert!(view.same_source(&value.source_state).unwrap());
        let mut changed = value.source_state.clone();
        changed[0].modified_nanos -= 1;
        assert!(!view.same_source(&changed).unwrap());
        assert_eq!(view.document_path(0).unwrap(), value.documents[0].path);
        assert_eq!(view.reader_profile(0).unwrap(), value.documents[0].reader);
        assert_eq!(view.long_line_ids, vec![0]);
        assert_eq!(view.active_document_ids(), vec![0]);
        assert!(view.is_live(0, Some(7)).unwrap());
        assert!(!view.is_live(0, Some(8)).unwrap());
        assert!(!view.is_live(1, None).unwrap());
        assert!(view.document_path(2).is_err());
        assert_eq!(view.materialize().unwrap(), format::decode(&bytes).unwrap());
    }
}

#[test]
fn mapped_view_defers_checksum_but_rejects_invalid_layouts() {
    let temp = tempfile::tempdir().unwrap();
    let mut value = fixture();
    value.registry = Some(format::RegistryIdentity {
        epoch: 12,
        count: value.documents.len(),
        digest: [3; 20],
    });
    let mut bytes = format::encode(&value).unwrap();
    bytes[8] ^= 1;
    let path = temp.path().join("bad-checksum.bin");
    fs::write(&path, &bytes).unwrap();
    let (_, view) = format::view::View::open(&path).unwrap();
    assert!(
        view.materialize().is_err(),
        "cache reuse must verify integrity"
    );
    for length in [8, 27, bytes.len() - 1] {
        let truncated = temp.path().join(format!("truncated-{length}.bin"));
        fs::write(&truncated, &bytes[..length]).unwrap();
        assert!(format::view::View::open(&truncated).is_err());
    }
    let needle = "目录/source.rs".as_bytes();
    let document_path = bytes
        .windows(needle.len())
        .rposition(|w| w == needle)
        .unwrap();
    bytes[document_path + needle.len() + 24] = 2; // invalid active flag
    let invalid = temp.path().join("bad-flags.bin");
    fs::write(&invalid, &bytes).unwrap();
    assert!(format::view::View::open(&invalid).is_err());
    let valid = format::encode(&value).unwrap();
    let source_path = valid
        .windows(needle.len())
        .position(|w| w == needle)
        .unwrap();
    for (name, offset) in [
        ("source-count", source_path - 16),
        ("doc-count", document_path - 16),
    ] {
        let mut oversized = valid.clone();
        oversized[offset..offset + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        let path = temp.path().join(format!("{name}.bin"));
        fs::write(&path, oversized).unwrap();
        assert!(format::view::View::open(&path).is_err());
    }
}

#[test]
fn cache_manifest_identity_is_verified_and_not_trusted_from_json() {
    let mut value = fixture();
    value.registry = Some(format::RegistryIdentity {
        epoch: 123,
        count: value.documents.len(),
        digest: [9; 20],
    });
    let bytes = format::encode(&value).unwrap();
    assert_eq!(&bytes[..8], b"CDRGMF03");
    let loaded = format::decode(&bytes).unwrap();
    assert_eq!(loaded.publication, format::publication(&bytes));
    value.publication = loaded.publication;
    assert_eq!(loaded, value);
    for offset in [8, 27, 28, bytes.len() - 1] {
        let mut broken = bytes.clone();
        broken[offset] ^= 1;
        assert!(format::decode(&broken).is_err());
    }
    for length in 0..bytes.len() {
        assert!(format::decode(&bytes[..length]).is_err());
    }
    let json = serde_json::to_vec(&loaded).unwrap();
    assert!(format::decode(&json).is_err());
}

#[test]
fn rejects_truncation_unknown_versions_and_trailing_data() {
    let bytes = format::encode(&fixture()).unwrap();
    for length in 0..bytes.len() {
        assert!(format::decode(&bytes[..length]).is_err());
    }
    let mut changed = bytes.clone();
    changed[7] = b'1';
    assert!(format::decode(&changed).is_err());
    let mut changed = bytes.clone();
    changed.push(0);
    assert!(format::decode(&changed).is_err());
    // First string length follows the header, absent registry and the u32 schema version.
    let mut changed = bytes;
    changed[33..41].copy_from_slice(&u64::MAX.to_le_bytes());
    let checksum = git2::Oid::hash_object(git2::ObjectType::Blob, &changed[28..]).unwrap();
    changed[8..28].copy_from_slice(checksum.as_bytes());
    assert!(format::decode(&changed).is_err());
}

fn run(root: &Path, args: &[&str]) -> std::process::Output {
    let output = Command::new(env!("CARGO_BIN_EXE_coderg"))
        .args(args)
        .arg(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn incompatible_gram_versions_require_rebuild_before_searching() {
    for incompatible in [4, 5, 6, 7, 8, 9, 10, 12] {
        check_version_rebuild(11, incompatible);
    }
}

fn check_version_rebuild(current: u32, incompatible: u32) {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("source.txt"), "equalize quartz\n").unwrap();
    run(root.path(), &["index"]);
    let binary = root.path().join(".coderg-index/manifest.bin");
    let mut old = format::read(&binary).unwrap();
    assert_eq!(old.version, current);
    old.version = incompatible;
    fs::write(&binary, format::encode(&old).unwrap()).unwrap();

    let rejected = Command::new(env!("CARGO_BIN_EXE_coderg"))
        .args(["search", "--no-refresh", "-F", "equalize quartz"])
        .arg(root.path())
        .output()
        .unwrap();
    assert_eq!(rejected.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("rebuild the index"));
    assert_eq!(format::read(&binary).unwrap().version, incompatible);

    let rebuilt = run(root.path(), &["search", "-F", "equalize quartz"]);
    assert_eq!(rebuilt.stdout, b"source.txt:1:equalize quartz\n");
    assert!(String::from_utf8_lossy(&rebuilt.stderr).contains("building index"));
    assert_eq!(format::read(&binary).unwrap().version, current);
    run(
        root.path(),
        &["search", "--no-refresh", "-F", "equalize quartz"],
    );
}

#[test]
fn json_only_index_requires_rebuild() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("source.txt"), "old needle\n").unwrap();
    run(root.path(), &["index"]);
    let binary = root.path().join(".coderg-index/manifest.bin");
    let legacy = binary.with_extension("json");
    let original = format::read(&binary).unwrap();
    fs::write(&legacy, serde_json::to_vec_pretty(&original).unwrap()).unwrap();
    fs::remove_file(&binary).unwrap();

    let rejected = Command::new(env!("CARGO_BIN_EXE_coderg"))
        .args(["search", "--no-refresh", "-F", "old needle"])
        .arg(root.path())
        .output()
        .unwrap();
    assert_eq!(rejected.status.code(), Some(2));
    assert!(!binary.exists());
    let rebuilt = run(root.path(), &["search", "-F", "old needle"]);
    assert_eq!(rebuilt.stdout, b"source.txt:1:old needle\n");
    assert!(format::read(&binary).is_ok());
    let exported = run(root.path(), &["stats", "--json"]);
    assert_eq!(
        serde_json::from_slice::<format::Manifest>(&exported.stdout)
            .unwrap()
            .documents,
        format::read(&binary).unwrap().documents
    );
}

use std::{fs, process::Command};

#[test]
fn indexes_searches_and_refreshes_a_tree() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("alpha.rs"),
        "fn alpha() { println!(\"needle\"); }\n",
    )
    .unwrap();
    fs::write(root.path().join("beta.txt"), "nothing here\n").unwrap();

    let first = coderg(root.path(), &["search", "needle"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&first.stdout),
        "alpha.rs:1:fn alpha() { println!(\"needle\"); }\n"
    );
    assert!(root.path().join(".coderg-index/segments").is_dir());

    fs::write(root.path().join("beta.txt"), "a newly added needle\n").unwrap();
    let refreshed = coderg(root.path(), &["search", "-l", "needle"]);
    assert!(refreshed.status.success());
    assert_eq!(
        String::from_utf8_lossy(&refreshed.stdout),
        "alpha.rs\nbeta.txt\n"
    );
    assert!(String::from_utf8_lossy(&refreshed.stderr).contains("incrementally indexed 1"));

    fs::remove_file(root.path().join("beta.txt")).unwrap();
    let deleted = coderg(root.path(), &["search", "-l", "needle"]);
    assert!(deleted.status.success());
    assert_eq!(String::from_utf8_lossy(&deleted.stdout), "alpha.rs\n");
    assert!(String::from_utf8_lossy(&deleted.stderr).contains("incrementally indexed 1"));

    let insensitive = coderg(root.path(), &["search", "-i", "NEEDLE"]);
    assert!(insensitive.status.success());
    assert!(String::from_utf8_lossy(&insensitive.stdout).contains("alpha.rs:1:"));

    let no_literal = coderg(root.path(), &["search", "n.e+d.e"]);
    assert!(no_literal.status.success());

    let missing = coderg(root.path(), &["search", "does-not-exist"]);
    assert_eq!(missing.status.code(), Some(1));
}

#[test]
fn default_search_matches_real_lines_without_crossing_newlines() {
    let root = tempfile::tempdir().unwrap();
    for (name, text) in [
        ("cross.txt", "async\n\ndef pack\n"),
        ("inline.txt", "async def pack\n"),
        ("blanks.txt", " \n\nx\n"),
        ("empty.txt", ""),
    ] {
        fs::write(root.path().join(name), text).unwrap();
    }
    assert!(coderg(root.path(), &["index"]).status.success());
    for (arguments, mut expected) in [
        (
            vec![r"async\s+def\s+\w+"],
            vec!["inline.txt:1:async def pack"],
        ),
        (
            vec![r"(?s)async.*pack"],
            vec!["inline.txt:1:async def pack"],
        ),
        (
            vec![r"^[ \t]*$"],
            vec!["blanks.txt:1: ", "blanks.txt:2:", "cross.txt:2:"],
        ),
        (vec![r"\Aasync\z"], vec!["cross.txt:1:async"]),
        (
            vec!["-c", "^"],
            vec!["blanks.txt:3", "cross.txt:3", "inline.txt:1"],
        ),
        (
            vec!["-m", "1", r"^[ \t]*$"],
            vec!["blanks.txt:1: ", "cross.txt:2:"],
        ),
    ] {
        let mut command = vec!["search", "--no-refresh"];
        command.extend(arguments);
        let output = coderg(root.path(), &command);
        assert!(output.status.success(), "{command:?}: {output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let mut actual: Vec<_> = stdout.lines().collect();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected, "{command:?}");
    }
}

#[test]
fn file_list_stops_at_one_match_and_respects_zero_limit() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("long.txt");
    let mut bytes = vec![b'x'; 64 * 1024 - 2];
    bytes.extend_from_slice(b"needle\nneedle\n");
    fs::write(path, bytes).unwrap();
    assert!(coderg(root.path(), &["index"]).status.success());
    let search = |limit| {
        coderg(
            root.path(),
            &["search", "--no-refresh", "-Fl", "-m", limit, "needle"],
        )
    };
    let hit = search("2");
    assert!(hit.status.success());
    assert_eq!(hit.stdout, b"long.txt\n");
    let none = search("0");
    assert_eq!(none.status.code(), Some(1));
    assert!(none.stdout.is_empty());
}

#[test]
fn case_insensitive_index_search_agrees_with_regex_matching() {
    let root = tempfile::tempdir().unwrap();
    let documents = [
        ("mixed.txt", "AsyncMock\nCuDa\nfooBAR\na+b[1]\n"),
        ("upper.txt", "ASYNCMOCK\nROCM\nFOOBAR\nA+B[1]\n"),
        ("unicode.txt", "AſyncMocK\nKelvin\nſigma\nΣςσ\n"),
        ("short.txt", "x\nbar\n42\n"),
        ("optional.txt", "foofooBAR\n"),
        ("unrelated.txt", "ordinary unrelated text\n"),
        ("quoted-devices.txt", "\"cuda\"\n'cpu'\n\"rocm'\n"),
        ("unquoted-devices.txt", "cuda\ncpu_count\nrocm_backend\n"),
        ("decorator-torch.txt", "@torch.no_grad()\n"),
        (
            "decorator-pytest.txt",
            "    @pytest.mark.parametrize('x', [1])\n",
        ),
        (
            "decorator-decoys.txt",
            "@torch.123\n@pytest.\nvalue = torch.no_grad()\n",
        ),
        ("long-left.txt", "abcdefghijklmnopqrstuvwxyz_0123456789\n"),
        ("long-right.txt", "zyxwvutsrqponmlkjihgfedcba_9876543210\n"),
        ("long-upper.txt", "ABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789\n"),
        (
            "repeated.txt",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        ),
    ];
    for (name, text) in documents {
        fs::write(root.path().join(name), text).unwrap();
    }
    assert!(coderg(root.path(), &["index"]).status.success());
    let manifest_path = root.path().join(".coderg-index/manifest.bin");
    let original_manifest = fs::read(&manifest_path).unwrap();
    for (pattern, ignore_case, fixed) in [
        ("AsyncMock", true, false),
        ("AsyncMock", false, true),
        ("ASYNCMOCK", false, false),
        ("[Aa]syncMock", false, false),
        ("AsyncMock", true, true),
        (r"\b(cuda|rocm)\b", true, false),
        ("kelvin|sigma|σσσ", true, false),
        ("(?:foo|x)", true, false),
        ("(?:foo)?bar", true, false),
        ("(?:foo)+bar", true, false),
        ("(?i:foo)(?-i:BAR)", false, false),
        ("a+b[1]", true, true),
        (r"\b[0-9]{2}\b", true, false),
        ("AsyncMock", false, false),
        (r#"["'](?:cuda|cpu|rocm)["']"#, false, false),
        (r"^[ \t]*@(?:torch|pytest)\.[A-Za-z_]+", false, false),
        ("abcdefghijklmnopqrstuvwxyz_0123456789", false, true),
        ("abcdefghijklmnopqrstuvwxyz_0123456789", true, true),
        (
            "abcdefghijklmnopqrstuvwxyz_0123456789|zyxwvutsrqponmlkjihgfedcba_9876543210",
            false,
            false,
        ),
        ("abcdefghijklmnopqrstuvwxyz_0123456789|x", false, false),
        ("(?:abcdefghijklmnopqrstuvwxyz_0123456789)?", false, false),
        ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", false, true),
    ] {
        let mut arguments = vec!["search", "-l", "--no-refresh"];
        if ignore_case {
            arguments.push("-i");
        }
        if fixed {
            arguments.push("-F");
        }
        arguments.push(pattern);
        let result = coderg(root.path(), &arguments);
        let regex_pattern = if fixed {
            regex::escape(pattern)
        } else {
            pattern.to_owned()
        };
        let regex = regex::RegexBuilder::new(&regex_pattern)
            .case_insensitive(ignore_case)
            .multi_line(true)
            .build()
            .unwrap();
        let expected: std::collections::BTreeSet<_> = documents
            .iter()
            .filter(|(_, text)| regex.is_match(text))
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(
            result.status.code(),
            Some(if expected.is_empty() { 1 } else { 0 }),
            "{pattern}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let output = String::from_utf8(result.stdout).unwrap();
        let actual: std::collections::BTreeSet<_> = output.lines().collect();
        assert_eq!(actual, expected, "pattern {pattern:?}");
    }
    assert_eq!(fs::read(manifest_path).unwrap(), original_manifest);
}

#[test]
fn subtree_reuses_parent_index_and_filters_before_opening_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let sub = root.join("src");
    fs::create_dir_all(sub.join(".config")).unwrap();
    fs::create_dir(root.join("src-old")).unwrap();
    for file in ["src/.secret", "src/.config/file", "src-old/file"] {
        fs::write(root.join(file), "needle\n").unwrap();
    }
    assert!(coderg(root, &["index"]).status.success());

    // A stale sibling still appears in postings. Opening it would fail the
    // scoped query, even if output were filtered afterwards.
    fs::remove_file(root.join("src-old/file")).unwrap();
    let output = coderg(&sub, &["search", "--no-refresh", "needle"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let output = coderg(
        &sub,
        &["search", "--no-refresh", "--hidden", "-l", "needle"],
    );
    assert_eq!(output.stdout, b".config/file\n.secret\n");
    let output = coderg(&sub.join(".config"), &["search", "--no-refresh", "needle"]);
    assert_eq!(output.stdout, b"file:1:needle\n");

    fs::write(sub.join("visible"), "needle\nneedle\n").unwrap();
    let output = coderg(&sub, &["search", "-c", "needle"]);
    assert_eq!(output.stdout, b"visible:2\n");
    assert!(!sub.join(".coderg-index").exists());
    let output = coderg(root, &["search", "--no-refresh", "-l", "needle"]);
    assert_eq!(output.stdout, b"src/visible\n");
}

#[test]
fn implicit_index_discovery_stops_at_nested_checkouts() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let sub = root.join("nested");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("source"), "needle\n").unwrap();
    assert!(coderg(root, &["index"]).status.success());
    // A newly created checkout must not inherit the outer checkout's snapshot.
    fs::create_dir(sub.join(".git")).unwrap();
    let output = coderg(&sub, &["search", "--no-refresh", "needle"]);
    assert_eq!(output.status.code(), Some(2));

    let output = coderg(
        &sub,
        &[
            "search",
            "--index-dir",
            "../.coderg-index",
            "--no-refresh",
            "needle",
        ],
    );
    assert_eq!(output.stdout, b"source:1:needle\n");
    let unrelated = tempfile::tempdir().unwrap();
    let directory = root.join(".coderg-index");
    let output = coderg(
        unrelated.path(),
        &[
            "search",
            "--index-dir",
            directory.to_str().unwrap(),
            "needle",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(
        coderg(root, &["search", "--no-refresh", "needle"])
            .status
            .success()
    );
}

#[test]
fn refresh_tracks_nested_files_and_changed_ignore_rules() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join(".ignore"), "*.skip\n").unwrap();
    let mut expected = Vec::new();
    for shard in 0..32 {
        let directory = root.path().join(format!("shard-{shard:02}"));
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("source.txt"), "needle\n").unwrap();
        fs::write(directory.join("hidden.skip"), "needle\n").unwrap();
        expected.push(format!("shard-{shard:02}/source.txt"));
    }
    let check = |expected: &[String]| {
        let output = coderg(root.path(), &["search", "--hidden", "-l", "needle"]);
        assert!(output.status.success(), "{:?}", output);
        let mut actual: Vec<_> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        actual.sort_by(|left, right| std::path::Path::new(left).cmp(std::path::Path::new(right)));
        assert_eq!(actual, expected);
        output.stderr
    };
    check(&expected);

    fs::write(root.path().join(".ignore"), "").unwrap();
    fs::remove_file(root.path().join("shard-00/source.txt")).unwrap();
    fs::rename(
        root.path().join("shard-01/source.txt"),
        root.path().join("shard-01/renamed.txt"),
    )
    .unwrap();
    fs::write(root.path().join("shard-02/source.txt"), "haystack\n").unwrap();
    fs::create_dir_all(root.path().join(".hidden/deep")).unwrap();
    fs::write(root.path().join(".hidden/deep/new.txt"), "needle\n").unwrap();
    expected.retain(|path| !path.starts_with("shard-00/") && !path.starts_with("shard-02/"));
    expected[0] = "shard-01/renamed.txt".to_owned();
    expected.push(".hidden/deep/new.txt".to_owned());
    expected.extend((0..32).map(|shard| format!("shard-{shard:02}/hidden.skip")));
    expected.sort_by(|left, right| std::path::Path::new(left).cmp(std::path::Path::new(right)));
    assert!(!check(&expected).is_empty());

    let manifest_path = root.path().join(".coderg-index/manifest.bin");
    let manifest = fs::read(&manifest_path).unwrap();
    assert!(check(&expected).is_empty());
    assert_eq!(fs::read(manifest_path).unwrap(), manifest);
}

fn coderg(root: &std::path::Path, arguments: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coderg"));
    command.args(arguments).arg(root);
    command.output().unwrap()
}

#[cfg(target_os = "macos")]
#[test]
fn large_search_tracks_changes_and_recovers_from_an_invalid_event_cursor() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let checkpoint = root.join(".coderg-index/fsevents.bin");
    for i in 0..20_000 {
        fs::write(root.join(format!("file-{i}")), "").unwrap();
    }
    assert!(coderg(root, &["index"]).status.success());
    assert!(!checkpoint.exists());

    fs::write(root.join("first"), "needle old").unwrap();
    assert!(coderg(root, &["index"]).status.success());
    let original = fs::read(&checkpoint).unwrap();
    fs::write(root.join("first"), "gone").unwrap();
    fs::write(root.join("second"), "needle new").unwrap();
    let search = coderg(root, &["search", "needle"]);
    assert!(search.status.success(), "{:?}", search.stderr);
    assert_eq!(search.stdout, b"second:1:needle new\n");
    let advanced = fs::read(&checkpoint).unwrap();
    assert_ne!(original, advanced);
    let cached = coderg(root, &["search", "--no-refresh", "needle"]);
    assert_eq!(cached.stdout, search.stdout);
    assert_eq!(fs::read(&checkpoint).unwrap(), advanced);

    fs::write(root.join(".ignore"), "second\n").unwrap();
    fs::write(root.join("third"), "needle third").unwrap();
    let changed_rules = coderg(root, &["search", "-l", "needle"]);
    assert_eq!(changed_rules.stdout, b"third\n");
    fs::write(&checkpoint, b"broken").unwrap();
    fs::rename(root.join("third"), root.join("fourth")).unwrap();
    let recovered = coderg(root, &["search", "-c", "needle"]);
    assert_eq!(recovered.stdout, b"fourth:1\n");
    assert_ne!(fs::read(&checkpoint).unwrap(), b"broken");
}

#[test]
fn bom_decoding_and_raw_output_survive_indexing_and_refresh() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("source");
    fs::write(&file, b"\xef\xbb\xbfneedle\xff\r\n").unwrap();
    let first = coderg(root.path(), &["search", "^needle"]);
    assert_eq!(first.stdout, b"source:1:needle\xff\r\n");

    for little_endian in [true, false] {
        // Cross both the decoder buffer and a postings chunk with a literal.
        let text = format!("\u{feff}{}needle🎯\nneedle again", "a".repeat(32766));
        let mut bytes: Vec<u8> = text
            .encode_utf16()
            .flat_map(|unit| {
                if little_endian {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                }
            })
            .collect();
        if !little_endian {
            bytes.extend_from_slice(&[0]); // incomplete trailing code unit
        }
        fs::write(&file, bytes).unwrap();
        let hit = coderg(root.path(), &["search", "-Fl", "needle🎯"]);
        assert_eq!(hit.stdout, b"source\n");
        let count = coderg(root.path(), &["search", "--no-refresh", "-c", "needle"]);
        assert_eq!(count.stdout, b"source:2\n");
        let lines = coderg(root.path(), &["search", "--no-refresh", "^needle"]);
        let suffix = if little_endian { "" } else { "\u{fffd}" };
        assert_eq!(
            lines.stdout,
            format!("source:2:needle again{suffix}\n").as_bytes()
        );
    }
}

#[test]
fn recursive_binary_detection_depends_on_output_mode_and_limit() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("early"), b"hi\0hidden\n").unwrap();
    fs::write(root.path().join("prior"), b"hi\nxx\0hidden\n").unwrap();
    // The first complete line is in the same read as the NUL.
    fs::write(root.path().join("same"), b"hidden\n\0").unwrap();
    let lines = coderg(root.path(), &["search", "hi"]);
    assert_eq!(lines.stdout, b"prior:1:hi\nprior: WARNING: stopped searching binary file after match (found \"\\0\" byte around offset 5)\n");
    assert_eq!(
        coderg(root.path(), &["search", "-l", "hi"]).stdout,
        b"prior\n"
    );
    let count = coderg(root.path(), &["search", "-c", "hi"]);
    assert_eq!(count.status.code(), Some(1));
    assert!(count.stdout.is_empty());
    assert_eq!(
        coderg(root.path(), &["search", "-c", "-m1", "hi"]).stdout,
        b"prior:1\n"
    );
    assert_eq!(
        coderg(root.path(), &["search", "-m1", "hi"]).stdout,
        b"prior:1:hi\n"
    );
    assert_eq!(
        coderg(root.path(), &["search", "hidden"]).status.code(),
        Some(1)
    );
}

#[test]
fn nul_after_initial_buffer_preserves_prior_lines_and_stops_later_matches() {
    let root = tempfile::tempdir().unwrap();
    // The hit ends at the search buffer boundary, after the start of
    // the next overlapping index chunk. A NUL follows in that same chunk.
    let mut data = vec![b'x'; 65536 - 8];
    data.extend_from_slice(b"\nneedle\n");
    data.resize(70_000, b'x');
    data.extend_from_slice(b"\0needle\ntrailing\n");
    fs::write(root.path().join("late"), data).unwrap();
    let result = coderg(root.path(), &["search", "-F", "needle"]);
    assert_eq!(result.stdout, b"late:2:needle\nlate: WARNING: stopped searching binary file after match (found \"\\0\" byte around offset 70000)\n");
    assert_eq!(
        coderg(root.path(), &["search", "-l", "trailing"])
            .status
            .code(),
        Some(1)
    );
}

#[test]
fn only_visible_preceding_long_lines_affect_binary_detection() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    let mut data = b"needle\n".to_vec();
    data.resize(70_000, b'x');
    data.push(0);
    fs::write(sub.join("late"), data).unwrap();
    let long = vec![b'x'; 65_536];
    fs::write(root.join(".hidden"), &long).unwrap();
    fs::write(root.join("z"), &long).unwrap();
    let search = ["search", "-Fl", "needle"];
    assert_eq!(coderg(root, &search).stdout, b"sub/late\n");
    let hidden = coderg(root, &["search", "--hidden", "-Fl", "needle"]);
    assert_eq!(hidden.status.code(), Some(1));
    assert!(hidden.stdout.is_empty());

    // Added last, but visited first in path order even though postings
    // exclude it from the candidates for "needle".
    fs::write(root.join("a"), &long).unwrap();
    assert_eq!(coderg(root, &search).status.code(), Some(1));
    assert_eq!(
        coderg(&sub, &["search", "--no-refresh", "-Fl", "needle"]).stdout,
        b"late\n"
    );
    fs::write(root.join("a"), &long[..65_535]).unwrap();
    assert_eq!(coderg(root, &search).stdout, b"sub/late\n");
}

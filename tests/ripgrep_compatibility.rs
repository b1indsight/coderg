//! Run the frozen searches with tests/ripgrep_compatibility.sh or cargo test --test ripgrep_compatibility.
//! The ignored tests independently compare against local ripgrep.
use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path, PathBuf},
    process::Command,
};

#[path = "fixtures/regex_cases.rs"]
mod regex_cases;

#[derive(Deserialize)]
struct Snapshot {
    revision: String,
    ripgrep: String,
    files: BTreeMap<String, String>,
    results: BTreeMap<String, BTreeMap<String, Recorded>>,
}

#[derive(Deserialize)]
struct Recorded {
    status: i32,
    lines: Vec<String>,
}

/// Preserve single-file scopes by giving coderg a directory with just that file.
/// Return the exact target for the live ripgrep comparison.
fn fixture(scope: &str, root: &Path, snapshot: Option<&Snapshot>) -> Result<PathBuf> {
    let files: Vec<String> = if let Some(snapshot) = snapshot {
        snapshot
            .files
            .keys()
            .filter(|file| Path::new(file).starts_with(scope))
            .cloned()
            .collect()
    } else {
        let output = Command::new("git")
            .args(["ls-files", "-z", "--", scope])
            .output()?;
        ensure!(output.status.success(), "git ls-files failed for {scope}");
        std::str::from_utf8(&output.stdout)?
            .split_terminator('\0')
            .map(str::to_owned)
            .collect()
    };
    ensure!(!files.is_empty(), "missing tracked scope {scope}");
    let mut rg_target = PathBuf::from(".");
    for file in files {
        let path = Path::new(&file);
        ensure!(
            path.components().all(|c| matches!(c, Component::Normal(_))),
            "invalid fixture path {file}"
        );
        let relative = if file == scope {
            rg_target = path.file_name().context("missing filename")?.into();
            rg_target.as_path()
        } else {
            path.strip_prefix(scope)?
        };
        let target = root.join(relative);
        fs::create_dir_all(target.parent().unwrap())?;
        if let Some(snapshot) = snapshot {
            fs::write(target, &snapshot.files[&file])?;
        } else {
            fs::copy(file, target)?;
        }
    }
    Ok(rg_target)
}

#[derive(Debug, PartialEq)]
struct Matches {
    status: i32,
    lines: Vec<Vec<u8>>,
}

impl Matches {
    fn new(status: i32, mut lines: Vec<Vec<u8>>) -> Self {
        lines.sort_unstable();
        Self { status, lines }
    }
}

fn search(command: &mut Command, root: &Path, pattern: &str, target: &Path) -> Result<Matches> {
    let output = command
        .current_dir(root)
        .args(["--", pattern])
        .arg(target)
        .output()?;
    let Some(status @ (0 | 1)) = output.status.code() else {
        anyhow::bail!(
            "{:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let lines = output
        .stdout
        .split_inclusive(|&b| b == b'\n')
        .map(|line| line.strip_prefix(b"./").unwrap_or(line).to_vec())
        .collect();
    Ok(Matches::new(status, lines))
}

/// Walk sorted outputs in tandem so duplicate records count towards the diff.
fn sample_difference(left: &Matches, right: &Matches) -> Vec<String> {
    let mut other = right.lines.iter().peekable();
    left.lines
        .iter()
        .filter(|line| {
            while other.next_if(|candidate| candidate < line).is_some() {}
            other.next_if_eq(line).is_none()
        })
        .take(3)
        .map(|line| String::from_utf8_lossy(line).into_owned())
        .collect()
}

fn coderg(index: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coderg"));
    command.args(["search", "--index-dir"]).arg(index);
    command
}

fn ripgrep() -> Command {
    let mut command = Command::new("rg");
    command.args(["--no-config", "--color=never", "--no-heading", "-nH"]);
    command
}

#[test]
fn matches_frozen_regex_corner_cases() -> Result<()> {
    check_corner_cases(false)
}

#[test]
#[ignore = "requires ripgrep"]
fn matches_live_regex_corner_cases() -> Result<()> {
    check_corner_cases(true)
}

fn check_corner_cases(live: bool) -> Result<()> {
    use regex_cases::{Case, EVENTS};

    let temp = tempfile::tempdir()?;
    let root = temp.path().join("tree");
    fs::create_dir(&root)?;
    for (name, contents) in regex_cases::FILES {
        fs::write(root.join(name), contents)?;
    }
    let output_modes = [
        Case {
            pattern: EVENTS,
            flags: &["-c"],
            expected: &["events.log:3\n"],
        },
        Case {
            pattern: EVENTS,
            flags: &["-m", "1"],
            expected: &["events.log:2:Fatal\n"],
        },
        Case {
            pattern: EVENTS,
            flags: &["-l"],
            expected: &["events.log\n"],
        },
    ];
    for case in regex_cases::CASES.iter().chain(&output_modes) {
        let expected = if live {
            search(
                ripgrep().args(case.flags),
                &root,
                case.pattern,
                Path::new("."),
            )?
        } else {
            Matches::new(
                i32::from(case.expected.is_empty()),
                case.expected
                    .iter()
                    .map(|line| line.as_bytes().to_vec())
                    .collect(),
            )
        };
        let actual = search(
            coderg(&temp.path().join("index")).args(case.flags),
            &root,
            case.pattern,
            Path::new("."),
        )?;
        assert_eq!(actual, expected, "{:?} {:?}", case.flags, case.pattern);
    }
    Ok(())
}

#[test]
fn matches_frozen_ripgrep_results() -> Result<()> {
    let bytes = include_bytes!("fixtures/ripgrep_compatibility_baseline.json.gz");
    let snapshot: Snapshot = serde_json::from_reader(GzDecoder::new(&bytes[..]))?;
    println!("Frozen {} on {}", snapshot.ripgrep, snapshot.revision);
    replay(Some(snapshot))
}

#[test]
#[ignore = "requires ripgrep and a Git checkout"]
fn matches_live_ripgrep_results() -> Result<()> {
    let version = Command::new("rg")
        .arg("--version")
        .output()
        .context("ripgrep required")?;
    ensure!(version.status.success(), "rg --version failed");
    println!(
        "{}",
        std::str::from_utf8(&version.stdout)?
            .lines()
            .next()
            .context("missing rg version")?
    );
    replay(None)
}

fn replay(mut snapshot: Option<Snapshot>) -> Result<()> {
    let cases: BTreeMap<String, Vec<String>> =
        serde_json::from_str(include_str!("fixtures/ripgrep_compatibility.json"))?;
    let mut failures = 0;
    let mut total_hits = 0;
    let mut total_empty = 0;
    for (scope, patterns) in cases {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("tree");
        let rg_target = fixture(&scope, &root, snapshot.as_ref())?;
        let mut hits = 0;
        let mut empty = 0;
        for pattern in &patterns {
            let expected = if let Some(snapshot) = &mut snapshot {
                let record = snapshot
                    .results
                    .get_mut(&scope)
                    .and_then(|group| group.remove(pattern))
                    .with_context(|| format!("missing frozen result for {scope} {pattern:?}"))?;
                Ok(Matches::new(
                    record.status,
                    record.lines.into_iter().map(String::into_bytes).collect(),
                ))
            } else {
                search(&mut ripgrep(), &root, pattern, &rg_target)
            };
            let actual = search(
                &mut coderg(&temp.path().join("index")),
                &root,
                pattern,
                Path::new("."),
            );
            match (expected, actual) {
                (Ok(a), Ok(b)) if a == b => {
                    if a.status == 0 {
                        hits += 1
                    } else {
                        empty += 1
                    }
                }
                (Ok(a), Ok(b)) => eprintln!(
                    "{scope} {pattern:?}: rg={}, coderg={}, missing={:?}, extra={:?}",
                    a.status,
                    b.status,
                    sample_difference(&a, &b),
                    sample_difference(&b, &a)
                ),
                (a, b) => eprintln!(
                    "{scope} {pattern:?}: rg={:?}, coderg={:?}",
                    a.err(),
                    b.err()
                ),
            }
        }
        let failed = patterns.len() - hits - empty;
        println!("{scope}: {hits} hits, {empty} no hits, {failed} failed");
        failures += failed;
        total_hits += hits;
        total_empty += empty;
    }
    if let Some(snapshot) = snapshot {
        ensure!(
            snapshot.results.values().all(BTreeMap::is_empty),
            "unreplayed frozen queries"
        );
    }
    let compared = total_hits + total_empty + failures;
    println!("{compared} cases, {total_hits} hits, {total_empty} no hits, {failures} failures");
    ensure!(
        compared > 0 && failures == 0,
        "empty suite or replay failures"
    );
    Ok(())
}

#[test]
#[ignore = "requires ripgrep"]
fn matches_live_ripgrep_on_mixed_encodings_and_binary_prefixes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("tree");
    let index = temp.path().join("index");
    fs::create_dir(&root)?;
    let text = "\u{feff}needle\r\n\n🎯 needle";
    let units = text.encode_utf16();
    fs::write(
        root.join("le"),
        units.clone().flat_map(u16::to_le_bytes).collect::<Vec<_>>(),
    )?;
    fs::write(
        root.join("be"),
        units.flat_map(u16::to_be_bytes).collect::<Vec<_>>(),
    )?;
    fs::write(root.join("raw"), b"\xef\xbb\xbfneedle\xff\n")?;
    fs::write(root.join("early"), b"\n\x12\x04\0needle")?;
    fs::write(root.join("same-fill"), b"needle\n\0")?;
    let mut late = b"needle\n".to_vec();
    late.resize(70_000, b'x');
    late.extend_from_slice(b"\0needle");
    fs::write(root.join("late"), late)?;

    for pattern in ["needle", "^needle", "^$", "🎯"] {
        for flags in [&[][..], &["-l"], &["-c"], &["-m1"], &["-m1", "-c"]] {
            let target = Path::new(".");
            let expected = search(ripgrep().args(flags), &root, pattern, target)?;
            let actual = search(coderg(&index).args(flags), &root, pattern, target)?;
            assert_eq!(actual, expected, "{pattern} {flags:?}");
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires ripgrep"]
fn matches_sorted_ripgrep_after_long_lines_and_early_stops() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("tree");
    let index = temp.path().join("index");
    fs::create_dir(&root)?;
    let mut late = b"needle\n".to_vec();
    late.resize(70_000, b'x');
    late.push(0);
    fs::write(root.join("b"), late)?;
    for (start, len) in [("", 65_535), ("", 65_536), ("needle\n", 100_000)] {
        fs::write(root.join("a"), format!("{start}{}\n", "x".repeat(len)))?;
        for flags in [&[][..], &["-l"], &["-c"], &["-m1"], &["-m1", "-c"]] {
            let target = Path::new(".");
            let expected = search(
                ripgrep().arg("--sort=path").args(flags),
                &root,
                "needle",
                target,
            )?;
            let actual = search(coderg(&index).args(flags), &root, "needle", target)?;
            assert_eq!(actual, expected, "{start:?} {len} {flags:?}");
        }
    }
    Ok(())
}

//! Replay the reviewed searches with cargo test --test agent_history -- --ignored --nocapture.
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, fs, path::Path, process::Command};

/// Copy only tracked sources in the requested scope. For a single-file search
/// the isolated directory gives coderg exactly one searchable file.
fn fixture(scope: &str, root: &Path) -> Result<()> {
    let files = Command::new("git")
        .args(["ls-files", "-z", "--", scope])
        .output()?;
    ensure!(
        files.status.success() && !files.stdout.is_empty(),
        "missing tracked scope {scope}"
    );
    for file in std::str::from_utf8(&files.stdout)?.split_terminator('\0') {
        let relative = if file == scope {
            Path::new(file).file_name().unwrap().as_ref()
        } else {
            Path::new(file).strip_prefix(scope)?
        };
        let target = root.join(relative);
        fs::create_dir_all(target.parent().unwrap())?;
        fs::copy(file, target)?;
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
struct Matches {
    status: i32,
    lines: Vec<Vec<u8>>,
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
    let mut lines: Vec<_> = output
        .stdout
        .split_inclusive(|&b| b == b'\n')
        .map(|line| line.strip_prefix(b"./").unwrap_or(line).to_vec())
        .collect();
    lines.sort_unstable();
    Ok(Matches { status, lines })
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

#[test]
#[ignore = "requires ripgrep and a Git checkout"]
fn replay_agent_searches() -> Result<()> {
    let cases: BTreeMap<String, Vec<String>> =
        serde_json::from_str(include_str!("fixtures/agent_history.json"))?;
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
    let mut failures = 0;
    let mut total_hits = 0;
    let mut total_empty = 0;
    for (scope, patterns) in cases {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("tree");
        fixture(&scope, &root)?;
        let path = Path::new(&scope);
        let rg_target = if path.is_file() {
            Path::new(path.file_name().unwrap())
        } else {
            Path::new(".")
        };
        let mut hits = 0;
        let mut empty = 0;
        for pattern in &patterns {
            let expected = search(
                Command::new("rg").args([
                    "--no-config",
                    "--hidden",
                    "--color=never",
                    "--no-heading",
                    "-nH",
                ]),
                &root,
                pattern,
                rg_target,
            );
            let actual = search(
                Command::new(env!("CARGO_BIN_EXE_coderg"))
                    .args(["search", "--index-dir"])
                    .arg(temp.path().join("index")),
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
    let compared = total_hits + total_empty + failures;
    println!("{compared} cases, {total_hits} hits, {total_empty} no hits, {failures} failures");
    ensure!(
        compared > 0 && failures == 0,
        "empty suite or replay failures"
    );
    Ok(())
}

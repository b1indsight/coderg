use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read, Write},
    path::Path,
};

use aho_corasick::{AhoCorasick, MatchKind};
use anyhow::{Context, Result};
use memchr::memmem::Finder;
use rayon::prelude::*;
use regex::bytes::{Regex, RegexBuilder};

use crate::{build::MemoryBudget, index, input, ngram, query};

pub struct Options {
    pub hidden: bool,
    pub ignore_case: bool,
    pub fixed_strings: bool,
    pub files_with_matches: bool,
    pub count: bool,
    pub max_count: Option<usize>,
    pub no_refresh: bool,
}

struct Matcher<'a> {
    scope: &'a Path,
    regex: Regex,
    finder: Option<LineFinder<'a>>,
}

enum LineFinder<'a> {
    Single(Finder<'a>),
    Multiple(AhoCorasick),
}

impl<'a> Matcher<'a> {
    fn new(regex: Regex, literals: Option<&'a [Vec<u8>]>, scope: &'a Path) -> Self {
        let finder = match literals {
            None | Some([]) => None,
            Some([single]) => Some(LineFinder::Single(Finder::new(single))),
            // This filter is optional. If the complete automaton can't be
            // built, verify all lines instead of searching a partial set.
            Some(group) => AhoCorasick::builder()
                .match_kind(MatchKind::LeftmostFirst)
                .build(group)
                .ok()
                .map(LineFinder::Multiple),
        };
        Self {
            regex,
            finder,
            scope,
        }
    }
}

struct FileResult {
    id: u32,
    // Late NULs depend on the final set of paths after reconciliation.
    hit: Option<Hit>,
}

struct Hit {
    buffer_len: usize,
    output: Vec<u8>,
    matches: usize,
}

pub fn run(
    path: &Path,
    requested_index_dir: Option<&Path>,
    pattern: &str,
    options: &Options,
    budget: MemoryBudget,
) -> Result<bool> {
    #[cfg(target_os = "macos")]
    let search_start = std::time::Instant::now();
    let regex_pattern = if options.fixed_strings {
        regex::escape(pattern)
    } else {
        pattern.to_owned()
    };
    let regex = RegexBuilder::new(&regex_pattern)
        .case_insensitive(options.ignore_case)
        .multi_line(true)
        .build()
        .with_context(|| format!("invalid regular expression {pattern:?}"))?;

    let scope = index::resolve_root(path)?;
    anyhow::ensure!(scope.is_dir(), "search path must be a directory");
    let directory = requested_index_dir.map(|dir| index::resolve_index_dir(&scope, Some(dir)));
    let requested_index_dir = directory.as_deref();
    let mut disk_index =
        index::open_for_scope(&scope, requested_index_dir, options.no_refresh, budget)?;
    let root = disk_index.manifest.root.clone();
    let prefix = scope.strip_prefix(&root)?;
    let (strategies, literals) = if options.fixed_strings && !options.ignore_case {
        query::fixed_plan(pattern.as_bytes())
    } else {
        query::search_plan(&regex_pattern, options.ignore_case)?
    };
    let matcher = Matcher::new(regex, literals.as_deref(), prefix);
    let search = |index: &index::DiskIndex| {
        let ids = choose_candidates(index, &strategies)?;
        match_candidates(index, &ids, &matcher, options)
    };
    if !options.no_refresh {
        #[cfg(target_os = "macos")]
        let replay = index::events::Replay::begin(&disk_index, requested_index_dir, search_start);
        // A speculative read can race a deletion. Retry after a full refresh
        // on any read or replay failure, before printing any results.
        #[cfg(target_os = "macos")]
        let speculative = if let Some(worker) = &replay
            && let Some((Ok(hits), paths)) = worker.overlap(&disk_index, || search(&disk_index))
        {
            reconcile(
                &mut disk_index,
                &worker.directory,
                budget,
                hits,
                &paths,
                &matcher,
                options,
            )?
        } else {
            None
        };
        #[cfg(not(target_os = "macos"))]
        let speculative = None;
        if speculative.is_none() {
            let outcome = index::refresh(&mut disk_index, requested_index_dir, budget)?;
            install_refresh(&mut disk_index, &root, requested_index_dir, outcome)?;
        }
        #[cfg(target_os = "macos")]
        if let Some(replay) = replay {
            replay.remember(&disk_index);
        }
        if let Some(results) = speculative {
            return print_results(&disk_index, results, options, &matcher);
        }
    }
    print_results(&disk_index, search(&disk_index)?, options, &matcher)
}

fn install_refresh(
    disk_index: &mut index::DiskIndex,
    path: &Path,
    requested_index_dir: Option<&Path>,
    outcome: index::RefreshOutcome,
) -> Result<()> {
    match outcome {
        index::RefreshOutcome::Unchanged => {}
        index::RefreshOutcome::Rebuilt => {
            eprintln!("coderg: rebuilt index after incremental segments reached 8 MiB");
            *disk_index = index::load_for_search(path, requested_index_dir)?;
        }
        index::RefreshOutcome::CommitAdvanced { loaded } => {
            eprintln!("coderg: advanced index to the current Git tree");
            if !loaded {
                *disk_index = index::load_for_search(path, requested_index_dir)?;
            }
        }
        index::RefreshOutcome::Incremental {
            changed,
            compaction,
        } => {
            if changed > 0 {
                eprintln!("coderg: incrementally indexed {changed} changed files");
            }
            if !compaction.inputs.is_empty() {
                eprintln!(
                    "coderg: compacted {} {} segments ({} input bytes, {} output bytes)",
                    compaction.inputs.len(),
                    if compaction.full {
                        "base + middle"
                    } else {
                        "middle"
                    },
                    compaction.input_bytes,
                    compaction.output_bytes
                );
            }
            *disk_index = index::load_for_search(path, requested_index_dir)?;
        }
        index::RefreshOutcome::Snapshot {
            changed,
            indexed,
            reused,
            compaction,
        } => {
            eprintln!(
                "coderg: incrementally indexed {changed} changed files (snapshot: {indexed} extracted, {reused} reused)"
            );
            if !compaction.inputs.is_empty() {
                eprintln!(
                    "coderg: compacted {} snapshot overlay segments",
                    compaction.inputs.len()
                );
            }
            // Snapshot refresh installs the verified manifest and mmaps
            // before releasing its writer lock.
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn reconcile(
    index: &mut index::DiskIndex,
    directory: &Path,
    budget: MemoryBudget,
    mut results: Vec<FileResult>,
    paths: &std::collections::HashSet<std::path::PathBuf>,
    matcher: &Matcher<'_>,
    options: &Options,
) -> Result<Option<Vec<FileResult>>> {
    let root = index.manifest.root.clone();
    let mut kept = std::collections::HashMap::new();
    if !paths.is_empty() {
        for result in results.drain(..) {
            let path = index.document_path(result.id)?;
            if !paths.contains(path) {
                kept.insert(path.to_owned(), result);
            }
        }
    }
    let Some(outcome) = index::events::refresh_paths(index, directory, paths, budget)? else {
        return Ok(None);
    };
    install_refresh(index, &root, Some(directory), outcome)?;
    if paths.is_empty() {
        return Ok(Some(results));
    }

    // Compaction and rebuilds can reassign IDs. Reconcile by path and use
    // only the final manifest's live, searchable files for the second pass.
    let mut extra = Vec::new();
    let mut merged = Vec::new();
    for id in index.all_document_ids() {
        let path = index.document_path(id)?;
        if paths.contains(path) {
            extra.push(id);
        } else if let Some(mut result) = kept.remove(path) {
            result.id = id;
            merged.push(result);
        }
    }
    merged.extend(match_candidates(index, &extra, matcher, options)?);
    Ok(Some(merged))
}

fn visible<'a>(path: &'a Path, scope: &Path, hidden: bool) -> Option<&'a Path> {
    let relative = path.strip_prefix(scope).ok()?;
    if !hidden
        && relative
            .components()
            .any(|part| part.as_os_str().as_encoded_bytes().starts_with(b"."))
    {
        return None;
    }
    Some(relative)
}

fn match_path(
    full_path: &Path,
    relative: &Path,
    regex: &Regex,
    finder: Option<&LineFinder<'_>>,
    options: &Options,
    buffer: &mut Vec<u8>,
) -> Result<Option<Hit>> {
    let read_error = || format!("cannot read {}", full_path.display());
    let file = fs::File::open(full_path).with_context(read_error)?;
    let (output, matches) =
        match_reader(regex, finder, file, relative, options, buffer).with_context(read_error)?;
    Ok((matches > 0).then_some(Hit {
        output,
        matches,
        buffer_len: buffer.len(),
    }))
}

fn match_candidates(
    disk_index: &index::DiskIndex,
    candidates: &[u32],
    matcher: &Matcher<'_>,
    options: &Options,
) -> Result<Vec<FileResult>> {
    let root = &disk_index.manifest.root;
    let results: Vec<Option<FileResult>> = candidates
        .par_iter()
        .map_init(
            || (matcher.regex.clone(), Vec::new()),
            |(regex, buffer), &id| -> Result<_> {
                let path = disk_index.document_path(id)?;
                let Some(relative) = visible(path, matcher.scope, options.hidden) else {
                    return Ok(None);
                };
                if disk_index.reader_profile(id)?.late_nul {
                    return Ok(Some(FileResult { id, hit: None }));
                }
                buffer.truncate(input::INITIAL);
                let hit = match_path(
                    &root.join(path),
                    relative,
                    regex,
                    matcher.finder.as_ref(),
                    options,
                    buffer,
                )?;
                Ok(hit.map(|hit| FileResult { id, hit: Some(hit) }))
            },
        )
        .collect::<Result<_>>()?;
    Ok(results.into_iter().flatten().collect())
}

// rg --sort path reuses one growing buffer. Even a file ruled out by
// postings can enlarge it. Replay just those growth events and the reads
// whose NUL-containing fill depends on the inherited size.
fn resolve_binary(
    index: &index::DiskIndex,
    results: &mut [FileResult],
    options: &Options,
    matcher: &Matcher<'_>,
) -> Result<()> {
    if results.iter().all(|r| r.hit.is_some()) {
        return Ok(());
    }
    enum Event<'a> {
        Grow(usize),
        Read(&'a mut Option<Hit>),
    }
    let mut events = BTreeMap::new();
    for &id in index.long_line_ids().iter() {
        let path = index.document_path(id)?;
        if visible(path, matcher.scope, options.hidden).is_some() {
            let size = input::capacity(index.reader_profile(id)?.growth);
            events.insert(path, Event::Grow(size));
        }
    }
    for result in results {
        if let Some(hit) = &result.hit {
            // -l and -m may stop before reaching an oversized line.
            if (options.files_with_matches || options.max_count.is_some())
                && index.reader_profile(result.id)?.growth != 0
            {
                events.insert(index.document_path(result.id)?, Event::Grow(hit.buffer_len));
            }
        } else {
            events.insert(
                index.document_path(result.id)?,
                Event::Read(&mut result.hit),
            );
        }
    }
    let mut capacity = input::INITIAL;
    let mut buffer = Vec::new();
    for (path, event) in events {
        match event {
            Event::Grow(size) => capacity = capacity.max(size),
            Event::Read(hit) => {
                let full = index.manifest.root.join(path);
                // A decoded file fits in twice its on-disk size, including
                // UTF-16 expansion. Avoid allocating a previous huge line
                // again for a small file.
                let bound = (fs::metadata(&full)?.len() as usize)
                    .saturating_mul(2)
                    .saturating_add(4);
                buffer.resize(capacity.min(bound), 0);
                *hit = match_path(
                    &full,
                    path.strip_prefix(matcher.scope)?,
                    &matcher.regex,
                    matcher.finder.as_ref(),
                    options,
                    &mut buffer,
                )?;
                capacity = capacity.max(buffer.len());
            }
        }
    }
    Ok(())
}

fn print_results(
    disk_index: &index::DiskIndex,
    mut results: Vec<FileResult>,
    options: &Options,
    matcher: &Matcher<'_>,
) -> Result<bool> {
    resolve_binary(disk_index, &mut results, options, matcher)?;
    results.sort_by_key(|result| result.id);
    let mut stdout = io::stdout().lock();
    let mut found = false;
    for result in results {
        let Some(hit) = result.hit else { continue };
        found = true;
        let path = disk_index
            .document_path(result.id)?
            .strip_prefix(matcher.scope)?;
        if options.files_with_matches {
            writeln!(stdout, "{}", path.display())?;
        } else if options.count {
            writeln!(stdout, "{}:{}", path.display(), hit.matches)?;
        } else {
            stdout.write_all(&hit.output)?;
        }
    }
    Ok(found)
}

// Only flatten complete conjunctions. Leave alternatives and plans that need
// budget allocation to the branch-aware executor.
fn required_keys(strategies: &[query::GramGroup]) -> Option<Vec<ngram::GramHash>> {
    let mut seen = ngram::GramHashSet::default();
    let mut keys = Vec::new();
    for group in strategies {
        let [branch] = group.as_slice() else {
            return None;
        };
        for &key in branch {
            if seen.insert(key) {
                if keys.len() == query::MAX_INDEX_LOOKUPS {
                    return None;
                }
                keys.push(key);
            }
        }
    }
    (!keys.is_empty()).then_some(keys)
}

fn choose_candidates(
    index: &index::DiskIndex,
    strategies: &[query::GramGroup],
) -> Result<Vec<u32>> {
    if let Some(keys) = required_keys(strategies) {
        return index.postings_all(&keys);
    }
    Ok(
        match intersect_postings(strategies, |hash| index.postings(hash))? {
            Some(candidates) => candidates.into_iter().collect(),
            None => index.all_document_ids(),
        },
    )
}

fn intersect_postings(
    strategies: &[query::GramGroup],
    mut load_postings: impl FnMut(ngram::GramHash) -> Result<Vec<u32>>,
) -> Result<Option<BTreeSet<u32>>> {
    let mut cache = ngram::GramHashMap::default();
    let mut candidates: Option<BTreeSet<u32>> = None;
    let mut seeded = Vec::new();
    // Give every group one complete OR of branch anchors before spending the
    // shared budget on refinement. An unvisited OR branch cannot be discarded.
    for alternatives in strategies {
        if alternatives.is_empty() || alternatives.iter().any(Vec::is_empty) {
            continue;
        }
        let new_hashes: BTreeSet<_> = alternatives
            .iter()
            .map(|branch| branch[0])
            .filter(|hash| !cache.contains_key(hash))
            .collect();
        if cache.len() + new_hashes.len() > query::MAX_INDEX_LOOKUPS {
            // A partial union could exclude an unvisited case variant or regex
            // branch. Keep earlier complete filters and skip this whole one.
            continue;
        }
        for hash in new_hashes {
            cache.insert(hash, load_postings(hash)?);
        }
        let union: BTreeSet<_> = alternatives
            .iter()
            .flat_map(|branch| cache[&branch[0]].iter().copied())
            .collect();
        if let Some(current) = &mut candidates {
            current.retain(|id| union.contains(id));
        } else {
            candidates = Some(union);
        }
        if candidates.as_ref().is_some_and(BTreeSet::is_empty) {
            return Ok(candidates);
        }
        seeded.push(alternatives);
    }
    let Some(mut candidates) = candidates else {
        return Ok(None);
    };
    for alternatives in seeded {
        if alternatives.iter().all(|branch| branch.len() == 1) {
            continue;
        }
        let mut branches: Vec<_> = alternatives.iter().collect();
        // Reuse free cached filters first, then prefer branches needing fewer
        // new lookups. Posting lengths break ties using observed file counts.
        branches.sort_by_key(|branch| {
            (
                branch
                    .iter()
                    .filter(|hash| !cache.contains_key(hash))
                    .count(),
                cache[&branch[0]].len(),
            )
        });
        let mut accepted = BTreeSet::new();
        for branch in branches {
            let mut remaining: Vec<_> = cache[&branch[0]]
                .iter()
                .copied()
                .filter(|id| candidates.contains(id) && !accepted.contains(id))
                .collect();
            if remaining.is_empty() {
                continue;
            }
            let (mut cached, unread): (Vec<_>, Vec<_>) = branch[1..]
                .iter()
                .copied()
                .partition(|hash| cache.contains_key(hash));
            cached.sort_by_key(|hash| cache[hash].len());
            for hash in cached.into_iter().chain(unread) {
                if !cache.contains_key(&hash) {
                    if cache.len() == query::MAX_INDEX_LOOKUPS {
                        // Dropping a conjunction term only broadens this
                        // branch. All alternatives still contribute to the OR.
                        continue;
                    }
                    cache.insert(hash, load_postings(hash)?);
                }
                let posting = &cache[&hash];
                remaining.retain(|id| posting.binary_search(id).is_ok());
                if remaining.is_empty() {
                    break;
                }
            }
            accepted.extend(remaining);
            // Other branches cannot add anything outside the current global
            // candidate set, so no more refinement can change this group.
            if accepted.len() == candidates.len() {
                break;
            }
        }
        candidates = accepted;
        if candidates.is_empty() {
            break;
        }
    }
    Ok(Some(candidates))
}

// Skip only complete lines before the first literal. Without a hit the final
// partial line may still contain a literal spanning two reader buffers.
fn skip_lines(finder: &LineFinder<'_>, bytes: &[u8]) -> usize {
    let end = match finder {
        LineFinder::Single(single) => single.find(bytes),
        // All alternatives are LF-free. The leftmost hit identifies the
        // earliest candidate line even when alternatives overlap.
        LineFinder::Multiple(multi) => multi.find(bytes).map(|m| m.start()),
    }
    .unwrap_or(bytes.len());
    memchr::memrchr(b'\n', &bytes[..end]).map_or(0, |i| i + 1)
}

// Stop probing dense inputs after four consecutive short skips.
fn probe(finder: &mut Option<&LineFinder<'_>>, bytes: &[u8], dense: &mut usize) -> usize {
    let Some(search) = finder else { return 0 };
    let skipped = skip_lines(search, bytes);
    if skipped < 64 {
        *dense += 1;
        if *dense == 4 {
            *finder = None;
        }
    } else {
        *dense = 0;
    }
    skipped
}

fn match_reader(
    regex: &Regex,
    mut finder: Option<&LineFinder<'_>>,
    reader: impl Read,
    path: &Path,
    options: &Options,
    buffer: &mut Vec<u8>,
) -> io::Result<(Vec<u8>, usize)> {
    let mut output = Vec::new();
    let mut matches = 0;
    let limit = options.max_count.unwrap_or(usize::MAX);
    if limit == 0 {
        return Ok((output, 0));
    }
    let print_lines = !options.count && !options.files_with_matches;
    let mut line_number = 0;
    let mut dense = 0;
    let binary = crate::input::visit_lines(reader, buffer, |mut bytes| {
        while !bytes.is_empty() {
            if finder.is_some() {
                let skipped = probe(&mut finder, bytes, &mut dense);
                if print_lines {
                    line_number += memchr::memchr_iter(b'\n', &bytes[..skipped]).count();
                }
                bytes = &bytes[skipped..];
                if bytes.is_empty() {
                    break;
                }
            }
            // Strip only LF, preserving CR and non-UTF-8 bytes.
            let end = memchr::memchr(b'\n', bytes).unwrap_or(bytes.len());
            let line = &bytes[..end];
            bytes = &bytes[(end + 1).min(bytes.len())..];
            line_number += 1;
            if !regex.is_match(line) {
                continue;
            }
            matches += 1;
            if print_lines {
                write!(output, "{}:{line_number}:", path.display()).unwrap();
                output.extend_from_slice(line);
                output.push(b'\n');
            }
            if options.files_with_matches || matches == limit {
                return false;
            }
        }
        true
    })?;
    if let Some(offset) = binary {
        if options.count {
            matches = 0;
        } else if matches > 0 {
            writeln!(
                output,
                r#"{}: WARNING: stopped searching binary file after match (found "\0" byte around offset {offset})"#,
                path.display()
            )?;
        }
    }
    Ok((output, matches))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    fn match_file(
        regex: &Regex,
        finder: Option<&LineFinder<'_>>,
        bytes: &[u8],
        path: &Path,
        options: &Options,
    ) -> (Vec<u8>, usize) {
        match_reader(regex, finder, bytes, path, options, &mut Vec::new()).unwrap()
    }

    fn has_matching_line(
        regex: &Regex,
        finder: Option<&LineFinder<'_>>,
        reader: impl Read,
        buffer: &mut Vec<u8>,
    ) -> io::Result<bool> {
        let opts = Options {
            files_with_matches: true,
            ..options()
        };
        match_reader(regex, finder, reader, Path::new("x"), &opts, buffer)
            .map(|(_, count)| count > 0)
    }

    fn options() -> Options {
        Options {
            hidden: false,
            ignore_case: false,
            fixed_strings: false,
            files_with_matches: false,
            count: false,
            max_count: None,
            no_refresh: false,
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn late_events_replace_speculative_hits_and_publish_the_updated_index() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dir = root.join(".coderg-index");
        let budget = "16".parse().unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join(".ignore"), "*.skip\n").unwrap();
        for file in ["keep", "edit", "delete", "rename", "binary", "sub/change"] {
            fs::write(root.join(file), "needle\n").unwrap();
        }
        fs::write(root.join("sub/miss"), "absent").unwrap();
        index::build(&root, None, budget).unwrap();
        let mut index = index::load_for_search(&root, None).unwrap();
        let (_, literals) = query::fixed_plan(b"needle");
        let regex = Matcher::new(
            Regex::new("needle").unwrap(),
            literals.as_deref(),
            Path::new(""),
        );
        let options = options();
        let hits = match_candidates(&index, &index.all_document_ids(), &regex, &options).unwrap();
        assert_eq!(hits.len(), 6);

        fs::write(root.join("edit"), "gone").unwrap();
        fs::remove_file(root.join("delete")).unwrap();
        fs::rename(root.join("rename"), root.join("renamed")).unwrap();
        fs::write(root.join("binary"), b"needle\0").unwrap();
        fs::write(root.join("sub/change"), "first\nneedle changed").unwrap();
        fs::write(root.join("sub/miss"), "needle now").unwrap();
        fs::write(root.join("new"), "needle new").unwrap();
        fs::write(root.join("sub/ignored.skip"), "needle ignored").unwrap();
        let paths = [
            "edit",
            "delete",
            "rename",
            "renamed",
            "binary",
            "sub/change",
            "sub/miss",
            "new",
            "sub/ignored.skip",
        ]
        .into_iter()
        .map(std::path::PathBuf::from)
        .collect();
        let mut merged = reconcile(&mut index, &dir, budget, hits, &paths, &regex, &options)
            .unwrap()
            .unwrap();
        merged.sort_by_key(|r| r.id);
        let lines: Vec<_> = merged
            .into_iter()
            .flat_map(|r| r.hit.unwrap().output)
            .collect();
        assert_eq!(
            lines,
            b"keep:1:needle\nsub/change:2:needle changed\nsub/miss:1:needle now\nnew:1:needle new\nrenamed:1:needle\n"
        );
        let published = index::load_for_search(&root, None).unwrap();
        let ids = choose_candidates(&published, &query::fixed_strategy(b"needle")).unwrap();
        let stored = match_candidates(&published, &ids, &regex, &options).unwrap();
        assert_eq!(
            lines,
            stored
                .into_iter()
                .flat_map(|r| r.hit.unwrap().output)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn reports_each_matching_line_once() {
        let regex = RegexBuilder::new("foo").multi_line(true).build().unwrap();
        let (lines, count) = match_file(
            &regex,
            None,
            b"foo foo\nbar\nfoo\n",
            Path::new("x"),
            &options(),
        );
        assert_eq!(count, 2);
        assert_eq!(lines, b"x:1:foo foo\nx:3:foo\n");
    }

    #[test]
    fn whitespace_and_dotall_cannot_match_across_lines() {
        for pattern in [r"foo\s+bar", r"(?s)foo.*bar", "foo\nbar"] {
            let regex = RegexBuilder::new(pattern).multi_line(true).build().unwrap();
            let (lines, count) = match_file(
                &regex,
                None,
                b"foo\nbar\nfoo bar\n",
                Path::new("x"),
                &options(),
            );
            if pattern.contains('\n') {
                assert_eq!((lines, count), (vec![], 0));
            } else {
                assert_eq!((lines, count), (b"x:3:foo bar\n".to_vec(), 1));
            }
        }
    }

    #[test]
    fn empty_matches_only_report_real_lines() {
        let regex = Regex::new("").unwrap();
        for (bytes, expected) in [
            (b"".as_slice(), vec![]),
            (b"\n\n".as_slice(), vec!["x:1:", "x:2:"]),
            (b"foo\n".as_slice(), vec!["x:1:foo"]),
            (b"foo\nbar".as_slice(), vec!["x:1:foo", "x:2:bar"]),
        ] {
            let (lines, count) = match_file(&regex, None, bytes, Path::new("x"), &options());
            assert_eq!(count, expected.len());
            assert_eq!(
                lines,
                expected
                    .iter()
                    .map(|s| format!("{s}\n"))
                    .collect::<String>()
                    .as_bytes()
            );
        }
    }

    #[test]
    fn anchors_apply_to_each_line_and_preserve_carriage_returns() {
        for pattern in [r"\Afoo\z", r"(?-m)^foo$"] {
            let regex = RegexBuilder::new(pattern).multi_line(true).build().unwrap();
            let (lines, count) = match_file(
                &regex,
                None,
                b"bar\nfoo\r\nfoo\nfoo",
                Path::new("x"),
                &options(),
            );
            assert_eq!(count, 2);
            assert_eq!(lines, b"x:3:foo\nx:4:foo\n");
        }
        let regex = Regex::new(r"foo\r?$").unwrap();
        let (lines, count) = match_file(&regex, None, b"foo\r\n", Path::new("x"), &options());
        assert_eq!(count, 1);
        assert_eq!(lines, b"x:1:foo\r\n");
    }

    #[test]
    fn file_list_stops_reading_after_the_first_matching_line() {
        use std::io::Read;
        struct Unreadable;
        impl Read for Unreadable {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("unexpected read"))
            }
        }

        let regex = Regex::new("^needle$").unwrap();
        let mut line = Vec::new();
        let reader = |bytes: &'static [u8]| BufReader::with_capacity(4, bytes.chain(Unreadable));
        let finder = LineFinder::Single(Finder::new(b"needle"));
        let mut check = |bytes| has_matching_line(&regex, Some(&finder), reader(bytes), &mut line);
        assert!(check(b"miss\nneedle\n").unwrap());
        assert!(check(b"miss\n").is_err());
        // A read error cannot turn an incomplete line into an anchored match.
        assert!(check(b"needle").is_err());
    }

    #[test]
    fn file_list_matches_whole_file_line_semantics_across_buffers() {
        let long = [vec![b'x'; 64 * 1024], b"needle".to_vec()].concat();
        let mut line = Vec::new();
        for pattern in [
            "",
            "^$",
            r"\Aneedle\z",
            "needle$",
            r"^(?:needle|other)$",
            r"(?-u:\xFFfoo|barbaz)",
            r"(?s)foo.*bar",
            r"(?-u:\xFF)",
        ] {
            let regex = RegexBuilder::new(pattern).multi_line(true).build().unwrap();
            let (_, literals) = query::search_plan(pattern, false).unwrap();
            let matcher = Matcher::new(regex.clone(), literals.as_deref(), Path::new(""));
            for bytes in [
                b"".as_slice(),
                b"\n",
                b"foo\nbar\n",
                b"foo\n\n",
                b"needle\r\n",
                b"needleX",
                b"\xff\n",
                b"miss\n\xfffoo",
                b"miss\nother",
                b"x\nneedle",
                &long,
            ] {
                let expected = match_file(&regex, None, bytes, Path::new("x"), &options()).1 > 0;
                for size in [1, 3, 6, 8192] {
                    let reader = BufReader::with_capacity(size, bytes);
                    assert_eq!(
                        has_matching_line(&regex, matcher.finder.as_ref(), reader, &mut line)
                            .unwrap(),
                        expected,
                        "pattern={pattern:?}, length={}, capacity={size}",
                        bytes.len()
                    );
                }
            }
        }
    }

    #[test]
    fn line_filter_stops_at_the_first_matching_alternative_in_the_file() {
        use crate::regex_cases::{EVENT_LOG, EVENTS};

        // The first log event is the last branch. Scanning only for Error
        // would skip Fatal, and accepting literal hits would count ErrorCode.
        let (_, literals) = query::search_plan(EVENTS, false).unwrap();
        let matcher = Matcher::new(
            Regex::new(EVENTS).unwrap(),
            literals.as_deref(),
            Path::new(""),
        );
        let bytes = EVENT_LOG.as_bytes();
        let finder = matcher.finder.as_ref().expect("expected an OR filter");
        assert_eq!(skip_lines(finder, bytes), b"quiet\n".len());
        let run = |finder| {
            match_file(
                &matcher.regex,
                finder,
                bytes,
                Path::new("events.log"),
                &options(),
            )
        };
        let filtered = run(Some(finder));
        assert_eq!(filtered, run(None));
        assert_eq!(filtered.1, 3);
    }

    #[test]
    fn prefilter_preserves_line_numbers_counts_and_limits() {
        let mut bytes = b"miss\n\n".repeat(500);
        bytes.extend_from_slice(b"xneedle\nneedle\r\nneedle needle\n\xffneedle\n");
        bytes.extend_from_slice(&b"needle\n".repeat(10));
        bytes.extend_from_slice(b"NEEDLE\nother\nneedle");
        for pattern in [
            "needle",
            r"^needle\r?$",
            "needle|other",
            "needle|eed",
            "(?i)needle",
            "needle?",
            "",
        ] {
            let regex = RegexBuilder::new(pattern).multi_line(true).build().unwrap();
            let (_, literals) = query::search_plan(pattern, false).unwrap();
            let matcher = Matcher::new(regex, literals.as_deref(), Path::new(""));
            if matches!(pattern, "needle" | "needle|other" | "(?i)needle") {
                assert!(matcher.finder.is_some());
            }
            for count in [false, true] {
                for max_count in [Some(0), Some(2), None] {
                    let opts = Options {
                        count,
                        max_count,
                        ..options()
                    };
                    let run =
                        |finder| match_file(&matcher.regex, finder, &bytes, Path::new("x"), &opts);
                    assert_eq!(run(matcher.finder.as_ref()), run(None), "{pattern}");
                }
            }
        }
    }

    #[test]
    fn count_mode_respects_line_limits() {
        let regex = Regex::new("foo").unwrap();
        let bytes = b"foo foo\nbar\nfoo\n";
        let mut options = options();
        options.count = true;
        assert_eq!(
            match_file(&regex, None, bytes, Path::new("x"), &options),
            (vec![], 2)
        );
        options.max_count = Some(1);
        assert_eq!(
            match_file(&regex, None, bytes, Path::new("x"), &options),
            (vec![], 1)
        );
        options.max_count = Some(0);
        assert_eq!(
            match_file(&regex, None, bytes, Path::new("x"), &options),
            (vec![], 0)
        );
    }

    #[test]
    fn required_keys_deduplicate_without_flattening_alternatives_or_exceeding_budget() {
        assert_eq!(required_keys(&[]), None);
        assert_eq!(required_keys(&[vec![vec![1], vec![2]]]), None);
        assert_eq!(
            required_keys(&[vec![vec![1, 2]], vec![vec![2, 3]]]),
            Some(vec![1, 2, 3])
        );
        let limit = query::MAX_INDEX_LOOKUPS as u32;
        let full: Vec<_> = (0..limit).collect();
        assert_eq!(
            required_keys(&[vec![full.clone()], vec![vec![0]]]),
            Some(full.clone())
        );
        assert_eq!(required_keys(&[vec![full], vec![vec![limit]]]), None);
    }

    #[test]
    fn unions_variants_intersects_fragments_and_reuses_lookups() {
        let mut looked_up = BTreeSet::new();
        let candidates =
            intersect_postings(&[vec![vec![1], vec![2]], vec![vec![2], vec![3]]], |hash| {
                assert!(looked_up.insert(hash), "each key should be read only once");
                Ok(match hash {
                    1 => vec![10, 20],
                    2 => vec![30],
                    3 => vec![20],
                    _ => unreachable!(),
                })
            })
            .unwrap()
            .unwrap();
        assert_eq!(candidates, BTreeSet::from([20, 30]));
        assert_eq!(looked_up.len(), 3);
    }

    #[test]
    fn literal_branches_reject_mixed_fragments() {
        // All 16 possible combinations of four keys, including A+D and B+C.
        let mut looked_up = BTreeSet::new();
        let candidates = intersect_postings(&[vec![vec![0, 1], vec![2, 3]]], |hash| {
            assert!(looked_up.insert(hash));
            Ok((0..16).filter(|mask| mask & (1 << hash) != 0).collect())
        })
        .unwrap()
        .unwrap();
        let expected = (0..16)
            .filter(|mask| mask & 0b0011 == 0b0011 || mask & 0b1100 == 0b1100)
            .collect();
        assert_eq!(candidates, expected);
        assert_eq!(looked_up.len(), 4);
    }

    #[test]
    fn refinement_skips_accepted_files_and_stops_empty_branches() {
        let mut looked_up = BTreeSet::new();
        let candidates = intersect_postings(&[vec![vec![1, 2, 3], vec![4]]], |hash| {
            assert!(looked_up.insert(hash));
            Ok(match hash {
                1 => vec![1, 2],
                2 | 4 => vec![1],
                3 => panic!("remaining branch files were already excluded"),
                _ => unreachable!(),
            })
        })
        .unwrap()
        .unwrap();
        assert_eq!(candidates, BTreeSet::from([1]));
        assert_eq!(looked_up, BTreeSet::from([1, 2, 4]));
    }

    #[test]
    fn refinement_budget_keeps_every_branch() {
        let mut branches: query::GramGroup = (0..query::MAX_INDEX_LOOKUPS as u32)
            .map(|hash| vec![hash])
            .collect();
        branches[0].push(query::MAX_INDEX_LOOKUPS as u32);
        let candidates = intersect_postings(&[branches], |hash| {
            assert!(hash < query::MAX_INDEX_LOOKUPS as u32);
            Ok(vec![hash])
        })
        .unwrap()
        .unwrap();
        assert_eq!(candidates.len(), query::MAX_INDEX_LOOKUPS);
        assert!(candidates.contains(&0));
    }

    #[test]
    fn budget_never_applies_an_incomplete_alternative_union() {
        let limit = query::MAX_INDEX_LOOKUPS as u32;
        let mut strategies: Vec<query::GramGroup> = (0..limit)
            .collect::<Vec<_>>()
            .chunks(query::MAX_LITERAL_VARIANTS)
            .map(|chunk| chunk.iter().map(|&hash| vec![hash]).collect())
            .collect();
        // The cached alternative only contains document 9. Document 7 is in
        // the unvisited alternative, so applying a partial union would lose it.
        strategies.push(vec![vec![limit - 1], vec![limit]]);
        let mut looked_up = BTreeSet::new();
        let candidates = intersect_postings(&strategies, |hash| {
            assert!(looked_up.insert(hash));
            Ok(if hash.is_multiple_of(query::MAX_LITERAL_VARIANTS as u32) {
                vec![7, 9]
            } else {
                vec![9]
            })
        })
        .unwrap()
        .unwrap();
        assert_eq!(candidates, BTreeSet::from([7, 9]));
        assert_eq!(looked_up.len(), query::MAX_INDEX_LOOKUPS);
        assert!(!looked_up.contains(&limit));
    }

    #[test]
    fn no_complete_filter_means_full_scan() {
        let alternatives = (0..=query::MAX_INDEX_LOOKUPS as u32)
            .map(|hash| vec![hash])
            .collect();
        let candidates = intersect_postings(&[alternatives], |_| {
            panic!("an over-budget condition must be skipped before any reads")
        })
        .unwrap();
        assert!(candidates.is_none());
    }

    #[test]
    fn covering_filters_files_that_only_share_the_longest_gram() {
        let literal = b"abcdefghijklmnopqrstuvwxyz_0123456789";
        let anchor = ngram::best_hash(literal).unwrap();
        let shared = (3..=24)
            .find_map(|len| {
                literal
                    .windows(len)
                    .find(|bytes| ngram::hashes_for_document(bytes).contains(&anchor))
            })
            .unwrap();
        let documents = [
            ngram::hashes_for_document(literal),
            ngram::hashes_for_document(shared),
        ];
        let load = |hash| {
            Ok(documents
                .iter()
                .enumerate()
                .filter(|(_, hashes)| hashes.contains(&hash))
                .map(|(id, _)| id as u32)
                .collect())
        };
        assert_eq!(
            intersect_postings(&[vec![vec![anchor]]], load)
                .unwrap()
                .unwrap(),
            BTreeSet::from([0, 1])
        );
        assert_eq!(
            intersect_postings(&query::fixed_strategy(literal), load)
                .unwrap()
                .unwrap(),
            BTreeSet::from([0])
        );
    }

    #[test]
    fn covering_execution_preserves_matches_with_case_expansion_and_budget_limits() {
        let mut documents: Vec<Vec<u8>> = (0..512)
            .map(|mask| {
                b"asyncmock"
                    .iter()
                    .enumerate()
                    .map(|(i, &byte)| {
                        if mask & (1 << i) == 0 {
                            byte
                        } else {
                            byte.to_ascii_uppercase()
                        }
                    })
                    .collect()
            })
            .collect();
        let long: String = (0..200).map(|i| format!("item{i:03}_")).collect();
        documents.extend([long.as_bytes().to_vec(), b"x".to_vec(), b"".to_vec()]);
        let indexed: Vec<_> = documents
            .iter()
            .map(|doc| ngram::hashes_for_document(doc))
            .collect();
        for (pattern, ignore_case, fixed) in [
            ("AsyncMock".to_owned(), true, false),
            (long.clone(), false, true),
            (format!("{long}|AsyncMock"), true, false),
            (format!("{long}|x"), false, false),
            (format!("(?:{long})?"), false, false),
        ] {
            let strategies = if fixed {
                query::fixed_strategy(pattern.as_bytes())
            } else {
                query::literal_strategies(&pattern, ignore_case).unwrap()
            };
            let mut lookups = 0;
            let candidates = intersect_postings(&strategies, |hash| {
                lookups += 1;
                Ok(indexed
                    .iter()
                    .enumerate()
                    .filter(|(_, hashes)| hashes.contains(&hash))
                    .map(|(id, _)| id as u32)
                    .collect())
            })
            .unwrap();
            assert!(lookups <= query::MAX_INDEX_LOOKUPS);
            if fixed {
                assert_eq!(lookups, query::MAX_INDEX_LOOKUPS);
            }
            let regex = RegexBuilder::new(&pattern)
                .case_insensitive(ignore_case)
                .build()
                .unwrap();
            for (id, document) in documents.iter().enumerate() {
                if regex.is_match(document) {
                    assert!(
                        candidates
                            .as_ref()
                            .is_none_or(|ids| ids.contains(&(id as u32)))
                    );
                }
            }
        }
    }
}

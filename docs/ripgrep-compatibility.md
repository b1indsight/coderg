# Ripgrep compatibility tests

## Fixed regression test

Run the [integration script](../tests/ripgrep_compatibility.sh) from the repository root.

```sh
./tests/ripgrep_compatibility.sh
```

The script runs `cargo test --locked --test ripgrep_compatibility -- --nocapture`.
Ordinary `cargo test` also runs the fixed comparison. Once built, the test
needs no Git executable, ripgrep installation, network or local agent history.

The [compressed JSON baseline](../tests/fixtures/ripgrep_compatibility_baseline.json.gz)
contains 27 UTF-8 source files from [cf2d8da](https://github.com/b1indsight/coderg/tree/cf2d8dad7f33396b976c4dc29d2d977bd83eba25/src)
and 247 results from ripgrep 16.0.0 (669cb4c755). Each entry in `results`
is keyed by scope and exact pattern. It records the exit status and all
matching lines, including line endings. The 229 successful searches returned
4,434 records in total. The remaining 18 returned status 1 and no output.

The test checks every query in the [query list](../tests/fixtures/ripgrep_compatibility.json)
against a distinct saved result and fails if any results are left over.
Inspect the baseline with `gzip -dc tests/fixtures/ripgrep_compatibility_baseline.json.gz | jq .`.
Neither test rewrites it. If intentionally updating the sample, capture the
source files and ripgrep results together and review changes to both.

## Live comparison

To check the current checkout against the installed ripgrep, run

```sh
cargo test --locked --test ripgrep_compatibility -- --ignored --nocapture
```

Both modes use the same [comparison code](../tests/ripgrep_compatibility.rs). A failure
shows the pattern and scope, exit codes and up to three missing and extra
records, or the tool error. The script returns a nonzero status on failure.

The live comparison also searches a directory with UTF-8 and UTF-16 BOMs,
invalid UTF-8 bytes, and NULs before and after matches. It compares raw output
lines and exit status for ordinary searches, file lists, counts and match
limits. Use a directory target for these cases because ripgrep treats
explicit file arguments differently during binary detection.

coderg starts each file with a 64 KiB read buffer. ripgrep can carry a
larger buffer over from an earlier file with a long line. For example,
if a file starts with `needle` followed by LF and contains a NUL at offset
70,000, coderg reports the match. A larger initial read in ripgrep can
discard that match along with the NUL. The [regression test](../tests/cli.rs)
checks that adding an unrelated file cannot hide the match in coderg.

## Regex corner cases

The [synthetic cases](../tests/fixtures/regex_cases.rs) run separately from the
historical sample. The fixed test checks output bytes and exit status without
installing ripgrep. The live test runs the same flags and patterns against
both programs. Run both with

```sh
cargo test --locked --test ripgrep_compatibility regex_corner_cases -- --include-ignored
```

The cases exercise anchors and word boundaries, escaped punctuation, nested
captures, greedy and lazy repetitions, character class operations, Unicode
properties, case folding, scoped flags and fixed strings. They also check
CRLF, blank lines, an empty file, a missing final LF and repeated matches.

Keep alternatives in separate files when one branch could mask a missing
index candidate. For example, `^(?:tag=)?(?:ready|[0-9]{2})$` must find both
`tag=ready` in `words.log` and `42` in `codes.log`, while rejecting
`tag=readyish` and `420`. Keep expected records in fixture file order and
then line order so the query test can reuse them.

The [log example](interior-alternation.md) puts the last alternative first
in the file and includes a literal hit that fails the full-line regex.
The [query test](../src/query.rs) `rule_subsets_preserve_ripgrep_hits` checks
the same expected records for every subset of the default rules in their
original order. The CLI always uses the default combination.

## Sample

The [fixture](../tests/fixtures/ripgrep_compatibility.json) maps each source path to unique
regexes. Spaces at the end of a pattern are significant. It comes from 30 local
Codex sessions in coderg checkouts through 2026-12-22. The collector read literal
command strings in tool inputs without evaluating JavaScript or shell commands.
It looked for `rg` at the start of a command, after a newline or after a semicolon.
For pipelines only the search before the pipe was considered. These are requests
recorded in the inputs, not a count of successfully executed processes.

| Classification | Occurrences |
| --- | ---: |
| Retained unique single-scope `rg -n` searches | 247 |
| Repeated pattern and scope | 3 |
| Source path no longer present | 5 |
| Multiple source paths | 105 |
| Simple source search without explicit `-n` | 9 |
| File listings | 188 |
| Other forms, including other flags, paths outside src and unparsed commands | 716 |
| Total recognized starts | 1,273 |

To refresh the sample, restrict inputs to this repository, decode only literal
patterns with a single existing source path, review them against public source
and deduplicate by path and exact pattern. Keep logs, local paths, command wrappers
and private text out of the fixture. Replay requires no local history.

## What agreement means

Each test prepares a fresh directory per scope from its source files and
keeps the index outside it. The 22 directory queries use the requested subtree.
For 225 file queries ripgrep searches the file directly with `-H` to include
its name, while coderg searches a directory containing just that file.
The capture and live comparison use `rg --no-config --color=never --no-heading -nH`. The comparison
sorts records and strips a leading `./`, retaining duplicate lines, filenames,
line numbers, content and exit status. It excludes stderr and timing.

With ripgrep 16.0.0, all 247 searches agreed using the default hidden-file
policy of both tools. 229 returned matches and 18 returned none. The replay
disables ripgrep configuration, color and headings. It does not cover arbitrary
CLI options, file types or repository ignore rules.

## Hidden files and subdirectories

The [CLI tests](../tests/cli.rs) cover hidden paths and parent index reuse
separately from the sample. To reproduce, start with a directory containing
only `src/.example.rs` with the line `needle`.

```sh
coderg index .
rg --no-config -n needle src                 # exit 1
coderg search --no-refresh needle src        # exit 1
rg --no-config --hidden -n needle src        # src/.example.rs:1:needle
coderg search --no-refresh --hidden needle src # .example.rs:1:needle
```

Both tools find the same file with `--hidden`. coderg displays paths relative
to the requested directory and reuses the index in the parent.

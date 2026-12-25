# Ripgrep compatibility on agent searches

**Goal**

Measure how often coderg returns the same results as ripgrep for real code searches from local Codex sessions in this repository. Publish a reusable, reviewed sample and account for gaps. Align the observed hidden-path difference with ripgrep for directory searches. Preserve access to hidden sources through `coderg search --hidden`. Reuse an existing parent index for subdirectory queries. Keep index coverage and storage unchanged.

## Plan

### Acceptance demo

In a directory containing only `.example.rs` and `.config/source.rs`, each with one line containing `needle`, compare the following pairs. Keep the same index across invocations.

```sh
rg --no-config -n needle .
coderg search needle .
# Both should print nothing and exit 1.

rg --no-config --hidden -n -g '!.coderg-index' needle .
coderg search --hidden --no-refresh needle .
# Both should return both files at line 1 and exit 0.
```

Also check mixed visible and hidden matches, counts, file lists and refreshed files. An explicitly selected hidden directory remains a valid root. Ignore rules and internal index exclusions still apply with `--hidden`.

After `coderg index .`, run `coderg search --no-refresh needle src` with matching files in both src and src-old. Expect only matches below src, displayed relative to src, and no new index in src. A deleted sibling candidate must not cause a read error.

Run [the integration script](../../tests/ripgrep_compatibility.sh) to compare the current binary with the fixed ripgrep results on their original source snapshot. Expect every query to have exactly one recorded result. A missing or changed result must fail the test.

With ripgrep on PATH and a clean checkout, run the [opt-in integration test](../../tests/ripgrep_compatibility.rs) described in the [replay guide](../ripgrep-compatibility.md) from the repository root.

```sh
cargo test --test ripgrep_compatibility -- --ignored --nocapture
```

For example, a historical search was `rg -n 'CHECKPOINT|THRESHOLD' src/index/events.rs`. Compare both tools on the same copy of that file. Expect the same relative paths, line numbers, line contents and exit status, including status 1 and empty output if neither pattern occurs. Preserve repeated lines. A missing line with an unchanged total must still produce a difference.

Print the ripgrep version, compared cases, matches, no-hit cases and differences. Identify every failing case and show a bounded sample of missing and extra records before failing. Missing tools, unexpected errors and an empty suite must fail explicitly. Report collection and exclusion counts alongside the replay results. Even a clean run establishes agreement only for the tested inputs, snapshot and options. Report any remaining differences separately from the historical sample.

### Cross-module interface and behavior

- The index loader discovers the nearest manifest up to the Git worktree boundary. Explicit index directories may name an ancestor index. Refresh and replay use the indexed root. Candidate verification strips the requested directory prefix by path component before testing hidden paths and formatting output. See the [CLI tests](../../tests/cli.rs).
- [CLI parsing](../../src/main.rs) passes a default-false `hidden` field in `search::Options`. In [candidate verification](../../src/search.rs), skip a document before opening it if any component relative to the requested directory begins with a dot and hidden paths were not requested. This applies to all output modes, candidate strategies and refresh paths. Index construction, statistics and Git snapshots keep the same document set. Existing callers that need the previous results must add `--hidden`.
- Replay history using both tools’ defaults for hidden paths. Keep the [benchmark](../../benches/README.md) covering hidden sources by opting in on coderg versions supporting the flag and retaining the existing invocation for older binaries that already include hidden files. Update the README and [replay guide](../ripgrep-compatibility.md) to distinguish index coverage from search output.
- During collection, inspect local tool calls with repository working directories, including literal shell commands embedded in Codex exec inputs. Never evaluate historical code. Count identifiable search invocations, exclude ambiguous or dynamic arguments and separate file listings from content searches. Review patterns and paths for sensitive information. Commit only public repository examples, never transcripts, absolute local paths or tool output.
- Store unique cases by pattern, supported flags and relative scope. Keep the distinction between regex and fixed strings, case options, output modes and limits where observed. Record duplicate and exclusion counts by reason. Label adapted cases separately, including single files isolated under a temporary root. Report unsupported options and scopes as coverage gaps. Keep supplemental controls separate from history.
- The integration test owns fixture preparation and process comparison. Use the bundled source snapshot for the default test and tracked working-tree files for live comparison. Keep indexes outside the input. Preserve directory scope and exclude the query dataset itself. Invoke both public CLIs with argument arrays. Use ripgrep without user config, colors or headings. Align line numbers with coderg and document any differences from the original defaults, including hidden files. Compare exit codes and sorted output records as bytes, adjusting only known path prefixes and filename display for equivalent scopes. Track default behavior differences separately from aligned comparisons.
- Follow the [CLI tests](../../tests/cli.rs) and [benchmark comparison](../../benches/harness/session.rs) conventions. Document collection criteria and the replay command with the test. No changes to the [search architecture](../search-and-indexing.md), benchmark configuration or index format are required.

### Rejected alternatives and reasons

- Excluding hidden paths at index time would require a rebuild or another index when switching modes. Filtering before content verification keeps both modes available with `--no-refresh`, at the cost of continuing to index hidden files.
- The benchmark runs each query over the entire fixture and stops on the first difference. Reusing its query list alone loses historical path restrictions and prevents a full mismatch report.
- Reading live session logs at test time would make coverage machine-specific and expose private data. A curated snapshot requires deliberate updates but can be replayed without access to the original sessions.

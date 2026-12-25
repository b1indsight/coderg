# Ripgrep compatibility on agent searches

**Goal**

Measure how often coderg returns the same results as ripgrep for real code searches from local Codex sessions in this repository. Publish a reusable, reviewed sample and account for gaps. Leave search behavior, CLI options and performance measurement unchanged.

## Plan

### Acceptance demo

With ripgrep on PATH and a clean checkout, run the [opt-in integration test](../../tests/agent_history.rs) described in the [replay guide](../agent-history.md) from the repository root.

```sh
cargo test --test agent_history -- --ignored --nocapture
```

For example, a historical search was `rg -n 'CHECKPOINT|THRESHOLD' src/index/events.rs`. Compare both tools on the same copy of that file. Expect the same relative paths, line numbers, line contents and exit status, including status 1 and empty output if neither pattern occurs. Preserve repeated lines. A missing line with an unchanged total must still produce a difference.

Print the ripgrep version, compared cases, matches, no-hit cases and differences. Identify every failing case and show a bounded sample of missing and extra records before failing. Missing tools, unexpected errors and an empty suite must fail explicitly. Report collection and exclusion counts alongside the replay results. Even a clean run establishes agreement only for the tested inputs, snapshot and options. Report any incompatibility without changing coderg to hide it.

### Cross-module interface and behavior

- During collection, inspect local tool calls with repository working directories, including literal shell commands embedded in Codex exec inputs. Never evaluate historical code. Count identifiable search invocations, exclude ambiguous or dynamic arguments and separate file listings from content searches. Review patterns and paths for sensitive information. Commit only public repository examples, never transcripts, absolute local paths or tool output.
- Store unique cases by pattern, supported flags and relative scope. Keep the distinction between regex and fixed strings, case options, output modes and limits where observed. Record duplicate and exclusion counts by reason. Label adapted cases separately, including single files isolated under a temporary root. Report unsupported options and scopes as coverage gaps. Keep supplemental controls separate from history.
- The integration test owns fixture preparation and process comparison. Use tracked source files from the same checkout, with indexes outside the input. Preserve directory scope and exclude the query dataset itself. Invoke both public CLIs with argument arrays. Use ripgrep without user config, colors or headings. Align line numbers with coderg and document any differences from the original defaults, including hidden files. Compare exit codes and sorted output records as bytes, adjusting only known path prefixes and filename display for equivalent scopes. Track default behavior differences separately from aligned comparisons.
- Follow the [CLI tests](../../tests/cli.rs) and [benchmark comparison](../../benches/harness/session.rs) conventions. Document collection criteria and the replay command with the test. No changes to the [search architecture](../search-and-indexing.md), benchmark configuration or index format are required.

### Rejected alternatives and reasons

- The benchmark runs each query over the entire fixture and stops on the first difference. Reusing its query list alone loses historical path restrictions and prevents a full mismatch report.
- Reading live session logs at test time would make coverage machine-specific and expose private data. A curated snapshot requires deliberate updates but can be replayed without access to the original sessions.

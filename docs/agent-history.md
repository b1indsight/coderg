# Replay agent searches against ripgrep

From a clean Git checkout with ripgrep on PATH, run

```sh
cargo test --locked --test agent_history -- --ignored --nocapture
```

The [integration test](../tests/agent_history.rs) prints the ripgrep version and counts
queries with matches, queries without matches and failures for each scope. A failure
shows the pattern and scope, exit codes and up to three missing and extra records, or
the tool error. Fix a missing prerequisite and rerun the same command. Ordinary
`cargo test` skips this comparison so it can run without ripgrep.

## Sample

The [fixture](../tests/fixtures/agent_history.json) maps each source path to unique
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

The test copies tracked working-tree files into a fresh directory per scope and
keeps the index outside it. The 22 directory queries use the requested subtree.
For 225 file queries ripgrep searches the file directly with `-H` to include
its name, while coderg searches a directory containing just that file.
The tools see the same current bytes, not historical revisions. The comparison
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

# Composable regex optimizations

**Goal**

Let a maintainer run one regex planning rule, combine it with others, or omit it
without editing the traversal or the search loop. The former
[`collect_required_literals`](https://github.com/b1indsight/coderg/blob/51065e63f1750a21700671a69f3a7a50dc355405/src/query.rs#L72) hardwired the rules and
their order, including which rules run inside an alternative. Let the line
filter use a complete set of alternatives when no single literal is required.
Preserve the default index plan and all search results. The Rust `regex`
engine still verifies candidate lines. No CLI options or index format changes
are needed.

## Plan

### Acceptance demo

In a query module test, run the same case-sensitive pattern with different
rule lists. Each plan contains index requirements and an optional group of
byte strings. Every matching line must contain at least one member of the group.

```rust
use Rule::{Prefix, Suffix};

let plan = |rules: &[Rule]| plan_with("needle.*end", false, rules).unwrap();
assert_eq!(plan(&[]), (vec![], None));
let prefix = plan(&[Prefix]);
let suffix = plan(&[Suffix]);
assert_eq!(prefix, (fixed_strategy(b"needle"), Some(vec![b"needle".to_vec()])));
assert_eq!(suffix, (fixed_strategy(b"end"), Some(vec![b"end".to_vec()])));
let both = plan(&[Prefix, Suffix]);
assert_eq!(both.0, [prefix.0, suffix.0].concat());
assert_eq!(both.1, prefix.1);
```

With any of these lists, only `needle-end` matches among `needle-end`,
`needle`, `end`, and `end-needle`. An empty list still parses the pattern and
reports invalid syntax. It leaves every file and line eligible for verification.

#### Multi-literal line filtering

In a directory containing only `events.log`, run the following example.
The last line has no trailing LF.

```sh
printf 'quiet\nFatal\nErrorCode\nWarning\nError' > events.log
coderg search '^(?:Error|Warning|Fatal)$' .
# events.log:2:Fatal
# events.log:4:Warning
# events.log:5:Error
```

Today the index admits the file and the search loop checks every line. The
new plan must supply all three literals to one line filter. Check that the
first probe skips `quiet\n` and stops at `Fatal` even though `Error` appears
first in the pattern. The original regex rejects `ErrorCode`. Expect count 3
with `-c`, only line 2 with `-m 1`, and just the filename with `-l`. Compare
these results with filtering disabled and with ripgrep.

Use the [two-handler example](../interior-alternation.md) to check composition
across branches. Both handlers must survive together in the index and line
filters. Omitting the interior alternation rule leaves no filter for that
example. Adding `|x?` must also leave no filter even with all rules enabled.
Compare with direct byte regex matching, including a line containing only `x`.

Exercise a single matching alternative split across a reader buffer boundary,
overlapping literals, case variants, CRLF, non-UTF-8 bytes and dense hits.
Check the selected group and line skips as well as output. A filter that
is always disabled would otherwise pass output comparisons.

#### Ripgrep corner cases

Index the following five files together. The strings show exact UTF-8 contents
with escaped line endings. Separate files expose lost index candidates even
when the other branch matches. File d ends without a newline and e is empty.

```text
a  "needle\nneedle\r\n\nasync\ndef\n"
b  "x\nKiloEND\nkiloend\nA+B[1]\naaab1\n"
c  "let x = rare_handler(a);\npre00post\n"
d  "return legacy_hook(x);\npreGGpost\npreFFpost"
e  ""
```

Run each query against the directory. Each location stands for the full
matching line from that file. Expect exit 0 for matches and exit 1 for no
matches.

| Flags | Pattern | Expected locations | Risk |
| --- | --- | --- | --- |
| | `^(?:needle\|x)$` | a:1, b:1 | The one-byte branch has no gram |
| | `^(?:needle)?$` | a:1, a:3 | A real blank line matches, empty files and trailing LF add no lines |
| | `^needle$` | a:1 | CR remains part of the second line |
| | `^needle\r?$` | a:1, a:2 | Optional CR accepts both line endings |
| | `^async\s+def$` | None | Whitespace cannot bridge lines |
| | [Two-handler pattern](../interior-alternation.md) | c:1, d:1 | Both interior branches must survive |
| | `^pre[0-9A-F]{2}post$` | c:2, d:3 | 256 variants exceed the expansion budget, and the last line has no LF |
| `-i` | `^kiloend$` | b:2, b:3 | Unicode folding includes the Kelvin sign |
| | `^(?i:kilo)(?-i:END)$` | b:2 | Case folding ends before the suffix |
| `-Fi` | `a+b[1]` | b:4 | Metacharacters stay literal under case folding |

Keep these synthetic cases separate from the [historical replay](../ripgrep-compatibility.md#sample).
Use the same cases for ordinary tests with fixed expectations and for live
comparison with ripgrep. Reuse the [record comparison](../ripgrep-compatibility.md#what-agreement-means)
to check status, paths, line numbers and output bytes, preserving CR and
duplicate records. For the regex cases also check the selected rule subsets
in the query demo against these inputs. Every expected hit must pass both
the index and line filters. Only the default planner runs through the CLI.

### Cross-module interface and behavior

Rule composition stays inside `query`. [`search_plan`](../../src/query.rs#L24)
selects the [default ordered list](../../src/query/literals.rs). Its second
result changes from one byte string to one complete literal group.

```rust
enum Rule { Prefix, Suffix, ConcatWindows, RequiredParts, InteriorAlternation }
type LiteralGroup = Vec<Vec<u8>>;
fn search_plan(pattern: &str, ignore_case: bool)
    -> Result<(Vec<GramGroup>, Option<LiteralGroup>)>;
fn plan_with(pattern: &str, ignore_case: bool, rules: &[Rule])
    -> Result<(Vec<GramGroup>, Option<LiteralGroup>)>;
```

- Replace the fixed recursive sequence with independently selectable rules
  in the order shown for the default. Prefix and suffix inspect the current
  expression. Windows apply the selected prefix and suffix extractors to
  three adjacent concatenation nodes. Required parts visit mandatory children
  of concatenations, captures and positive repetitions. Interior alternation
  remains a fallback when no group is available. Both recursive rules use
  the caller's list with isolated results for each alternative. No rule
  silently enables another. A traversal without an extractor yields no filter.
- The planner parses once, owns the shared limits and retries the same list
  with larger classes only when the first pass yields nothing. It accepts
  complete groups, removes redundant conditions and preserves discovery order
  for budget and tie decisions. A short, missing or over-budget alternative
  invalidates the whole proposed union. Optional children supply no independent
  requirements. Disabling rules may increase verification work but must never
  exclude a match.
- Derive gram groups and the line filter independently from the same accepted
  groups. Keep gram selection in `ngram` and preserve AND across groups, OR
  across branches and AND within each branch. Choose the eligible group with
  the fewest alternatives, then the longest minimum byte length, then the first
  discovered. This preserves the longest singleton preference. Every member
  must be at least three bytes and LF-free. Reject an ineligible group as a
  whole. Return `None` when none qualify. Keep the existing variant budget.
- [`search`](../../src/search.rs#L79) builds one shared byte matcher per query.
  Keep `memchr::memmem::Finder` for singletons and case-sensitive fixed strings.
  For multiple alternatives use the already locked [`aho-corasick`](../../Cargo.lock#L12)
  crate as a direct dependency. If construction fails, continue with full
  regex verification. Neither case folding nor HIR analysis is repeated here.
- Both full-file and streaming searches skip only complete lines preceding
  the earliest candidate line. A literal cannot span LF, so the first completed
  match identifies that line even when alternatives overlap. Preserve partial
  lines across buffers and verify the whole candidate line with the original
  regex. Keep line numbering, per-file limits, first-hit exit and the existing
  per-file fallback after four consecutive skips below 64 bytes.

Check the default against the existing query and search cases for class
fallback, Unicode folding, byte mode, optional paths and budget exhaustion.
Extend the [planning overview](../implemented-optimizations.md#5-正则字面量忽略大小写与查询预算)
with rule ownership and the [alternation walkthrough](../interior-alternation.md)
with the composition example and its regression test. Compare sparse and dense
OR queries against the singleton-only baseline on the same index, including
matcher construction time. Keep singleton and unfilterable queries as controls.

### Rejected alternatives and reasons

- A single branch can miss valid matches on every other branch. A separate
  substring scan per alternative repeats work as the group grows. One shared
  automaton costs setup time but searches all alternatives in one pass.
- Extracting functions while keeping a fixed call sequence still forces a
  maintainer to edit the traversal to isolate a rule.
- Running a separate full-tree pass per rule changes when the fallback sees
  earlier groups and which groups consume the budget first. An ordered list
  per node preserves those decisions. The trade-off is that order matters
  for selectivity, even though every combination must preserve matches.

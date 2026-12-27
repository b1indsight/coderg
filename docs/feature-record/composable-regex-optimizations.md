# Composable regex optimizations

**Goal**

Let a maintainer run one regex planning rule, combine it with others, or omit it
without editing the traversal or the search loop. The former
[`collect_required_literals`](https://github.com/b1indsight/coderg/blob/51065e63f1750a21700671a69f3a7a50dc355405/src/query.rs#L72) hardwired the rules and
their order, including which rules run inside an alternative. Preserve the
default plan and all search results. The Rust `regex` engine still owns the
matching automaton. This change covers coderg's analysis of the parsed regex
(HIR) before matching. It adds no CLI options or index format changes.

## Plan

### Acceptance demo

In a query module test, run the same case-sensitive pattern with different
rule lists. The
calls below return index requirements and a required byte string for skipping
lines.

```rust
use Rule::{Prefix, Suffix};

let plan = |rules: &[Rule]| plan_with("needle.*end", false, rules).unwrap();
assert_eq!(plan(&[]), (vec![], None));
let prefix = plan(&[Prefix]);
let suffix = plan(&[Suffix]);
assert_eq!(prefix, (fixed_strategy(b"needle"), Some(b"needle".to_vec())));
assert_eq!(suffix, (fixed_strategy(b"end"), Some(b"end".to_vec())));
let both = plan(&[Prefix, Suffix]);
assert_eq!(both.0, [prefix.0, suffix.0].concat());
assert_eq!(both.1.as_deref(), Some(b"needle".as_slice()));
```

With any of these lists, only `needle-end` matches among `needle-end`,
`needle`, `end`, and `end-needle`. An empty list still parses the pattern and
reports invalid syntax. It leaves every file and line eligible for verification.

Use the [two-handler example](../interior-alternation.md) to check composition
across branches. With the default rules both handlers survive in one OR group
and neither becomes a line filter. Omitting the interior alternation rule
leaves no filter for that example. Adding `|x?` must also leave no filter even
with all rules enabled. In every case compare matches with direct byte regex
matching, including a line containing only `x`.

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

The composition boundary stays inside `query`. The existing
[`search_plan`](../../src/query.rs#L24) selects the [default ordered list](../../src/query/literals.rs)
and retains its signature. The internal interface is

```rust
enum Rule { Prefix, Suffix, ConcatWindows, RequiredParts, InteriorAlternation }
fn plan_with(pattern: &str, ignore_case: bool, rules: &[Rule])
    -> Result<(Vec<GramGroup>, Option<Vec<u8>>)>;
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
- Derive gram groups and the longest singleton line literal independently from
  the accepted groups. Keep gram selection in `ngram` and preserve AND across
  groups, OR across branches and AND within each branch. Keep lookup budgets,
  line filter eligibility, fixed-string dispatch and final verification in
  [`search`](../../src/search.rs#L60). No caller migration or index rebuild
  is needed.

Check the default against the existing query and search cases for class
fallback, Unicode folding, byte mode, optional paths and budget exhaustion.
Extend the [planning overview](../implemented-optimizations.md#5-正则字面量忽略大小写与查询预算)
with rule ownership and the [alternation walkthrough](../interior-alternation.md)
with the composition example and its regression test.

### Rejected alternatives and reasons

- Extracting functions while keeping a fixed call sequence still forces a
  maintainer to edit the traversal to isolate a rule.
- Running a separate full-tree pass per rule changes when the fallback sees
  earlier groups and which groups consume the budget first. An ordered list
  per node preserves those decisions. The trade-off is that order matters
  for selectivity, even though every combination must preserve matches.

# Composable regex optimizations

**Goal**

Let a maintainer run one regex planning rule, combine it with others, or omit it
without editing the traversal or the search loop. Today
[`collect_required_literals`](../../src/query.rs#L72) hardwires the rules and
their order, including which rules run inside an alternative. Preserve the
default plan and all search results. The Rust `regex` engine still owns the
matching automaton. This change covers coderg's analysis of the parsed regex
(HIR) before matching. It adds no CLI options or index format changes.

## Plan

### Acceptance demo

In a query module test, run the same case-sensitive pattern with different
rule lists. Today only the default combination is available. The proposed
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

### Cross-module interface and behavior

The composition boundary stays inside `query`. The existing
[`search_plan`](../../src/query.rs#L29) selects the default ordered list and
retains its signature. The proposed internal interface is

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

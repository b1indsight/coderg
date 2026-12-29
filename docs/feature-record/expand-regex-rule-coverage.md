# Expand regex rule coverage

**Goal**

Give maintainers a repeatable way to catch missed matches and extra results
when regex syntax interacts with index selection and line filtering. Extend
the [synthetic compatibility suite](../ripgrep-compatibility.md#regex-corner-cases)
without changing search behavior, the CLI, or the historical search baseline.

## Plan

### Acceptance demo

The current cases check optional literals and short alternatives separately.
Consider a status field where the label is optional and the value can be a
word or a two-digit code. In a fresh search directory with an external index,
run the following example with `coderg` on the path.

```sh
printf 'tag=ready\ntag=readyish\n' > words.log
printf '42\n420\n' > codes.log
coderg search --index-dir ../index '^(?:tag=)?(?:ready|[0-9]{2})$' .
```

Expect exit status 0 and these records in either order, ignoring a leading
`./` on paths.

```text
codes.log:1:42
words.log:1:tag=ready
```

Requiring either `tag=` or `ready` would drop the only hit in `codes.log`.
Accepting literal hits without checking the anchors would admit a near miss.
Changing the pattern to `^tag=[0-9]{2}$` should yield no records and status 1.

### Cross-module interface and behavior

Keep the [shared fixture](../../tests/fixtures/regex_cases.rs) as the single
source of input files, patterns, flags and expected records. Add small,
deterministic examples grouped by the behavior at risk.

- Pair anchored prefixes and suffixes with wildcards, escaped punctuation,
  word boundaries and near misses on either side.
- Exercise interior concatenation windows with character ranges, negated
  classes, shorthand classes and case folding across longer literals.
- Contrast required and optional parts inside nested captures, including
  zero and positive repetition minima, bounded counts and lazy quantifiers.
- Separate alternative branches across files. Include shared edges,
  branches with different required interiors, and branches that can match
  an empty string or have no usable literal.
- Check Unicode properties, ASCII-only scopes and inline flag changes with
  inputs that distinguish their meanings. Include blank lines, repeated
  matches and no-match cases where they change the expected records.

The [CLI comparison](../../tests/ripgrep_compatibility.rs) will check output
bytes, duplicate records and exit status against fixed expectations offline.
Use the existing live comparison with ripgrep to verify those expectations.
The [query test](../../src/query.rs) will reuse the same examples with every
subset of the [default rules](../../src/query/literals.rs) in their existing
order. Check the resulting hits without prescribing which optimization wins.
Keep existing examples intact and update the compatibility guide's coverage
description. No production interface or dependency changes are needed.

### Rejected alternatives and reasons

- Extending only the historical replay would tie examples to a source snapshot
  and skip the rule subset checks.
- Generating random patterns or requiring ripgrep on every run would make
  failures harder to reproduce or remove offline support. Curated cases
  trade exhaustive syntax combinations for small, reviewable examples.

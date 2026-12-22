use anyhow::{Context, Result};
use regex_syntax::{
    ParserBuilder,
    hir::{
        Class, Hir, HirKind,
        literal::{ExtractKind, Extractor},
    },
};

use crate::ngram;

// Tuned on vLLM; see benches/results/vllm-case-budget-2026-09-07.md.
pub const MAX_LITERAL_VARIANTS: usize = 128;
pub const MAX_INDEX_LOOKUPS: usize = 128;
// Bound a single class independently of combinations across small classes.
const MAX_INITIAL_CLASS_VARIANTS: usize = 16;

/// Union of literal branches, each requiring the intersection of its grams.
pub type GramGroup = Vec<Vec<ngram::GramHash>>;

#[cfg(test)]
pub fn literal_strategies(pattern: &str, ignore_case: bool) -> Result<Vec<GramGroup>> {
    Ok(search_plan(pattern, ignore_case)?.0)
}

// Collapse simple ASCII case pairs before extraction so long identifiers
// don't require exponentially many alternatives. Leave larger classes (e.g.
// K/k/Kelvin sign) intact for the bounded Unicode extractor.
fn ascii_pair(part: &Hir) -> Option<u8> {
    let HirKind::Class(Class::Unicode(class)) = part.kind() else {
        return None;
    };
    let [upper, lower] = class.ranges() else {
        return None;
    };
    let ch = upper.start();
    (ch.is_ascii_uppercase()
        && upper.end() == ch
        && lower.start() == ch.to_ascii_lowercase()
        && lower.start() == lower.end())
    .then_some(lower.start() as u8)
}

/// Intersect groups, union branches within a group, intersect grams within a
/// branch. An empty plan means there is no safe index filter.
/// The optional literal must occur in every matching line.
pub fn search_plan(pattern: &str, ignore_case: bool) -> Result<(Vec<GramGroup>, Option<Vec<u8>>)> {
    let hir = ParserBuilder::new()
        .case_insensitive(ignore_case)
        .multi_line(true)
        .utf8(false)
        .build()
        .parse(pattern)
        .with_context(|| format!("invalid regular expression {pattern:?}"))?;
    let mut folded = false;
    let hir = if let HirKind::Concat(parts) = hir.kind()
        && parts.iter().any(|p| ascii_pair(p).is_some())
    {
        folded = true;
        Hir::concat(
            parts
                .iter()
                .map(|p| match ascii_pair(p) {
                    Some(byte) => Hir::literal([byte]),
                    None => p.clone(),
                })
                .collect(),
        )
    } else {
        hir
    };
    let mut strategies = Vec::new();
    let mut required = None;
    for mut literals in required_literal_groups(&hir) {
        // Keep original bytes for the case-sensitive line prefilter. A
        // literal synthesized by collapsing a class is only valid in the index.
        // Only a singleton OR group guarantees one literal on every branch.
        if !folded
            && let [literal] = literals.as_slice()
            && required
                .as_ref()
                .is_none_or(|prev: &Vec<u8>| prev.len() < literal.len())
        {
            required = Some(literal.clone());
        }
        for literal in &mut literals {
            literal.make_ascii_lowercase();
        }
        literals.sort_unstable();
        literals.dedup();
        let covers = literals
            .iter()
            .map(|s| ngram::covering_hashes(s, MAX_INDEX_LOOKUPS))
            .collect();
        push_strategy(covers, &mut strategies);
    }
    Ok((strategies, required))
}

type LiteralGroup = Vec<Vec<u8>>;

fn required_literal_groups(hir: &Hir) -> Vec<LiteralGroup> {
    let mut groups = Vec::new();
    // Small quote and case-folding classes can join their surrounding text;
    // the 53-character decorator name class stops at @torch. | @pytest.
    collect_required_literals(hir, MAX_INITIAL_CLASS_VARIANTS, &mut groups);
    if groups.is_empty() {
        // Retry with larger classes only when small classes cannot
        // provide a complete usable filter. Never truncate optional branches.
        collect_required_literals(hir, MAX_LITERAL_VARIANTS, &mut groups);
    }
    groups
}

fn collect_required_literals(hir: &Hir, class_limit: usize, groups: &mut Vec<LiteralGroup>) {
    if groups.len() >= MAX_INDEX_LOOKUPS {
        return;
    }
    extract_literals(hir, class_limit, groups);
    match hir.kind() {
        HirKind::Concat(parts) => {
            // Case folding turns an identifier into a concatenation of small
            // Unicode classes. Short windows avoid expanding the whole word.
            for window in parts.windows(3) {
                if groups.len() >= MAX_INDEX_LOOKUPS {
                    return;
                }
                extract_literals(&Hir::concat(window.to_vec()), class_limit, groups);
            }
            for part in parts {
                collect_required_literals(part, class_limit, groups);
            }
        }
        HirKind::Capture(capture) => collect_required_literals(&capture.sub, class_limit, groups),
        HirKind::Repetition(repetition) if repetition.min > 0 => {
            collect_required_literals(&repetition.sub, class_limit, groups);
        }
        // Prefix/suffix extraction can miss literals inside alternatives.
        // Each branch must contribute a complete group to the same OR.
        HirKind::Alternation(branches)
            if groups.is_empty() && branches.len() <= MAX_LITERAL_VARIANTS =>
        {
            let mut union = Vec::new();
            for branch in branches {
                let mut required = Vec::new();
                collect_required_literals(branch, class_limit, &mut required);
                // Prefer fewer alternatives to conserve the lookup budget,
                // then longer literals for more selective index keys.
                let Some(group) = required.into_iter().min_by_key(|group| {
                    (
                        group.len(),
                        std::cmp::Reverse(group.iter().map(Vec::len).min()),
                    )
                }) else {
                    return;
                };
                if union.len() + group.len() > MAX_LITERAL_VARIANTS {
                    return;
                }
                union.extend(group);
            }
            push_literal_group(union, groups);
        }
        _ => {}
    }
}

fn extract_literals(hir: &Hir, class_limit: usize, groups: &mut Vec<LiteralGroup>) {
    for kind in [ExtractKind::Prefix, ExtractKind::Suffix] {
        if groups.len() >= MAX_INDEX_LOOKUPS {
            return;
        }
        let mut extractor = Extractor::new();
        extractor
            .kind(kind)
            .limit_class(class_limit)
            .limit_total(MAX_LITERAL_VARIANTS);
        let sequence = extractor.extract(hir);
        let Some(literals) = sequence.literals() else {
            continue;
        };
        if literals.is_empty()
            || literals
                .iter()
                .any(|literal| literal.as_bytes().len() < ngram::MIN_GRAM)
        {
            continue;
        }
        // The extractor can shorten literals while preserving every variant.
        // Never truncate the alternative list ourselves: that would miss files.
        let group = literals
            .iter()
            .map(|literal| literal.as_bytes().to_vec())
            .collect();
        push_literal_group(group, groups);
    }
}

fn push_literal_group(mut group: LiteralGroup, groups: &mut Vec<LiteralGroup>) {
    group.sort_unstable();
    group.dedup();
    if groups
        .iter()
        .any(|existing| literal_group_implies(existing, &group))
    {
        return;
    }
    groups.retain(|existing| !literal_group_implies(&group, existing));
    groups.push(group);
}

fn literal_group_implies(stronger: &LiteralGroup, weaker: &LiteralGroup) -> bool {
    // A group is an OR of whole literals. EVERY stronger alternative must
    // contain a weaker alternative before that entire weaker group is redundant.
    // This removes torch | pytest once @torch. | @pytest. is available without
    // dropping an unrelated branch. All literals here contain at least 3 bytes.
    stronger.iter().all(|literal| {
        weaker.iter().any(|part| {
            literal
                .windows(part.len())
                .any(|window| window == part.as_slice())
        })
    })
}

fn push_strategy(covers: GramGroup, strategies: &mut Vec<GramGroup>) {
    let mut branches: GramGroup = Vec::new();
    for cover in covers {
        // Simplify using actual key requirements, not just literal lengths.
        // In an OR, a stricter branch adds no files to a weaker branch.
        if branches
            .iter()
            .any(|existing| existing.iter().all(|hash| cover.contains(hash)))
        {
            continue;
        }
        branches.retain(|existing| !cover.iter().all(|hash| existing.contains(hash)));
        branches.push(cover);
    }
    if !strategies.contains(&branches) {
        strategies.push(branches);
    }
}

pub fn fixed_strategy(literal: &[u8]) -> Vec<GramGroup> {
    let cover = ngram::covering_hashes(&literal.to_ascii_lowercase(), MAX_INDEX_LOOKUPS);
    if cover.is_empty() {
        Vec::new()
    } else {
        vec![vec![cover]]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::bytes::RegexBuilder;

    fn assert_filter_preserves_matches(pattern: &str, ignore_case: bool, documents: &[Vec<u8>]) {
        let regex = RegexBuilder::new(pattern)
            .case_insensitive(ignore_case)
            .multi_line(true)
            .build()
            .unwrap();
        let strategies = literal_strategies(pattern, ignore_case).unwrap();
        assert!(strategies.iter().all(|s| s.len() <= MAX_LITERAL_VARIANTS));
        let mut matching = 0;
        for document in documents {
            if !regex.is_match(document) {
                continue;
            }
            matching += 1;
            let hashes = ngram::hashes_for_document(&document.to_ascii_lowercase());
            for alternatives in &strategies {
                assert!(
                    alternatives
                        .iter()
                        .any(|branch| branch.iter().all(|hash| hashes.contains(hash))),
                    "filter lost {:?} for {pattern:?}",
                    String::from_utf8_lossy(document)
                );
            }
        }
        assert!(matching > 0, "test corpus must exercise a match");
    }

    #[test]
    fn alternation_becomes_a_union() {
        let strategies = literal_strategies("foobar|quuxxx", false).unwrap();
        assert!(strategies.iter().any(|strategy| strategy.len() == 2));
    }

    #[test]
    fn filters_interior_literals_only_with_complete_alternation_coverage() {
        let pattern = r"\w+\s*=\s*rare_handler\(.*|\s*return\s+legacy_hook\(.+";
        let documents = [
            b"let x = rare_handler(arg);".to_vec(),
            b"return legacy_hook(x);".to_vec(),
        ];
        assert_eq!(literal_strategies(pattern, false).unwrap()[0].len(), 2);
        assert_filter_preserves_matches(pattern, false, &documents);
        assert!(
            literal_strategies(&format!("{pattern}|x?"), false)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn skips_an_oversized_interior_union_without_truncating_it() {
        let branches = (1..=65)
            .map(|i| format!(r".{{{i},}}[ab]{i:02}.*"))
            .collect::<Vec<_>>();
        let at_limit = branches[..64].join("|");
        assert_eq!(
            literal_strategies(&at_limit, false).unwrap()[0].len(),
            MAX_LITERAL_VARIANTS
        );
        assert!(
            literal_strategies(&branches.join("|"), false)
                .unwrap()
                .is_empty()
        );
    }

    fn groups_for(pattern: &str) -> Vec<LiteralGroup> {
        let hir = ParserBuilder::new()
            .multi_line(true)
            .utf8(false)
            .build()
            .parse(pattern)
            .unwrap();
        required_literal_groups(&hir)
    }

    #[test]
    fn decorator_uses_two_fixed_literals_without_expanding_the_name() {
        let pattern = r"^[ \t]*@(?:torch|pytest)\.[A-Za-z_]+";
        assert_eq!(
            groups_for(pattern),
            vec![vec![b"@pytest.".to_vec(), b"@torch.".to_vec()]]
        );
        assert_eq!(
            literal_strategies(pattern, false).unwrap(),
            literal_strategies(r"@(?:torch|pytest)\.", false).unwrap()
        );
        let documents: Vec<_> = [
            "@torch.no_grad()",
            "    @pytest.mark.parametrize('x', [1])",
            "\t@torch._private()",
            "@pytest.Z",
            "@torch.",
            "@pytest.123",
            "value = torch.no_grad()",
        ]
        .into_iter()
        .map(|text| text.as_bytes().to_vec())
        .collect();
        assert_filter_preserves_matches(pattern, false, &documents);
    }

    #[test]
    fn large_classes_stop_literals_and_keep_separate_required_fragments() {
        assert_eq!(
            groups_for(r"\btorch\.cuda\.[a-z_]+\("),
            vec![vec![b"torch.cuda.".to_vec()]]
        );
        let mut groups = groups_for("prefix[0-9A-Z]+suffix");
        groups.sort_unstable();
        assert_eq!(
            groups,
            vec![vec![b"prefix".to_vec()], vec![b"suffix".to_vec()]]
        );
        assert_filter_preserves_matches(
            "prefix[0-9A-Z]+suffix",
            false,
            &[b"prefix1suffix".to_vec(), b"prefix12345suffix".to_vec()],
        );
    }

    #[test]
    fn small_quote_classes_preserve_all_twelve_device_literals() {
        let pattern = r#"["'](?:cuda|cpu|rocm)["']"#;
        let mut literals = Vec::new();
        for left in [b'\'', b'"'] {
            for word in [b"cuda".as_slice(), b"cpu", b"rocm"] {
                for right in [b'\'', b'"'] {
                    let mut literal = vec![left];
                    literal.extend_from_slice(word);
                    literal.push(right);
                    literals.push(literal);
                }
            }
        }
        literals.sort_unstable();
        assert_eq!(groups_for(pattern), vec![literals.clone()]);
        // The expression permits independently chosen opening and closing
        // quotes, so mixed quotes must be preserved too.
        assert_filter_preserves_matches(pattern, false, &literals);
    }

    #[test]
    fn small_classes_and_literal_branches_keep_the_wider_combination_budget() {
        assert_eq!(
            groups_for("prefix[ab]suffix"),
            groups_for("prefix(?:a|b)suffix")
        );
        for words in [
            vec!["aa", "bb", "cc", "dd"],
            vec!["aa", "bb", "cc", "dd", "ee"],
        ] {
            let pattern = format!("prefix(?:{})[0-3]+", words.join("|"));
            let groups = groups_for(&pattern);
            assert_eq!(groups.len(), 1);
            let expected: Vec<_> = words
                .iter()
                .flat_map(|word| {
                    (0..4).map(move |digit| format!("prefix{word}{digit}").into_bytes())
                })
                .collect();
            assert_eq!(groups[0], expected);
            let documents: Vec<_> = words
                .iter()
                .flat_map(|word| {
                    (0..4).map(move |digit| format!("prefix{word}{digit}").into_bytes())
                })
                .collect();
            assert_filter_preserves_matches(&pattern, false, &documents);
        }
    }

    #[test]
    fn redundancy_requires_every_alternative_to_imply_the_weaker_group() {
        let pattern = "(?:foobar|unrelated).*foo";
        assert_eq!(groups_for(pattern).len(), 2);
        assert_filter_preserves_matches(
            pattern,
            false,
            &[b"foobarfoo".to_vec(), b"unrelated foo".to_vec()],
        );
    }

    #[test]
    fn missing_small_literal_filter_keeps_wider_bounded_expansion() {
        assert_eq!(
            groups_for("ab[cde]"),
            vec![vec![b"abc".to_vec(), b"abd".to_vec(), b"abe".to_vec()]]
        );
        assert_eq!(groups_for("[a-c]{3}")[0].len(), 27);
        assert!(groups_for("(?:needle|[a-z]{1,2})").is_empty());
        assert!(groups_for("(?:needle)?").is_empty());
    }

    #[test]
    fn covers_long_literals_without_losing_unequal_or_optional_branches() {
        let left = "abcdefghijklmnopqrstuvwxyz_0123456789";
        let right = "zyxwvutsrqponmlkjihgfedcba_9876543210";
        let documents: Vec<_> = [left, right, "xyz", "x", "", "tail"]
            .into_iter()
            .map(|text| text.as_bytes().to_vec())
            .collect();
        assert!(fixed_strategy(left.as_bytes())[0][0].len() > 1);
        assert!(
            literal_strategies(left, false)
                .unwrap()
                .iter()
                .flatten()
                .any(|branch| branch.len() > 1)
        );
        for pattern in [
            format!("{left}|{right}"),
            format!("{left}|xyz"),
            format!("{left}|x"),
            format!("(?:{left})?"),
            format!("(?:{left}|{right})*tail"),
        ] {
            assert_filter_preserves_matches(&pattern, false, &documents);
        }
        assert!(
            literal_strategies(&format!("{left}|x"), false)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn unbounded_prefix_can_use_suffix() {
        let strategies = literal_strategies(".*needle", false).unwrap();
        assert!(strategies.iter().any(|strategy| !strategy.is_empty()));
    }

    #[test]
    fn folded_keys_do_not_become_case_sensitive_line_filters() {
        let expected = fixed_strategy(b"patternid");
        assert!(!expected.is_empty());
        assert_eq!(fixed_strategy(b"PatternID"), expected);
        let (keys, literal) = search_plan("PatternID", false).unwrap();
        assert_eq!(keys, expected);
        assert_eq!(literal.as_deref(), Some(b"PatternID".as_slice()));
        for pattern in ["(?i)PatternID", "[Pp]atternID", "PatternID|patternid"] {
            let (keys, literal) = search_plan(pattern, false).unwrap();
            assert_eq!(keys, expected, "{pattern}");
            assert!(literal.is_none(), "{pattern}");
        }
    }

    #[test]
    fn indexes_every_ascii_case_variant_of_a_long_identifier() {
        let word = b"asyncmock";
        let documents: Vec<_> = (0..1 << word.len())
            .map(|mask| {
                word.iter()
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
        assert!(!literal_strategies("AsyncMock", true).unwrap().is_empty());
        assert_filter_preserves_matches("AsyncMock", true, &documents);
    }

    #[test]
    fn unicode_folding_and_optional_branches_preserve_matches() {
        let documents: Vec<_> = [
            "Kelvin",
            "KELVIN",
            "ſigma",
            "SIGMA",
            "Σςσ",
            "σσσ",
            "FOOBAR",
            "fooX",
            "X",
            "ab",
            "bar",
            "FOOFOObar",
            "fOoBAR",
            "NEEDLE",
            "12",
        ]
        .into_iter()
        .map(|text| text.as_bytes().to_vec())
        .collect();
        for pattern in [
            "kelvin",
            "sigma",
            "σσσ",
            "foo(?:bar|x)",
            "(?:foo|x)",
            "(?:foo)?bar",
            "(?:foo)*bar",
            "(?:foo)+bar",
            "(?i:foo)(?-i:BAR)",
            "(?:needle|[a-z]{1,2})",
            r"\b[0-9]{2}\b",
        ] {
            assert_filter_preserves_matches(pattern, true, &documents);
        }
        assert!(literal_strategies("(?:foo|x)", true).unwrap().is_empty());
        assert_filter_preserves_matches("(?i:foo)(?-i:BAR)", false, &documents);
    }

    #[test]
    fn expansion_limit_keeps_all_alternation_branches() {
        let alternatives: Vec<_> = (0..100).map(|i| format!("item{i:03}")).collect();
        let pattern = format!("prefix(?:{})tail", alternatives.join("|"));
        let documents: Vec<_> = alternatives
            .iter()
            .map(|item| format!("PREFIX{item}TAIL").into_bytes())
            .collect();
        assert!(!literal_strategies(&pattern, true).unwrap().is_empty());
        assert_filter_preserves_matches(&pattern, true, &documents);
    }

    #[test]
    fn byte_mode_patterns_use_the_same_parser_rules_as_search() {
        assert_filter_preserves_matches(
            r"(?-u:\xFF)needle",
            true,
            &[b"\xffNEEDLE".to_vec(), b"\xffneedle".to_vec()],
        );
    }
}

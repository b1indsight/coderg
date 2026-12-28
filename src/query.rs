use anyhow::{Context, Result};
use regex_syntax::ParserBuilder;

mod literals;
use literals::{DEFAULT_RULES, Rule, preferred_group, required_literal_groups};

use crate::ngram;

// Tuned on vLLM; see benches/results/vllm-case-budget-2026-09-07.md.
pub const MAX_LITERAL_VARIANTS: usize = 128;
pub const MAX_INDEX_LOOKUPS: usize = 128;

/// Union of literal branches, each requiring the intersection of its grams.
pub type GramGroup = Vec<Vec<ngram::GramHash>>;

/// A complete set of alternatives. Matching requires at least one of them.
pub type LiteralGroup = Vec<Vec<u8>>;

#[cfg(test)]
pub fn literal_strategies(pattern: &str, ignore_case: bool) -> Result<Vec<GramGroup>> {
    Ok(search_plan(pattern, ignore_case)?.0)
}

/// Intersect groups, union branches within a group, intersect grams within a
/// branch. An empty plan means there is no safe index filter.
/// Every matching line contains at least one literal from the optional group.
pub fn search_plan(
    pattern: &str,
    ignore_case: bool,
) -> Result<(Vec<GramGroup>, Option<LiteralGroup>)> {
    plan_with(pattern, ignore_case, DEFAULT_RULES)
}

/// An empty rule list disables both filters but still validates the pattern.
fn plan_with(
    pattern: &str,
    ignore_case: bool,
    rules: &[Rule],
) -> Result<(Vec<GramGroup>, Option<LiteralGroup>)> {
    let hir = ParserBuilder::new()
        .case_insensitive(ignore_case)
        .multi_line(true)
        .utf8(false)
        .build()
        .parse(pattern)
        .with_context(|| format!("invalid regular expression {pattern:?}"))?;
    let groups = required_literal_groups(&hir, rules);
    let mut strategies = Vec::new();
    for literals in &groups {
        let covers: Vec<_> = literals
            .iter()
            .map(|literal| ngram::covering_hashes(literal, MAX_INDEX_LOOKUPS))
            .collect();
        push_strategy(covers, &mut strategies);
    }
    // Select from the original bytes. Gram simplification can remove a
    // branch whose literal is still needed to recognize matching lines.
    let eligible = groups
        .into_iter()
        .filter(|group| group.iter().all(|s| is_line_literal(s)));
    Ok((strategies, preferred_group(eligible)))
}

fn is_line_literal(literal: &[u8]) -> bool {
    literal.len() >= ngram::MIN_GRAM && !literal.contains(&b'\n')
}

/// Case-sensitive fixed strings need no parsing or alternative expansion.
pub fn fixed_plan(literal: &[u8]) -> (Vec<GramGroup>, Option<LiteralGroup>) {
    let group = is_line_literal(literal).then(|| vec![literal.to_vec()]);
    (fixed_strategy(literal), group)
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
    let cover = ngram::covering_hashes(literal, MAX_INDEX_LOOKUPS);
    if cover.is_empty() {
        Vec::new()
    } else {
        vec![vec![cover]]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regex_cases;
    use regex::bytes::{Regex, RegexBuilder};

    fn index_allows(strategies: &[GramGroup], document: &[u8]) -> bool {
        let hashes = ngram::hashes_for_document(document);
        strategies.iter().all(|alternatives| {
            alternatives
                .iter()
                .any(|branch| branch.iter().all(|hash| hashes.contains(hash)))
        })
    }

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
            assert!(
                index_allows(&strategies, document),
                "filter lost {:?} for {pattern:?}",
                String::from_utf8_lossy(document)
            );
        }
        assert!(matching > 0, "test corpus must exercise a match");
    }

    /// Apply both necessary conditions before verifying each physical line.
    fn filtered_hits(
        regex: &Regex,
        groups: &[GramGroup],
        literals: Option<&[Vec<u8>]>,
        files: &[(&str, &str)],
    ) -> Vec<String> {
        let mut hits = Vec::new();
        for (file, text) in files {
            if !index_allows(groups, text.as_bytes()) {
                continue;
            }
            for (i, line) in text.split_terminator('\n').enumerate() {
                if literals.is_none_or(|group| {
                    group
                        .iter()
                        .any(|s| memchr::memmem::find(line.as_bytes(), s).is_some())
                }) && regex.is_match(line.as_bytes())
                {
                    hits.push(format!("{file}:{}:{line}\n", i + 1));
                }
            }
        }
        hits
    }

    #[test]
    fn prefix_and_suffix_compose_without_enabling_other_rules() {
        use Rule::{Prefix, Suffix};
        let pattern = "needle.*end";
        let plan = |rules: &[Rule]| plan_with(pattern, false, rules).unwrap();
        assert_eq!(plan(&[]), (vec![], None));
        assert!(plan_with("(", false, &[]).is_err());
        let prefix = plan(&[Prefix]);
        let suffix = plan(&[Suffix]);
        assert_eq!(
            prefix,
            (fixed_strategy(b"needle"), Some(vec![b"needle".to_vec()]))
        );
        assert_eq!(
            suffix,
            (fixed_strategy(b"end"), Some(vec![b"end".to_vec()]))
        );
        let both = plan(&[Prefix, Suffix]);
        assert_eq!(both.0, [prefix.0.clone(), suffix.0.clone()].concat());
        assert_eq!(both.1, prefix.1);
        let regex = Regex::new(pattern).unwrap();
        let files = [("demo", "needle-end\nneedle\nend\nend-needle\n")];
        for (groups, literals) in [plan(&[]), prefix, suffix, both] {
            assert_eq!(
                filtered_hits(&regex, &groups, literals.as_deref(), &files),
                ["demo:1:needle-end\n"]
            );
        }
    }

    #[test]
    fn rule_order_breaks_ties_between_equal_length_literals() {
        use Rule::{Prefix, Suffix};
        // With equally long anchors, the first one discovered becomes the line filter.
        for (rules, first, second) in [
            ([Prefix, Suffix], b"left", b"tail"),
            ([Suffix, Prefix], b"tail", b"left"),
        ] {
            let (groups, literals) = plan_with("left.*tail", false, &rules).unwrap();
            assert_eq!(
                groups,
                [fixed_strategy(first), fixed_strategy(second)].concat()
            );
            assert_eq!(literals, Some(vec![first.to_vec()]));
        }
    }

    #[test]
    fn rule_subsets_preserve_ripgrep_hits() {
        for case in regex_cases::CASES {
            let pattern = if case.flags.contains(&"-F") {
                regex::escape(case.pattern)
            } else {
                case.pattern.to_owned()
            };
            let ignore_case = case.flags.contains(&"-i");
            let regex = RegexBuilder::new(&pattern)
                .case_insensitive(ignore_case)
                .multi_line(true)
                .build()
                .unwrap();
            for mask in 0..1 << DEFAULT_RULES.len() {
                let rules: Vec<_> = DEFAULT_RULES
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &rule)| (mask & (1 << i) != 0).then_some(rule))
                    .collect();
                let (groups, literals) = plan_with(&pattern, ignore_case, &rules).unwrap();
                if !rules
                    .iter()
                    .any(|r| matches!(r, Rule::Prefix | Rule::Suffix))
                {
                    assert!(
                        groups.is_empty() && literals.is_none(),
                        "{pattern:?} {rules:?}"
                    );
                }
                let hits = filtered_hits(&regex, &groups, literals.as_deref(), regex_cases::FILES);
                assert_eq!(hits, case.expected, "{pattern:?} {rules:?}");
            }
        }
    }

    #[test]
    fn alternation_becomes_a_union() {
        let (strategies, literals) = search_plan(regex_cases::EVENTS, false).unwrap();
        assert!(strategies.iter().any(|strategy| strategy.len() == 3));
        assert_eq!(
            literals,
            Some(vec![
                b"Error".to_vec(),
                b"Fatal".to_vec(),
                b"Warning".to_vec()
            ])
        );
    }

    #[test]
    fn line_filter_selects_one_complete_eligible_group() {
        let group = |pattern| search_plan(pattern, false).unwrap().1;
        assert_eq!(group("foo.*(?:Warning|Fatal)"), Some(vec![b"foo".to_vec()]));
        assert_eq!(
            group("(?:foo|bar).*(?:Warning|Fatal)"),
            Some(vec![b"Fatal".to_vec(), b"Warning".to_vec()])
        );
        // A pattern spanning LF could hide a candidate on the preceding line.
        assert_eq!(group(r"foo\nbar|okay"), None);
        assert_eq!(group("okay|x"), None);
    }

    #[test]
    fn filters_interior_literals_only_with_complete_alternation_coverage() {
        let pattern = regex_cases::HANDLERS;
        let documents = [
            b"let x = rare_handler(arg);".to_vec(),
            b"return legacy_hook(x);".to_vec(),
        ];
        let (groups, literals) = search_plan(pattern, false).unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].len(), 2);
        assert_eq!(
            literals,
            Some(vec![b"legacy_hook(".to_vec(), b"rare_handler(".to_vec()])
        );
        let mut without_union = DEFAULT_RULES.to_vec();
        without_union.retain(|r| !matches!(r, Rule::InteriorAlternation));
        assert_eq!(
            plan_with(pattern, false, &without_union).unwrap(),
            (vec![], None)
        );
        assert_filter_preserves_matches(pattern, false, &documents);
        let optional = format!("{pattern}|x?");
        assert_eq!(search_plan(&optional, false).unwrap(), (vec![], None));
        assert_filter_preserves_matches(&optional, false, &[b"x".to_vec()]);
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
        required_literal_groups(&hir, DEFAULT_RULES)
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
    fn case_sensitive_plans_keep_distinct_index_keys() {
        let upper = fixed_strategy(b"Browser");
        let lower = fixed_strategy(b"browser");
        assert_ne!(upper, lower);
        assert_eq!(literal_strategies("Browser", false).unwrap(), upper);
        assert_eq!(literal_strategies("browser", false).unwrap(), lower);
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

//! Ordered HIR rules for finding necessary groups of literal alternatives.
use regex_syntax::hir::{
    Hir, HirKind,
    literal::{ExtractKind, Extractor},
};

use super::{LiteralGroup, MAX_INDEX_LOOKUPS, MAX_LITERAL_VARIANTS};
use crate::ngram;

// Bound a single class independently of combinations across small classes.
const MAX_INITIAL_CLASS_VARIANTS: usize = 16;

/// Prefer fewer alternatives, then longer literals for selectivity.
/// On ties keep the first group discovered by the ordered rules.
pub(super) fn preferred_group(groups: impl Iterator<Item = LiteralGroup>) -> Option<LiteralGroup> {
    groups.min_by_key(|group| {
        (
            group.len(),
            std::cmp::Reverse(group.iter().map(Vec::len).min()),
        )
    })
}

/// Extractors inspect a node. Traversal rules reuse the selected extractors
/// without turning additional rules on in a window or alternative.
#[derive(Clone, Copy, Debug)]
pub(super) enum Rule {
    Prefix,
    Suffix,
    ConcatWindows,
    RequiredParts,
    InteriorAlternation,
}

impl Rule {
    fn extract_kind(self) -> Option<ExtractKind> {
        match self {
            Self::Prefix => Some(ExtractKind::Prefix),
            Self::Suffix => Some(ExtractKind::Suffix),
            Self::ConcatWindows | Self::RequiredParts | Self::InteriorAlternation => None,
        }
    }
}

pub(super) const DEFAULT_RULES: &[Rule] = &[
    Rule::Prefix,
    Rule::Suffix,
    Rule::ConcatWindows,
    Rule::RequiredParts,
    Rule::InteriorAlternation,
];

/// Run the same ordered rules at each required node. Retry with wider
/// character classes only if the entire first pass found no usable group.
pub(super) fn required_literal_groups(hir: &Hir, rules: &[Rule]) -> Vec<LiteralGroup> {
    // Traversal alone cannot produce a group, even with wider class limits.
    if !rules.iter().any(|rule| rule.extract_kind().is_some()) {
        return Vec::new();
    }
    let mut groups = Vec::new();
    for class_limit in [MAX_INITIAL_CLASS_VARIANTS, MAX_LITERAL_VARIANTS] {
        Planner { rules, class_limit }.collect(hir, &mut groups);
        if !groups.is_empty() {
            break;
        }
    }
    groups
}

struct Planner<'a> {
    rules: &'a [Rule],
    class_limit: usize,
}

impl Planner<'_> {
    fn collect(&self, hir: &Hir, groups: &mut Vec<LiteralGroup>) {
        for &rule in self.rules {
            if groups.len() >= MAX_INDEX_LOOKUPS {
                return;
            }
            match (rule, hir.kind()) {
                (Rule::Prefix | Rule::Suffix, _) => self.extract(rule, hir, groups),
                (Rule::ConcatWindows, HirKind::Concat(parts)) => self.windows(parts, groups),
                (Rule::RequiredParts, kind) => self.required_parts(kind, groups),
                (Rule::InteriorAlternation, HirKind::Alternation(branches)) => {
                    if groups.is_empty()
                        && let Some(union) = self.interior_union(branches)
                    {
                        push_literal_group(union, groups);
                    }
                }
                _ => {}
            }
        }
    }

    fn required_parts(&self, kind: &HirKind, groups: &mut Vec<LiteralGroup>) {
        match kind {
            HirKind::Concat(parts) => {
                for part in parts {
                    self.collect(part, groups);
                }
            }
            HirKind::Capture(capture) => self.collect(&capture.sub, groups),
            HirKind::Repetition(repetition) if repetition.min > 0 => {
                self.collect(&repetition.sub, groups);
            }
            _ => {}
        }
    }

    /// Case folding can make a whole word too expensive to expand. Only
    /// extract at each window's edges, since visiting subwindows would recurse.
    fn windows(&self, parts: &[Hir], groups: &mut Vec<LiteralGroup>) {
        for window in parts.windows(3) {
            if groups.len() >= MAX_INDEX_LOOKUPS {
                return;
            }
            let hir = Hir::concat(window.to_vec());
            for &rule in self.rules {
                self.extract(rule, &hir, groups);
            }
        }
    }

    /// Every branch needs a complete group. A partial union would lose files
    /// whose only match comes from an omitted branch.
    fn interior_union(&self, branches: &[Hir]) -> Option<LiteralGroup> {
        if branches.len() > MAX_LITERAL_VARIANTS {
            return None;
        }
        let mut union = Vec::new();
        for branch in branches {
            let mut required = Vec::new();
            self.collect(branch, &mut required);
            let group = preferred_group(required.into_iter())?;
            if union.len() + group.len() > MAX_LITERAL_VARIANTS {
                return None;
            }
            union.extend(group);
        }
        Some(union)
    }

    fn extract(&self, rule: Rule, hir: &Hir, groups: &mut Vec<LiteralGroup>) {
        let Some(kind) = rule.extract_kind() else {
            return;
        };
        if groups.len() >= MAX_INDEX_LOOKUPS {
            return;
        }
        let mut extractor = Extractor::new();
        extractor
            .kind(kind)
            .limit_class(self.class_limit)
            .limit_total(MAX_LITERAL_VARIANTS);
        let sequence = extractor.extract(hir);
        let Some(literals) = sequence.literals() else {
            return;
        };
        if literals.is_empty()
            || literals
                .iter()
                .any(|literal| literal.as_bytes().len() < ngram::MIN_GRAM)
        {
            return;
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

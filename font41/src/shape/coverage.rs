use std::collections::HashSet;

use icu_properties::props::BinaryProperty;
use icu_properties::props::DefaultIgnorableCodePoint;
use read_fonts::collections::IntSet;
use smol_str::SmolStr;

use crate::loader::FontSetId;

/// Only caches clusters no eligible system face claims to cover. Shaping
/// failures can depend on adjacent cells or grid metrics and are not cached.
#[derive(Default)]
pub(crate) struct MissingSystemCoverage {
    context: Option<(FontSetId, usize)>,
    clusters: HashSet<(SmolStr, bool)>,
}

impl MissingSystemCoverage {
    pub(super) fn prepare(
        &mut self,
        font_set: FontSetId,
        revision: usize,
    ) {
        let context = Some((font_set, revision));
        if self.context != context {
            self.clusters.clear();
            self.context = context;
        }
    }

    pub(super) fn contains(
        &self,
        cell: &SmolStr,
        color_only: bool,
    ) -> bool {
        self.clusters.contains(&(cell.clone(), color_only))
    }

    #[cfg(all(test, feature = "system-fonts"))]
    pub(super) fn is_empty(&self) -> bool {
        self.clusters.is_empty()
    }

    pub(super) fn record(
        &mut self,
        cell: &SmolStr,
        color_only: bool,
    ) {
        const MAX_CLUSTERS: usize = 1024;
        const MAX_CLUSTER_BYTES: usize = 128;
        if cell.len() > MAX_CLUSTER_BYTES || cell.chars().nth(1).is_none() {
            return;
        }
        let key = (cell.clone(), color_only);
        if self.clusters.len() == MAX_CLUSTERS && !self.clusters.contains(&key) {
            self.clusters.clear();
        }
        self.clusters.insert(key);
    }
}

pub(super) fn cluster_covered(
    coverage: &IntSet<u32>,
    cell: &str,
) -> bool {
    adjacent_coverage(coverage, cell)
        || (cell.chars().nth(2).is_some() && recomposed_mark_coverage(coverage, cell))
}

fn codepoint_covered(
    coverage: &IntSet<u32>,
    codepoint: u32,
) -> bool {
    use harfrust::unicode::Decomposed;

    coverage.contains(codepoint)
        || match harfrust::unicode::decompose(codepoint) {
            Some(Decomposed::Singleton(a)) => codepoint_covered(coverage, a),
            Some(Decomposed::Pair(a, b)) => {
                codepoint_covered(coverage, a) && codepoint_covered(coverage, b)
            }
            None => false,
        }
}

fn adjacent_coverage(
    coverage: &IntSet<u32>,
    cell: &str,
) -> bool {
    let mut chars = cell.chars();
    while let Some(ch) = chars.next() {
        if DefaultIgnorableCodePoint::for_char(ch) || ch.is_control() {
            continue;
        }
        let mut composed = u32::from(ch);
        let mut lookahead = chars.clone();
        let mut found_composition = false;
        // Hangul can compose L + V + T without a glyph for the intermediate LV.
        while let Some(next) = lookahead.next() {
            let Some(pair) = harfrust::unicode::compose(composed, next.into()) else {
                break;
            };
            composed = pair;
            if coverage.contains(composed) {
                chars = lookahead.clone();
                found_composition = true;
            }
        }
        if !found_composition && !codepoint_covered(coverage, ch.into()) {
            return false;
        }
    }
    true
}

fn recomposed_mark_coverage(
    coverage: &IntSet<u32>,
    cell: &str,
) -> bool {
    use harfrust::unicode::combining_class;
    use harfrust::unicode::compose;

    let mut chars = cell.chars().peekable();
    let mut marks = Vec::new();
    while let Some(ch) = chars.next() {
        if DefaultIgnorableCodePoint::for_char(ch) || ch.is_control() {
            continue;
        }
        let mut starter = u32::from(ch);
        if combining_class(starter) == 0 {
            while let Some(mark) = chars.next_if(|&ch| combining_class(ch.into()) != 0) {
                let codepoint = u32::from(mark);
                marks.push((combining_class(codepoint), codepoint));
            }
            marks.sort_by_key(|&(class, _)| class);

            // Harfrust can compose with the starter across a retained mark
            // of lower combining class. A mark of the same class blocks it.
            let mut retained_class = 0;
            for (class, mark) in marks.drain(..) {
                if retained_class < class
                    && let Some(composed) = compose(starter, mark)
                    && coverage.contains(composed)
                {
                    starter = composed;
                } else if codepoint_covered(coverage, mark) {
                    retained_class = class;
                } else {
                    return false;
                }
            }
        }
        if !codepoint_covered(coverage, starter) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_font_coverage_accepts_hangul_composed_in_two_steps() {
        let jamo = "\u{1100}\u{1161}\u{11a8}";
        let mut coverage = IntSet::empty();
        coverage.insert(0xac01);
        coverage.insert(u32::from('a'));
        assert!(cluster_covered(&coverage, jamo));
        assert!(cluster_covered(&coverage, "\u{1100}\u{1161}\u{11a8}a"));
        assert!(!cluster_covered(&coverage, "\u{1100}\u{1161}"));
        assert!(!cluster_covered(&coverage, "\u{1100}\u{1161}\u{11a8}b"));

        coverage.remove(0xac01);
        coverage.insert(0xac00);
        coverage.insert(0x11a8);
        assert!(cluster_covered(&coverage, jamo));
    }

    #[test]
    fn system_font_coverage_can_compose_across_a_retained_mark() {
        let mut coverage = IntSet::empty();
        for ch in [
            'a', '\u{00e1}', '\u{0327}', '\u{0323}', '\u{0315}', '\u{0304}',
        ] {
            coverage.insert(ch.into());
        }
        assert!(cluster_covered(&coverage, "a\u{0327}\u{0301}"));
        assert!(cluster_covered(&coverage, "a\u{0323}\u{0301}"));
        assert!(cluster_covered(&coverage, "a\u{0315}\u{0301}"));
        assert!(!cluster_covered(&coverage, "a\u{0304}\u{0301}"));
        assert!(!cluster_covered(&coverage, "a\u{034f}\u{0301}"));

        coverage.remove('\u{0327}'.into());
        assert!(!cluster_covered(&coverage, "a\u{0327}\u{0301}"));
    }

    #[test]
    fn missing_system_coverage_is_bounded_and_tracks_the_font_context() {
        let first = FontSetId::default();
        let second = FontSetId::default();
        let mut missing = MissingSystemCoverage::default();
        missing.prepare(first, 1);
        for i in 0..1025 {
            missing.record(&SmolStr::new(format!("a{i}")), false);
        }
        let key = (SmolStr::new("a1024"), false);
        assert_eq!(missing.clusters.len(), 1);
        assert!(missing.clusters.contains(&key));
        missing.prepare(first, 1);
        assert!(missing.clusters.contains(&key));
        missing.prepare(first, 2);
        assert!(missing.clusters.is_empty());
        missing.record(&key.0, key.1);
        missing.prepare(second, 2);
        assert!(missing.clusters.is_empty());
    }
}

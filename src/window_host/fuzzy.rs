use nucleo_matcher::Config;
use nucleo_matcher::Matcher;
use nucleo_matcher::Utf32Str;
use nucleo_matcher::pattern::AtomKind;
use nucleo_matcher::pattern::CaseMatching;
use nucleo_matcher::pattern::Normalization;
use nucleo_matcher::pattern::Pattern;

pub(super) struct FuzzyScorer {
    pattern: Pattern,
    matcher: Matcher,
    buf: Vec<char>,
}

impl FuzzyScorer {
    pub(super) fn new() -> Self {
        let mut config = Config::DEFAULT;
        config.prefer_prefix = true;
        Self {
            pattern: Pattern::default(),
            matcher: Matcher::new(config),
            buf: Vec::new(),
        }
    }

    pub(super) fn set_query(
        &mut self,
        query: &str,
    ) {
        // Shell commands can contain punctuation that reparse treats as
        // search operators. Keep matching those queries as literal words.
        if query.contains(['!', '^', '\'', '$']) {
            self.pattern = Pattern::new(
                query,
                CaseMatching::Ignore,
                Normalization::Smart,
                AtomKind::Fuzzy,
            );
        } else {
            self.pattern
                .reparse(query, CaseMatching::Ignore, Normalization::Smart);
        }
    }

    pub(super) fn score(
        &mut self,
        text: &str,
    ) -> Option<u32> {
        self.pattern
            .score(Utf32Str::new(text, &mut self.buf), &mut self.matcher)
    }
}

#[cfg(test)]
#[test]
fn reparsing_keeps_shell_punctuation_literal() {
    let mut scorer = FuzzyScorer::new();
    scorer.set_query("!echo");
    assert!(scorer.score("!echo /work").is_some());
    assert!(scorer.score("echo /work").is_none());
    scorer.set_query("echo");
    assert!(scorer.score("echo /work").is_some());
}

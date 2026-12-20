//! An ordered list of regex replacement rules with a `RegexSet` prefilter.
//!
//! Most names match none or only a few of the formatting rules,
//! so one scan with the set finds the rules worth running instead of running every regex on its own.
//! The rules still apply in their written order, with the same result as running each one in turn.

use std::borrow::Cow;

use regex::{Regex, RegexSet};

/// Regex replacement rules applied in order, skipping the rules that cannot match.
pub struct RegexRules {
    set: RegexSet,
    rules: Vec<RegexRule>,
}

/// One regex and the replacement it applies.
struct RegexRule {
    regex: Regex,
    replacement: &'static str,
}

impl RegexRules {
    /// Compile the rules from their patterns and replacements, in the order they apply.
    ///
    /// # Panics
    ///
    /// Panics if a pattern does not compile, since the rules are fixed tables in the source.
    #[must_use]
    pub fn new(rules: &[(&str, &'static str)]) -> Self {
        let set = RegexSet::new(rules.iter().map(|(pattern, _)| pattern)).expect("Failed to compile regex rule set");
        let rules = rules
            .iter()
            .map(|(pattern, replacement)| RegexRule {
                regex: Regex::new(pattern).expect("Failed to compile regex rule"),
                replacement,
            })
            .collect();
        Self { set, rules }
    }

    /// Apply every rule in order to the text, returning true if the text changed.
    ///
    /// The set finds the rules that match the current text.
    /// After a rule changes the text, the set scans it again,
    /// since the change can make a later rule match or stop matching.
    pub fn apply(&self, text: &mut String) -> bool {
        let mut matches = self.set.matches(text);
        if !matches.matched_any() {
            return false;
        }
        let mut changed = false;
        for (index, rule) in self.rules.iter().enumerate() {
            if !matches.matched(index) {
                continue;
            }
            if let Cow::Owned(replaced) = rule.regex.replace_all(text, rule.replacement)
                && replaced != *text
            {
                *text = replaced;
                changed = true;
                matches = self.set.matches(text);
            }
        }
        changed
    }

    /// Apply every rule in turn without the prefilter.
    ///
    /// Tests and benchmarks compare the prefiltered result and speed against this.
    pub fn apply_sequentially(&self, text: &mut String) -> bool {
        let mut changed = false;
        for rule in &self.rules {
            if let Cow::Owned(replaced) = rule.regex.replace_all(text, rule.replacement)
                && replaced != *text
            {
                *text = replaced;
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod test_regex_rules {
    use super::*;

    /// Apply the rules both ways and assert they give the same text and change report.
    fn assert_same_as_sequential(rules: &RegexRules, input: &str) -> String {
        let mut prefiltered = input.to_string();
        let mut sequential = input.to_string();
        let prefiltered_changed = rules.apply(&mut prefiltered);
        let sequential_changed = rules.apply_sequentially(&mut sequential);
        assert_eq!(prefiltered, sequential, "input {input:?}");
        assert_eq!(prefiltered_changed, sequential_changed, "input {input:?}");
        prefiltered
    }

    #[test]
    fn text_matching_no_rule_is_unchanged() {
        let rules = RegexRules::new(&[(r"a+", "b")]);
        let mut text = String::from("xyz");
        assert!(!rules.apply(&mut text));
        assert_eq!(text, "xyz");
    }

    #[test]
    fn rules_apply_in_order() {
        let rules = RegexRules::new(&[(r"a", "b"), (r"b", "c")]);
        assert_eq!(assert_same_as_sequential(&rules, "a"), "c");
    }

    #[test]
    fn a_rule_matching_only_after_an_earlier_rule_applies() {
        let rules = RegexRules::new(&[(r"x", "ab"), (r"ab", "done")]);
        assert_eq!(assert_same_as_sequential(&rules, "x"), "done");
    }

    #[test]
    fn a_rule_that_stops_matching_after_an_earlier_rule_is_skipped() {
        let rules = RegexRules::new(&[(r"ab", "x"), (r"b", "y")]);
        assert_eq!(assert_same_as_sequential(&rules, "ab"), "x");
    }

    #[test]
    fn an_earlier_rule_is_not_applied_again() {
        let rules = RegexRules::new(&[(r"c", "d"), (r"a", "c")]);
        assert_eq!(assert_same_as_sequential(&rules, "a"), "c");
    }

    #[test]
    fn replacement_equal_to_the_match_reports_no_change() {
        let rules = RegexRules::new(&[(r"(?i)www\.", "www.")]);
        let mut text = String::from("www.example");
        assert!(!rules.apply(&mut text));
        let mut upper = String::from("WWW.example");
        assert!(rules.apply(&mut upper));
        assert_eq!(upper, "www.example");
    }

    #[test]
    fn non_ascii_text_matches_unicode_word_boundaries() {
        let rules = RegexRules::new(&[(r"(?i)\bDj\b", "DJ"), (r"(?i)\bIm\b", "I'm")]);
        assert_eq!(
            assert_same_as_sequential(&rules, "Beyoncé Dj Im Öl"),
            "Beyoncé DJ I'm Öl"
        );
        assert_eq!(assert_same_as_sequential(&rules, "ÖDj Imé"), "ÖDj Imé");
    }
}

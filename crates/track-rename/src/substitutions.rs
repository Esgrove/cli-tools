//! Ordered lists of literal and regex replacement rules with a prefilter.
//!
//! Most names match none or only a few of the formatting rules,
//! so one scan finds the rules worth running instead of running every rule on its own.
//! Literal rules scan with an Aho-Corasick automaton and regex rules with a `RegexSet`.
//! The rules still apply in their written order, with the same result as running each one in turn.

use std::borrow::Cow;

use aho_corasick::AhoCorasick;
use regex::{Regex, RegexSet};

/// Literal replacement rules applied in order, skipping the rules whose pattern is not in the text.
pub struct LiteralRules {
    automaton: AhoCorasick,
    rules: Vec<LiteralRule>,
}

/// Regex replacement rules applied in order, skipping the rules that cannot match.
pub struct RegexRules {
    set: RegexSet,
    rules: Vec<RegexRule>,
}

/// One literal pattern and the text that replaces it.
struct LiteralRule {
    pattern: &'static str,
    replacement: &'static str,
}

/// One regex and the replacement it applies.
struct RegexRule {
    regex: Regex,
    replacement: &'static str,
}

impl LiteralRules {
    /// The most rules one list can hold, since the patterns found in a text are kept as bits of a `u64`.
    pub const MAX_RULES: usize = 64;

    /// Build the rules from their patterns and replacements, in the order they apply.
    ///
    /// # Panics
    ///
    /// Panics if there are more than `MAX_RULES` rules or a pattern is empty,
    /// since the rules are fixed tables in the source.
    #[must_use]
    pub fn new(rules: &[(&'static str, &'static str)]) -> Self {
        assert!(
            rules.len() <= Self::MAX_RULES,
            "Too many literal rules: {}",
            rules.len()
        );
        assert!(
            rules.iter().all(|(pattern, _)| !pattern.is_empty()),
            "Empty literal rule pattern"
        );
        let automaton =
            AhoCorasick::new(rules.iter().map(|(pattern, _)| pattern)).expect("Failed to build literal rule automaton");
        let rules = rules
            .iter()
            .map(|&(pattern, replacement)| LiteralRule { pattern, replacement })
            .collect();
        Self { automaton, rules }
    }

    /// Apply every rule in order to the text, returning true if the text changed.
    ///
    /// One scan finds the patterns in the current text.
    /// After a rule changes the text, it is scanned again,
    /// since the change can add a later pattern or remove one.
    pub fn apply(&self, text: &mut String) -> bool {
        let mut found = self.find_patterns(text);
        let mut changed = false;
        for (index, rule) in self.rules.iter().enumerate() {
            if found >> index & 1 == 0 {
                continue;
            }
            let replaced = text.replace(rule.pattern, rule.replacement);
            if replaced != *text {
                *text = replaced;
                changed = true;
                found = self.find_patterns(text);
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
            if text.contains(rule.pattern) {
                let replaced = text.replace(rule.pattern, rule.replacement);
                if replaced != *text {
                    *text = replaced;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Return the indexes of the patterns found in the text as bits.
    fn find_patterns(&self, text: &str) -> u64 {
        self.automaton
            .find_overlapping_iter(text)
            .fold(0, |found, found_match| found | 1 << found_match.pattern().as_usize())
    }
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
mod test_literal_rules {
    use super::*;

    /// Apply the rules both ways and assert they give the same text and change report.
    fn assert_same_as_sequential(rules: &LiteralRules, input: &str) -> String {
        let mut prefiltered = input.to_string();
        let mut sequential = input.to_string();
        let prefiltered_changed = rules.apply(&mut prefiltered);
        let sequential_changed = rules.apply_sequentially(&mut sequential);
        assert_eq!(prefiltered, sequential, "input {input:?}");
        assert_eq!(prefiltered_changed, sequential_changed, "input {input:?}");
        prefiltered
    }

    #[test]
    fn text_without_a_pattern_is_unchanged() {
        let rules = LiteralRules::new(&[("a", "b")]);
        let mut text = String::from("xyz");
        assert!(!rules.apply(&mut text));
        assert_eq!(text, "xyz");
    }

    #[test]
    fn rules_apply_in_order() {
        let rules = LiteralRules::new(&[("a", "b"), ("b", "c")]);
        assert_eq!(assert_same_as_sequential(&rules, "a"), "c");
    }

    #[test]
    fn a_pattern_created_by_an_earlier_rule_is_replaced() {
        let rules = LiteralRules::new(&[("x", "a b"), (" b", "done")]);
        assert_eq!(assert_same_as_sequential(&rules, "x"), "adone");
    }

    #[test]
    fn a_pattern_removed_by_an_earlier_rule_is_skipped() {
        let rules = LiteralRules::new(&[("ab", "x"), ("b", "y")]);
        assert_eq!(assert_same_as_sequential(&rules, "ab"), "x");
    }

    #[test]
    fn overlapping_patterns_are_all_found() {
        let rules = LiteralRules::new(&[(") - (", " "), (" - (", " ("), ("- ", "")]);
        assert_eq!(assert_same_as_sequential(&rules, "A) - (B - (C - D"), "A B (C D");
    }

    #[test]
    fn non_ascii_patterns_are_replaced() {
        let rules = LiteralRules::new(&[("o\u{a8}", "\u{f6}"), ("\u{2013}", "-")]);
        assert_eq!(
            assert_same_as_sequential(&rules, "Bjo\u{a8}rk \u{2013} Song"),
            "Bj\u{f6}rk - Song"
        );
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

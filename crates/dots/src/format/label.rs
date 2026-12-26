//! Matching a directory label against the start or the end of a file name.
//!
//! A label such as `Something.Second` matches the file name spellings `Something`, `SomethingSecond`,
//! and `something second`, ignoring case and separators.
//! Only whole tokens of the label match at the edges of the name, so `Somethings` does not match `Something`.
//! The matchers return byte offsets into the file name, so the rest of the name is kept as written.

use std::ops::Range;

/// Separators that split a label or file name into tokens.
const LABEL_SEPARATORS: [char; 4] = ['.', ' ', '_', '-'];

/// Replace the leading part of `name` that matches the start or the end of `label` with the full label.
///
/// Returns `None` when `name` does not begin with a token run of `label`.
/// Label fragments that directly repeat the match are dropped as well,
/// so `SomethingSecond.Something.Second.1` and `Something.Second.Something.1` both become `Something.Second.1`.
pub(super) fn replace_leading_label(name: &str, label: &str) -> Option<String> {
    let mut matched_end = leading_label_match_end(name, label)?;
    while let Some(repeat_end) = repeated_label_end_after(name, matched_end, label) {
        matched_end = repeat_end;
    }
    Some(format!("{label}{}", name.get(matched_end..).unwrap_or_default()))
}

/// Replace the trailing part of `name` that matches the start or the end of `label` with the full label.
///
/// The matched tail must start at a token boundary and reach the end of the name.
/// Returns `None` when no such tail exists.
pub(super) fn replace_trailing_label(name: &str, label: &str) -> Option<String> {
    let candidates = label_candidates(label);
    for start in token_starts(name) {
        let Some(tail) = name.get(start..) else {
            continue;
        };
        let matches_tail = candidates
            .iter()
            .any(|candidate| match_candidate_prefix(tail, candidate) == Some(tail.len()));
        if matches_tail {
            return Some(format!("{}{label}", name.get(..start).unwrap_or_default()));
        }
    }
    None
}

/// Byte range of the first whole token run in `name` that spells the full `label`.
pub(super) fn find_label(name: &str, label: &str) -> Option<Range<usize>> {
    token_starts(name).find_map(|token_start| {
        let tail = name.get(token_start..)?;
        // Consecutive separators have empty tokens between them, which the match would otherwise include.
        if tail.starts_with(is_label_separator) {
            return None;
        }
        match_candidate_prefix(tail, label).map(|length| token_start..token_start + length)
    })
}

/// Whether a character separates tokens in a label or file name.
fn is_label_separator(character: char) -> bool {
    LABEL_SEPARATORS.contains(&character)
}

/// Lowercase characters of `text` that are not separators, each with the byte offset just after its source character.
///
/// Characters whose lowercase form has several characters yield each of them with the same offset.
fn label_key_characters(text: &str) -> impl Iterator<Item = (char, usize)> + '_ {
    text.char_indices()
        .filter(|(_, character)| !is_label_separator(*character))
        .flat_map(|(index, character)| {
            let end = index + character.len_utf8();
            character.to_lowercase().map(move |lowercase| (lowercase, end))
        })
}

/// Every prefix and suffix of `label` that starts or ends at a token boundary, including the full label.
fn label_candidates(label: &str) -> Vec<&str> {
    let separator_indices: Vec<usize> = label
        .char_indices()
        .filter(|(_, character)| is_label_separator(*character))
        .map(|(index, _)| index)
        .collect();

    // The full label is the only prefix that ends at the label end, so it is not repeated as a suffix.
    let prefix_ends = separator_indices.iter().copied().chain(std::iter::once(label.len()));
    let suffix_starts = separator_indices.iter().map(|index| index + 1);

    prefix_ends
        .filter_map(|end| label.get(..end))
        .chain(suffix_starts.filter_map(|start| label.get(start..)))
        .filter(|candidate| !candidate.chars().all(is_label_separator))
        .collect()
}

/// Byte offset where `candidate` ends when `text` begins with it, ignoring case and separators.
///
/// The match must end at a separator or at the end of `text`, so a partial token does not match.
fn match_candidate_prefix(text: &str, candidate: &str) -> Option<usize> {
    if candidate.chars().all(is_label_separator) {
        return None;
    }
    let mut text_keys = label_key_characters(text);
    let mut matched_end = 0;
    for (expected, _) in label_key_characters(candidate) {
        let (actual, end) = text_keys.next()?;
        if actual != expected {
            return None;
        }
        matched_end = end;
    }
    match text.get(matched_end..)?.chars().next() {
        Some(next) if !is_label_separator(next) => None,
        _ => Some(matched_end),
    }
}

/// Longest match of any token-aligned part of `label` at the start of `name`.
fn leading_label_match_end(name: &str, label: &str) -> Option<usize> {
    label_candidates(label)
        .into_iter()
        .filter_map(|candidate| match_candidate_prefix(name, candidate))
        .max()
}

/// Byte offset where a label fragment repeated directly after `offset` ends, skipping any separators first.
fn repeated_label_end_after(name: &str, offset: usize, label: &str) -> Option<usize> {
    let rest = name.get(offset..)?;
    let trimmed = rest.trim_start_matches(is_label_separator);
    let skipped = rest.len() - trimmed.len();
    leading_label_match_end(trimmed, label).map(|end| offset + skipped + end)
}

/// Byte offsets where a token starts in `name`, beginning with the start of the name.
fn token_starts(name: &str) -> impl Iterator<Item = usize> + '_ {
    std::iter::once(0).chain(
        name.char_indices()
            .filter(|(_, character)| is_label_separator(*character))
            .map(|(index, character)| index + character.len_utf8()),
    )
}

#[cfg(test)]
mod test_label_matching {
    use super::*;

    #[test]
    fn candidate_must_end_at_a_separator() {
        assert_eq!(match_candidate_prefix("Something.1", "Something"), Some(9));
        assert_eq!(match_candidate_prefix("Something", "Something"), Some(9));
        assert_eq!(match_candidate_prefix("Somethings.1", "Something"), None);
        assert_eq!(match_candidate_prefix("Some.1", "Something"), None);
    }

    #[test]
    fn candidate_ignores_case_and_separators_inside_the_name() {
        assert_eq!(
            match_candidate_prefix("SomethingSecond.1", "Something.Second"),
            Some(15)
        );
        assert_eq!(
            match_candidate_prefix("something second 1", "Something.Second"),
            Some(16)
        );
        assert_eq!(match_candidate_prefix("SOME.THING.1", "Something"), Some(10));
    }

    #[test]
    fn empty_or_separator_only_candidates_never_match() {
        assert_eq!(match_candidate_prefix(".1", ""), None);
        assert_eq!(match_candidate_prefix(".1", "."), None);
    }

    #[test]
    fn label_candidates_are_token_aligned_prefixes_and_suffixes() {
        let mut candidates = label_candidates("A.B.C");
        candidates.sort_unstable();
        assert_eq!(candidates, vec!["A", "A.B", "A.B.C", "B.C", "C"]);
    }

    #[test]
    fn label_candidates_of_a_single_token_is_the_label() {
        assert_eq!(label_candidates("Something"), vec!["Something"]);
    }

    #[test]
    fn leading_replacement_keeps_the_rest_of_the_name() {
        assert_eq!(
            replace_leading_label("Something.1", "Something.Second").as_deref(),
            Some("Something.Second.1")
        );
        assert_eq!(
            replace_leading_label("Second.Chance", "Something.Second").as_deref(),
            Some("Something.Second.Chance")
        );
    }

    #[test]
    fn leading_replacement_drops_repeated_labels_in_any_spelling() {
        assert_eq!(
            replace_leading_label("SomethingSecond.Something.Second.1", "Something.Second").as_deref(),
            Some("Something.Second.1")
        );
        assert_eq!(
            replace_leading_label("Something.Something.Second.1", "Something.Second").as_deref(),
            Some("Something.Second.1")
        );
    }

    #[test]
    fn a_label_is_found_only_as_whole_tokens() {
        assert_eq!(find_label("Modern.Artists.Art.Talk", "Art"), Some(15..18));
        assert_eq!(find_label("Art", "Art"), Some(0..3));
        assert_eq!(find_label("Clip..something_SECOND.1", "Something.Second"), Some(6..22));
        assert_eq!(find_label("Modern.Artists.Smart", "Art"), None);
        assert_eq!(find_label("", "Art"), None);
        assert_eq!(find_label("a..b", "."), None);
    }

    #[test]
    fn leading_replacement_returns_none_without_a_token_match() {
        assert_eq!(replace_leading_label("Other.1", "Something.Second"), None);
        assert_eq!(replace_leading_label("Somethingsecondary.1", "Something.Second"), None);
    }

    #[test]
    fn trailing_replacement_matches_a_whole_tail() {
        assert_eq!(
            replace_trailing_label("1.SomethingSecond", "Something.Second").as_deref(),
            Some("1.Something.Second")
        );
        assert_eq!(
            replace_trailing_label("1.Second", "Something.Second").as_deref(),
            Some("1.Something.Second")
        );
        assert_eq!(
            replace_trailing_label("1.Something", "Something.Second").as_deref(),
            Some("1.Something.Second")
        );
    }

    #[test]
    fn trailing_replacement_requires_a_token_boundary_and_the_end_of_the_name() {
        assert_eq!(replace_trailing_label("1.Somethings", "Something.Second"), None);
        assert_eq!(replace_trailing_label("MySecond", "Something.Second"), None);
        assert_eq!(replace_trailing_label("Something.1", "Something.Second"), None);
    }
}

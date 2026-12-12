//! Filename prefix stripping and the duplicate name normalization shared by dupefind and filefind.
//!
//! `normalize_stem` removes resolution and codec tags so that different releases of the same video share one key,
//! and `strip_ignored_prefixes` removes configured dot delimited prefixes before matching.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

use crate::{RE_RESOLUTION, collapse_repeated_separators};

/// Common codec patterns removed during normalization.
pub const CODEC_PATTERNS: &[&str] = &["x264", "x265", "h264", "h265", "hevc", "av1", "avc", "vp9"];

/// Codec tags without a digit, which a stem without digits can still hold.
const LETTER_CODEC_TAGS: &[&str] = &["hevc", "avc"];

/// Substrings one of which every codec tag with a digit contains, including the dotted `h.264` and `h.265` forms.
const DIGIT_CODEC_MARKERS: &[&str] = &["264", "265", "av1", "vp9"];

/// Bytes that `collapse_repeated_separators` collapses and trims in ASCII text.
const SEPARATOR_BYTES: &[u8] = b".-_ \t\n\x0b\x0c\r";

/// Regex matching codec patterns (including `h.264`/`h.265`) removed during normalization.
static RE_CODEC: LazyLock<Regex> = LazyLock::new(|| {
    let pattern = format!(r"(?i)\b({}|h\.264|h\.265)\b", CODEC_PATTERNS.join("|"));
    Regex::new(&pattern).expect("Invalid codec regex")
});

/// Regex matching an optional `vertical.` prefix directly preceding a resolution token.
static RE_VERTICAL_RESOLUTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bvertical[.\-_\s]+(\d{3,4}p|\d{3,4}x\d{3,4})\b").expect("Invalid vertical resolution regex")
});

/// Strip configured dot delimited prefixes from the start of a filename or stem.
///
/// Matching ignores case and is repeated, so multiple configured prefixes can be removed.
/// Prefixes only match complete dot delimited components.
#[must_use]
pub fn strip_ignored_prefixes<'a>(value: &'a str, prefix_ignores: &[String]) -> &'a str {
    let mut result = value;

    loop {
        let matching_remainder = prefix_ignores.iter().find_map(|prefix| {
            if prefix.is_empty() {
                return None;
            }

            let part_count = prefix.bytes().filter(|byte| *byte == b'.').count() + 1;
            let mut value_parts = result.splitn(part_count + 1, '.');
            let matches = prefix.split('.').all(|expected| {
                value_parts
                    .next()
                    .is_some_and(|actual| equals_ignoring_case(actual, expected))
            });
            matches.then(|| value_parts.next()).flatten()
        });

        let Some(remainder) = matching_remainder else {
            break;
        };
        result = remainder;
    }

    result
}

/// Normalize a file stem by removing resolution and codec patterns.
///
/// Converts to lowercase, strips resolution and codec tags, then cleans up repeated separators.
/// Trimming separators can expose a tag that an underscore hid from the word boundary, as in "_x265.movie",
/// so the removal repeats until nothing changes, which keeps the result the same for every spelling.
/// Falls back to the lowercased original stem if normalization would produce an empty string.
/// A stem without the shape of a resolution tag and without a codec name skips the tag regexes
/// and only has its separators cleaned.
/// `normalize_stem_cow` returns the same text without allocating when nothing changes.
#[must_use]
pub fn normalize_stem(stem: &str) -> String {
    normalize_stem_cow(stem).into_owned()
}

/// Normalize a file stem like `normalize_stem`, borrowing the input when it is already normalized.
///
/// A lowercase stem without tags and without separators to clean is returned without allocating,
/// which makes normalizing many already clean names, such as every stem of a file index, cheap.
#[must_use]
pub fn normalize_stem_cow(stem: &str) -> Cow<'_, str> {
    let lowercase = lowercase_cow(stem);
    if !may_contain_tags(&lowercase) {
        if has_clean_separators(&lowercase) {
            return lowercase;
        }
        let collapsed = collapse_repeated_separators(&lowercase);
        return if collapsed.is_empty() {
            lowercase
        } else {
            Cow::Owned(collapsed)
        };
    }
    let mut normalized = remove_tags(&lowercase);
    if normalized.is_empty() {
        return lowercase;
    }
    // A pass that changes nothing has reached the fixpoint, so the loop would only repeat it.
    if normalized == lowercase {
        return lowercase;
    }
    // Every pass that changes the text makes it shorter, so this ends.
    loop {
        let next = remove_tags(&normalized);
        if next == normalized || next.is_empty() {
            return Cow::Owned(normalized);
        }
        normalized = next;
    }
}

/// Whether lowercase text could hold a resolution or codec tag.
///
/// A resolution tag is a run of three or four digits followed by "p" or "x",
/// and every codec tag is one of `LETTER_CODEC_TAGS` or contains one of `DIGIT_CODEC_MARKERS`.
/// The regexes match Unicode digits, so text with any non-ASCII numeric character always counts.
fn may_contain_tags(lowercase: &str) -> bool {
    if LETTER_CODEC_TAGS.iter().any(|tag| lowercase.contains(tag)) {
        return true;
    }
    if !lowercase.is_ascii()
        && lowercase
            .chars()
            .any(|character| !character.is_ascii() && character.is_numeric())
    {
        return true;
    }
    let bytes = lowercase.as_bytes();
    if !bytes.iter().any(u8::is_ascii_digit) {
        return false;
    }
    DIGIT_CODEC_MARKERS.iter().any(|marker| lowercase.contains(marker)) || has_resolution_shape(bytes)
}

/// Lowercase text, borrowing it when it has no uppercase characters.
fn lowercase_cow(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        if text.bytes().any(|byte| byte.is_ascii_uppercase()) {
            Cow::Owned(text.to_ascii_lowercase())
        } else {
            Cow::Borrowed(text)
        }
    } else {
        let lowercase = text.to_lowercase();
        if lowercase == text {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(lowercase)
        }
    }
}

/// Whether `collapse_repeated_separators` would return ASCII text unchanged.
///
/// That holds when the text neither starts nor ends with a separator and has no two separators in a row.
/// Other text returns false, so the caller collapses it.
fn has_clean_separators(text: &str) -> bool {
    let bytes = text.as_bytes();
    if !text.is_ascii() {
        return false;
    }
    let is_separator = |byte: &u8| SEPARATOR_BYTES.contains(byte);
    if bytes.first().is_some_and(is_separator) || bytes.last().is_some_and(is_separator) {
        return false;
    }
    !bytes
        .windows(2)
        .any(|pair| pair.iter().all(|byte| SEPARATOR_BYTES.contains(byte)))
}

/// Whether the bytes hold a run of three or four ASCII digits directly followed by "p" or "x".
fn has_resolution_shape(bytes: &[u8]) -> bool {
    let mut run_length = 0_usize;
    for &byte in bytes {
        if byte.is_ascii_digit() {
            run_length += 1;
            continue;
        }
        if matches!(run_length, 3 | 4) && matches!(byte, b'p' | b'x') {
            return true;
        }
        run_length = 0;
    }
    false
}

/// Whether the texts are equal once both are lowercased, without allocating the lowercase forms.
fn equals_ignoring_case(left: &str, right: &str) -> bool {
    if left.is_ascii() && right.is_ascii() {
        return left.eq_ignore_ascii_case(right);
    }
    left.chars()
        .flat_map(char::to_lowercase)
        .eq(right.chars().flat_map(char::to_lowercase))
}

/// Remove resolution (including `vertical.` prefixes) and codec tags from lowercase text.
fn remove_tags(text: &str) -> String {
    let without_vertical_res = RE_VERTICAL_RESOLUTION.replace_all(text, "");
    let without_resolution = RE_RESOLUTION.replace_all(&without_vertical_res, "");
    let without_codec = RE_CODEC.replace_all(&without_resolution, "");
    collapse_repeated_separators(&without_codec)
}

#[cfg(test)]
mod test_strip_ignored_prefixes {
    use super::*;

    #[test]
    fn strips_repeated_prefixes_case_insensitively() {
        let prefixes = vec!["first".to_string(), "second".to_string()];

        let stripped = strip_ignored_prefixes("FIRST.Second.Movie.Name", &prefixes);

        assert_eq!(stripped, "Movie.Name");
    }

    #[test]
    fn strips_prefixes_containing_multiple_dot_delimited_parts() {
        let prefixes = vec!["other.prefix".to_string()];

        assert_eq!(
            strip_ignored_prefixes("Other.Prefix.Movie.Name", &prefixes),
            "Movie.Name"
        );
    }

    #[test]
    fn requires_a_complete_dot_delimited_prefix() {
        let prefixes = vec!["pre".to_string()];

        assert_eq!(strip_ignored_prefixes("prefix.movie", &prefixes), "prefix.movie");
    }

    #[test]
    fn handles_unicode_prefix_lengths_without_panicking() {
        let prefixes = vec!["é".to_string()];

        assert_eq!(strip_ignored_prefixes("€.movie", &prefixes), "€.movie");
        assert_eq!(strip_ignored_prefixes("é.movie", &prefixes), "movie");
        assert_eq!(strip_ignored_prefixes("É.movie", &prefixes), "movie");
    }

    #[test]
    fn ignores_empty_configured_prefixes() {
        let prefixes = vec![String::new(), "release".to_string()];

        assert_eq!(strip_ignored_prefixes("Release.Movie.Name", &prefixes), "Movie.Name");
    }
}

#[cfg(test)]
mod test_normalize_stem {
    use super::*;

    #[test]
    fn removes_resolution_and_codec_tags() {
        assert_eq!(normalize_stem("Movie.Name.1080p.x265"), "movie.name");
        assert_eq!(normalize_stem("Movie.Name.1920x1080.H264"), "movie.name");
    }

    #[test]
    fn cleans_and_trims_repeated_separators() {
        assert_eq!(normalize_stem("Movie....Name..1080p"), "movie.name");
        assert_eq!(normalize_stem(" movie   name "), "movie name");
        assert_eq!(normalize_stem("-movie-title-"), "movie-title");
    }

    #[test]
    fn preserves_meaningful_name_content() {
        let normalized = normalize_stem("Some.Movie.2024.1080p.x265");

        assert_eq!(normalized, "some.movie.2024");
    }

    #[test]
    fn handles_tags_case_insensitively() {
        assert_eq!(normalize_stem("VIDEO.1080P.X265"), "video");
    }

    #[test]
    fn falls_back_when_everything_is_removed() {
        assert_eq!(normalize_stem("1080p"), "1080p");
        assert_eq!(normalize_stem("X265"), "x265");
    }
}

#[cfg(test)]
mod test_normalize_stem_fixpoint {
    use super::*;

    #[test]
    fn a_tag_exposed_by_trimming_is_removed_too() {
        assert_eq!(normalize_stem("_x265.MovieMovie"), "moviemovie");
        assert_eq!(normalize_stem("_x265.Movie"), normalize_stem("x265.Movie"));
        assert_eq!(normalize_stem("-1080p.Show"), "show");
    }

    #[test]
    fn a_stem_of_only_tags_falls_back_to_the_lowercase_stem() {
        assert_eq!(normalize_stem("_x265"), "x265");
        assert_eq!(normalize_stem("x265"), "x265");
    }
}

#[cfg(test)]
mod test_normalize_stem_passes {
    use super::*;

    #[test]
    fn tagless_stem_is_only_lowercased() {
        assert_eq!(normalize_stem("Plain.Movie.Name"), "plain.movie.name");
        assert_eq!(normalize_stem("ÉCOLE Ünïcode"), "école ünïcode");
        assert_eq!(normalize_stem("plain"), "plain");
    }

    #[test]
    fn stem_that_needs_two_passes_reaches_the_fixpoint() {
        assert_eq!(normalize_stem("_x265.Movie.1080p"), "movie");
        assert_eq!(normalize_stem("_1080p_x265.Movie"), "1080p_x265.movie");
    }

    #[test]
    fn stem_that_normalizes_to_empty_keeps_the_lowercase_stem() {
        assert_eq!(normalize_stem("1080P.X265"), "1080p.x265");
        assert_eq!(normalize_stem("Vertical.1080p"), "vertical.1080p");
    }

    #[test]
    fn empty_stem_stays_empty() {
        assert_eq!(normalize_stem(""), "");
    }
}

#[cfg(test)]
mod test_normalize_stem_fast_path {
    use super::*;

    #[test]
    fn letter_only_codecs_are_still_removed() {
        assert_eq!(normalize_stem("Movie.HEVC"), "movie");
        assert_eq!(normalize_stem("Movie.AVC.Remux"), "movie.remux");
    }

    #[test]
    fn unicode_digits_still_reach_the_resolution_regex() {
        let arabic_indic_resolution = "Movie.\u{0661}\u{0660}\u{0668}\u{0660}p";

        assert_eq!(normalize_stem(arabic_indic_resolution), "movie");
    }

    #[test]
    fn separators_of_a_tagless_stem_are_collapsed() {
        assert_eq!(normalize_stem("Movie..Name__Final"), "movie.name_final");
        assert_eq!(normalize_stem("..."), "...");
    }

    #[test]
    fn may_contain_tags_detects_resolution_shapes_and_codec_names() {
        assert!(may_contain_tags("movie.1080p"));
        assert!(may_contain_tags("movie.1920x1080"));
        assert!(may_contain_tags("movie.720p.final"));
        assert!(may_contain_tags("movie.hevc"));
        assert!(may_contain_tags("movie.h.264"));
        assert!(may_contain_tags("movie.av1"));
        assert!(may_contain_tags("movie.\u{0661}"));
        assert!(!may_contain_tags("plain.movie"));
        assert!(!may_contain_tags("école"));
        assert!(!may_contain_tags("movie.2024"));
        assert!(!may_contain_tags("project_00001234"));
        assert!(!may_contain_tags("img_20240101_1080"));
    }

    #[test]
    fn digits_without_a_tag_shape_only_collapse_separators() {
        assert_eq!(normalize_stem("Movie..2024"), "movie.2024");
        assert_eq!(normalize_stem("IMG_20240101_1080"), "img_20240101_1080");
        assert_eq!(normalize_stem("Show.10800p"), "show.10800p");
    }

    #[test]
    fn clean_ascii_stems_are_borrowed() {
        for stem in ["plain.movie", "some-show_s01", "movie.2024", "a"] {
            assert!(matches!(normalize_stem_cow(stem), Cow::Borrowed(_)), "{stem}");
        }
        for stem in ["Plain.Movie", ".movie", "movie-", "movie..2024", "movie.1080p"] {
            assert!(matches!(normalize_stem_cow(stem), Cow::Owned(_)), "{stem}");
        }
    }

    #[test]
    fn separator_check_matches_the_collapse() {
        for text in ["movie", "a.b-c_d", "école", ".a", "a.", "a..b", "a._b", "a b", " ", ""] {
            let unchanged = collapse_repeated_separators(text) == text;
            assert_eq!(has_clean_separators(text), text.is_ascii() && unchanged, "{text:?}");
        }
    }
}

#[cfg(test)]
mod test_strip_ignored_prefixes_borrowing {
    use super::*;

    #[test]
    fn returns_the_remainder_of_the_input() {
        let value = "Site.Watch.Movie.Name";
        let prefixes = vec!["watch".to_string(), "SITE".to_string()];

        let stripped = strip_ignored_prefixes(value, &prefixes);

        assert_eq!(stripped, "Movie.Name");
    }

    #[test]
    fn returns_the_whole_input_when_nothing_matches() {
        let prefixes = vec![String::new(), "other".to_string()];

        assert_eq!(strip_ignored_prefixes("Movie.Name", &prefixes), "Movie.Name");
        assert_eq!(strip_ignored_prefixes("", &prefixes), "");
    }

    #[test]
    fn a_prefix_equal_to_the_whole_value_is_kept() {
        let prefixes = vec!["movie".to_string()];

        assert_eq!(strip_ignored_prefixes("Movie", &prefixes), "Movie");
        assert_eq!(strip_ignored_prefixes("Movie.", &prefixes), "");
    }

    #[test]
    fn equals_ignoring_case_handles_mixed_ascii_and_unicode() {
        // Kelvin sign U+212A lowercases to ASCII 'k', so only one side is ASCII.
        assert!(equals_ignoring_case("\u{212A}", "k"));
        assert!(equals_ignoring_case("k", "\u{212A}"));
        assert!(equals_ignoring_case("\u{212A}", "K"));
        assert!(!equals_ignoring_case("ä", "a"));
    }
}

#[cfg(test)]
mod test_normalize_stem_properties {
    use proptest::prelude::*;

    use super::*;

    /// Normalize without the precheck, always running the tag regexes.
    fn normalize_with_regexes(stem: &str) -> String {
        let lowercase = stem.to_lowercase();
        let mut normalized = remove_tags(&lowercase);
        if normalized.is_empty() {
            return lowercase;
        }
        loop {
            let next = remove_tags(&normalized);
            if next == normalized || next.is_empty() {
                return normalized;
            }
            normalized = next;
        }
    }

    /// Stems built from tag fragments, digits, letters, and separators.
    fn tag_like_stem() -> impl Strategy<Value = String> {
        let fragment = prop_oneof![
            Just("1080p".to_string()),
            Just("720P".to_string()),
            Just("1920x1080".to_string()),
            Just("x265".to_string()),
            Just("H.264".to_string()),
            Just("HEVC".to_string()),
            Just("av1".to_string()),
            Just("vertical".to_string()),
            "[0-9]{1,6}[px]?",
            "[a-zA-Z]{1,6}",
            r"[.\-_ ]{1,2}",
            r"\PC{1,3}",
        ];
        prop::collection::vec(fragment, 0..8).prop_map(|parts| parts.concat())
    }

    proptest! {
        #[test]
        fn precheck_never_changes_the_result(stem in tag_like_stem()) {
            prop_assert_eq!(normalize_stem(&stem), normalize_with_regexes(&stem), "{:?}", stem);
        }

        #[test]
        fn borrowing_only_when_the_stem_is_already_normalized(stem in tag_like_stem()) {
            let normalized = normalize_stem_cow(&stem);
            if matches!(normalized, Cow::Borrowed(_)) {
                prop_assert_eq!(normalized.as_ref(), stem.as_str());
            } else if stem.is_ascii() {
                prop_assert_ne!(normalized.as_ref(), stem.as_str());
            }
            prop_assert_eq!(normalized.into_owned(), normalize_with_regexes(&stem));
        }
    }
}

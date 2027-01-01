//! Normalization rules for artist, title, album, and file name strings.
//!
//! `format_tags_for_artist_and_title` applies literal and regex substitutions
//! and the parenthesis, featured artist, and article rules in a fixed order.
//! The tag, album, and genre formatters repeat their rules until the result no longer changes,
//! so formatting an already formatted value gives the same value.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::substitutions::{LiteralRules, RegexRules};

static COMMON_SUBSTITUTES: LazyLock<LiteralRules> = LazyLock::new(|| {
    LiteralRules::new(&[
        ("\0", "/"),
        ("`", "'"),
        ("´", "'"),
        (")(", ") ("),
        (")-", ") "),
        ("()", " "),
        (") - (", ") ("),
        (" - (", " ("),
        ("(- ", "("),
        ("( - ", "("),
        (" -)", " )"),
        (" - ) ", ")"),
        (" )", ")"),
        ("( ", "("),
        (" feat. - ", " feat. "),
        (" feat.-", " feat. "),
        // A vowel followed by a separate diaeresis becomes the vowel with the diaeresis
        ("a¨", "ä"),
        ("e¨", "ë"),
        ("i¨", "ï"),
        ("o¨", "ö"),
        ("u¨", "ü"),
        ("y¨", "ÿ"),
        ("A¨", "Ä"),
        ("E¨", "Ë"),
        ("I¨", "Ï"),
        ("O¨", "Ö"),
        ("U¨", "Ü"),
        (" ,", ","),
        ("\u{FFFD}", " "),
        ("–", "-"),
        ("—", "-"),
    ])
});
static TITLE_SUBSTITUTES: LazyLock<LiteralRules> = LazyLock::new(|| {
    LiteralRules::new(&[
        ("...", " "),
        ("..", " "),
        ("(Original Mix/", "("),
        ("12\"", "12''"),
        (" (12 Version) ", " (12'' Version) "),
        ("(Inst)", "(Instrumental)"),
        (" W/Drums", " With Drums"),
        ("/Cyberkid ", " - Cyberkid "),
        ("-Dirty/Beat Junkie Sound ", " - Dirty Beat Junkie Sound "),
        ("-DirtyBeat Junkie Sound ", " - Dirty Beat Junkie Sound "),
        ("/Clean-Beat Junkie Sound ", " - Clean Beat Junkie Sound "),
        ("-Clean/Beat Junkie Sound ", " - Clean Beat Junkie Sound "),
        ("-CleanBeat Junkie Sound ", " - Clean Beat Junkie Sound "),
        ("(Clean-Beat Junkie Sound ", "(Clean Beat Junkie Sound "),
        ("(Dirty-Beat Junkie Sound ", "(Dirty Beat Junkie Sound "),
        (" Version/cyberkid ", " Version - Cyberkid "),
        ("/Beat Junkie ", " - Beat Junkie "),
        ("(Clean-", "(Clean "),
        ("(Dirty-", "(Dirty "),
    ])
});
static REGEX_COMMON_SUBSTITUTES: LazyLock<RegexRules> = LazyLock::new(|| {
    RegexRules::new(&[
        // Collapse multiple exclamation marks into one
        (r"!{2,}", "!"),
        // Remove empty parentheses
        (r"\(\s*?\)", ""),
        // Ensure a space before an opening parenthesis that does not follow another one
        (r"([^\s(])\(", "$1 ("),
        // Ensure a space after a closing parenthesis
        (r"\)([A-Za-z0-9])", ") $1"),
        // Transforms underscore-wrapped text into single-quoted text
        (r"\s_(.*?)_\s", " '$1' "),
        // Remove asterisks at the start of a word, keeping the space before them
        (r"\s\*+\b", " "),
        // Collapse whitespace runs and other whitespace characters into a single space.
        // A single plain space already is one, so matching it would only rebuild the text unchanged.
        (r"\s{2,}|[^\S ]", " "),
        // Fix casing for URL parts
        (r"(?i)\bwww\.", "www."),
        (r"(?i)\.com\b", ".com"),
    ])
});
static REGEX_SUBSTITUTES: LazyLock<RegexRules> = LazyLock::new(|| {
    RegexRules::new(&[
        // Collapse multiple periods into a single period
        (r"\.{2,}", "."),
        // Replace various opening bracket types with "("
        (r"[\[{]+", "("),
        // Replace various closing bracket types with ")"
        (r"[]}]+", ")"),
    ])
});
static REGEX_NAME_SUBSTITUTES: LazyLock<RegexRules> = LazyLock::new(|| {
    RegexRules::new(&[
        // Wraps a part number after a closing parenthesis, so "Song (Live), Pt. 2" becomes "Song (Live) (Pt. 2)"
        (r"(?i)\),\s*\(?(Pt\.\s*\d+)\)?", ") ($1)"),
        // Matches "12 Inch" or "12Inch" with optional space, case-insensitive
        (r"(?i)\b12\s?inch\b", "12''"),
        // Matches "7 Inch" or "7Inch" with optional space, case-insensitive
        (r"(?i)\b7\s?inch\b", "7''"),
        // Matches "7in", "7 in", "12in", or "12 in" only where it names a record size,
        // at the end, before a closing parenthesis or a dash, or before a word like "Mix",
        // so titles like "7 In The Morning" keep their words.
        (
            r"(?i)\b(7|12)\s?in\b(\s*(?:$|\)|-|(?:Mix|Edit|Version|Vinyl)\b))",
            "$1''$2",
        ),
        // Standardize various forms of "featuring" to "feat.".
        // A bare word without a dot at the end is a name like "Little Feat", so something must follow it.
        (r"(?i)\b(?:feat|ft|featuring)\b(?:\.|(\s*\S))", "feat.$1"),
        (r"(?i)\(\s*(?:feat|ft|featuring)\b\.?", "(feat."),
        // Standardize "w/" to "feat.", except in "w/o", which means without
        (r"(?i)\sW/(o\w|[^o])", " feat. $1"),
        // Standardize Remix
        (r"(?i)\(Rmx\)", "(Remix)"),
        (r"(?i)\bRmx\b", "Remix"),
        // Remove trademark symbols
        (r"[®™]", ""),
        // Correct name for "Missy Elliott"
        (r"(?i)\bMissy Elliot\b|\bMissy Elliot$", "Missy Elliott"),
        // Correct name for "Gang Starr"
        (r"(?i)\bGangstarr\b|\bGangstarr$", "Gang Starr"),
        // Fix capitalization for SZA
        (r"(?i)\bSza\b", "SZA"),
        // Fix spelling for "You're"
        (r"(?i)\bYoure\b", "You're"),
        // Fix spelling for "You've"
        (r"(?i)\bYouve\b", "You've"),
        // Fix spelling for "Can't"
        (r"(?i)\bCant\b", "Can't"),
        // Fix spelling for "Won't"
        (r"(?i)\bWont\b", "Won't"),
        // Fix spelling for "Don't"
        (r"(?i)\bDont\b", "Don't"),
        // Fix capitalization for "DJ"
        (r"(?i)\bDj\b", "DJ"),
        // Ensure one whitespace after "feat."
        (r"\bfeat\.([A-Za-z0-9])", "feat. $1"),
        // Drops the exclamation mark of "Dirty!",
        // so "(Dirty!)" becomes "(Dirty)" and "Song Dirty!" becomes "Song Dirty"
        (r"(?i)\bdirty!", "Dirty"),
        // Removes "Original Mix" with case-insensitivity
        (r"(?i)\(Original Mix\)", ""),
        // Removes "DJCity" and its web address with case-insensitivity, with the parentheses around them
        (r"(?i)\s*\(\s*djcity(?:\.com)?\s*\)|\bdjcity(?:\.com)?\b", ""),
        (r"(?i)\bintro - clean\b", "Clean Intro"),
        (r"(?i)\bintro - dirty\b", "Dirty Intro"),
        (r"(?i)\(clean - intro\)", "(Clean Intro)"),
        (r"(?i)\(dirty - intro\)", "(Dirty Intro)"),
        (r"(?i)\bIntro[:\s/+\-&]*outro\b", "Intro"),
        (r"(?i)\bIntro DJ Dynamite Edit\b", "DJ Dynamite Edit"),
        (r"(?i)\bAca In\b", "Acapella Intro"),
        (r"(?i)\bAca intro[:\s/+\-&]*aca outro\b", "Acapella In-Out"),
        (r"(?i)\bAcapella Intro[:\s/+\-&]*aca out\b", "Acapella In-Out"),
        (r"(?i)\bAca Out\b", "Acapella Out"),
        (r"(?i)\bAcap-In\b", "Acapella Intro"),
        (r"(?i)\bAcap - diy\b", "Acapella DIY"),
        (r"(?i)\bAcap in[:\s/+\-&]*out\b", "Acapella In-Out"),
        (r"(?i)\bAcap\b", "Acapella"),
        (r"(?i)\bAcapella[\s/+\-]*In[:\s/+\-&]*Out\b", "Acapella In-Out"),
        (r"(?i)\bAcapella[\s/+\-]*In\b", "Acapella Intro"),
        (r"(?i)\bAcapella Intro[:\s/+\-&]*Out\b", "Acapella In-Out"),
        (r"(?i)\bAcapella-Intro[:\s/+\-&]*Out\b", "Acapella In-Out"),
        (r"(?i)\bAcapella-Intro\b", "Acapella Intro"),
        (r"(?i)\bAcapella-out\b", "Acapella Out"),
    ])
});
static REGEX_FILENAME_SUBSTITUTES: LazyLock<[(Regex, &str); 2]> = LazyLock::new(|| {
    [
        // Replace characters that are not allowed in filenames with a hyphen
        (
            Regex::new(r"([\\/<>|:*?])").expect("Failed to compile filename chars regex"),
            "-",
        ),
        // Collapse multiple spaces into a single space
        (
            Regex::new(r"\s+").expect("Failed to compile filename spaces regex"),
            " ",
        ),
    ]
});
// Matches "feat." followed by any text until a dash, parenthesis, or end of string
static RE_FEAT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bfeat\. .*?( -|\(|\)|$)").expect("Failed to compile feat regex"));

// Matches the spellings of "featuring" that the name rules standardize to "feat.",
// where a null character stands for the slash that the common rules replace it with
static RE_FEAT_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:feat|ft|featuring)\b|\bw[/\x00]").expect("Failed to compile feat word regex")
});

// Matches text after a closing parenthesis until the next opening parenthesis
static RE_TEXT_AFTER_PARENTHESES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\)\s(.*?)\s\(").expect("Failed to compile text after parentheses regex"));

// Matches BPM information inside parentheses at the end of a string,
// with BPM in range 50–180 and an optional decimal.
static RE_BPM_IN_PARENTHESES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r" \(((?:5[0-9]|6[0-9]|7[0-9]|8[0-9]|9[0-9]|1[0-7][0-9]|180)(?:\.\d)?)\)$")
        .expect("Failed to compile BPM in parentheses regex")
});

// Matches BPM with an optional key, formatted within parentheses at the end of a string
static RE_BPM_WITH_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\s\(((?:5[0-9]|6[0-9]|7[0-9]|8[0-9]|9[0-9]|1[0-6][0-9]|17[0-9])(?:\s(1[0-2]|[1-9]))?[a-zA-Z])\)$")
        .expect("Failed to compile BPM with key regex")
});

// Matches BPM followed by two or three letters (likely denoting key or mode),
// formatted within parentheses at the end of a string
static RE_BPM_WITH_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:5[0-9]|6[0-9]|7[0-9]|8[0-9]|9[0-9]|1[0-6][0-9]|17[0-9])bpm\b")
        .expect("Failed to compile BPM with text regex")
});
// Matches a BPM followed by a key or the text "bpm", within parentheses at the end of a string.
// The key is a Camelot key such as "8A" or a note such as "F#m",
// so a number followed by a word, like "(99 VIP)", is kept.
static RE_BPM_WITH_TEXT_PARENTHESES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\s\((?:5[0-9]|6[0-9]|7[0-9]|8[0-9]|9[0-9]|1[0-6][0-9]|17[0-9])\s?(?:(?:1[0-2]|[1-9])[ABab]|[A-Ga-g][#b]?m?|(?i:bpm))\)$",
    )
    .expect("Failed to compile BPM with text parentheses regex")
});
// Matches a BPM followed by a key or the text "bpm" at the end of a string,
// so "Hot 97 FM" and "Route 66 VIP" are kept.
static RE_BPM_WITH_EXTRA_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:5[0-9]|6[0-9]|7[0-9]|8[0-9]|9[0-9]|1[0-6][0-9]|17[0-9])\s?(?:(?:1[0-2]|[1-9])[ABab]|[A-Ga-g][#b]?m?|(?i:bpm))$",
    )
    .expect("Failed to compile BPM with extra text regex")
});

// Matches any text within parentheses that contains a dash, separating it into two groups
static RE_DASH_IN_PARENTHESES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\((.*?) - (.*?)\)").expect("Failed to compile dash in parentheses regex"));

// Matches variations on "and" in feat artist names
static RE_FEAT_AND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i),?\s+and\s+").expect("Failed to compile feat and regex"));

// Collapse multiple spaces into a single space
static RE_MULTIPLE_SPACES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s{2,}").expect("Failed to compile multiple spaces regex"));

// Matches a run of whitespace that is not a single plain space
static RE_IRREGULAR_WHITESPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s{2,}|[^\S ]").expect("Failed to compile irregular whitespace regex"));

static RE_WWW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^www\.").expect("Failed to compile www regex"));

/// Matches the word "DJ" in any letter case.
static RE_DJ_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bdj\b").expect("Failed to compile DJ word regex"));

static RE_CHARS_AND_DOTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^([a-z]\.)+([a-z])?$").expect("Failed to compile chars and dots regex"));

static RE_DUPLICATE_PARENS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\(\s*\(([^()]*)\)\s*\)").expect("Failed to compile duplicate parentheses regex"));

static RE_TRAILING_THE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(.+),\s*The\s*$").expect("Failed to compile trailing article regex"));

/// Separator between an artist and its featured artists.
const FEAT_SEPARATOR: &str = " feat. ";

/// Delimiters that join the names of an artist list.
const ARTIST_DELIMITERS: [&str; 4] = [", ", " & ", " and ", " + "];

const FILE_EXTENSIONS: [&str; 5] = [".mp3", ".flac", ".aif", ".aiff", ".m4a"];

/// Most formatting passes to apply before giving up on reaching a stable result.
const MAX_FORMAT_PASSES: usize = 8;

/// One name of an artist list with the delimiter that joins it to the name before it.
struct ArtistPart<'artist> {
    /// The delimiter before the name, empty for the first name.
    delimiter: &'artist str,
    /// The artist name.
    name: &'artist str,
}

/// Return formatted artist and title string.
///
/// One pass of the rules can create a match for a rule that ran earlier in the same pass,
/// so the passes repeat until the result no longer changes.
/// Formatting the result again therefore gives the same result.
#[must_use]
pub fn format_tags_for_artist_and_title(artist: &str, title: &str) -> (String, String) {
    keep_emptied_title(artist, title, |artist, title| {
        let input = (artist.to_string(), title.to_string());
        format_until_stable(input, |(artist, title)| format_tags_once(artist, title))
    })
}

/// Apply the artist and title formatting rules once, without repeating them until the result is stable.
///
/// Benchmarks and tests use this to measure one pass and to check that one pass already gives a stable result.
#[must_use]
pub fn format_tags_single_pass(artist: &str, title: &str) -> (String, String) {
    keep_emptied_title(artist, title, format_tags_once)
}

/// Apply filename formatting.
pub fn format_filename(artist: &str, title: &str) -> (String, String) {
    // Replace double quotes with two single quotes
    let mut formatted_artist = artist.replace('"', "''");
    let mut formatted_title = title.replace('"', "''");

    for (regex, replacement) in REGEX_FILENAME_SUBSTITUTES.iter() {
        replace_regex(&mut formatted_artist, regex, replacement);
        replace_regex(&mut formatted_title, regex, replacement);
    }

    strip_dangling_dashes(&mut formatted_artist);
    strip_dangling_dashes(&mut formatted_title);
    (formatted_artist, formatted_title)
}

/// Apply album-specific normalization rules.
///
/// The passes repeat until the result no longer changes, like in `format_tags_for_artist_and_title`.
#[must_use]
pub fn format_album(album: &str) -> String {
    format_until_stable(album.to_string(), |album| format_album_once(album))
}

/// Collapse repeated whitespace and trim the string in place.
pub fn fix_whitespace(text: &mut String) {
    replace_regex(text, &RE_MULTIPLE_SPACES, " ");
    let trimmed = text.trim();
    if trimmed.len() != text.len() {
        *text = trimmed.to_string();
    }
}

/// Apply a formatting pass until the value no longer changes.
///
/// Stops after `MAX_FORMAT_PASSES` passes,
/// so rules that undo each other cannot loop forever.
pub(crate) fn format_until_stable<T: PartialEq>(input: T, format_once: impl Fn(&T) -> T) -> T {
    let mut formatted = input;
    for _ in 0..MAX_FORMAT_PASSES {
        let next = format_once(&formatted);
        if next == formatted {
            break;
        }
        formatted = next;
    }
    formatted
}

/// Collapse runs of the parenthesis that has more occurrences than its pair into one.
///
/// "Funk ())" becomes "Funk ()" and "Album (Deluxe))" becomes "Album (Deluxe)",
/// while balanced nesting like "Song (Edit (Remix))" is left as it is.
/// Whitespace between the repeated parentheses is removed with them.
pub(crate) fn collapse_unbalanced_parentheses(text: &mut String) {
    let open_count = text.matches('(').count();
    let close_count = text.matches(')').count();
    let repeated = match open_count.cmp(&close_count) {
        Ordering::Greater => '(',
        Ordering::Less => ')',
        Ordering::Equal => return,
    };
    let mut result = String::with_capacity(text.len());
    for character in text.chars() {
        if character == repeated && result.trim_end().ends_with(repeated) {
            result.truncate(result.trim_end().len());
            continue;
        }
        result.push(character);
    }
    if result.len() != text.len() {
        *text = result;
    }
}

/// Apply a regex replacement in place, allocating only when the pattern matches.
pub(crate) fn replace_regex(text: &mut String, regex: &Regex, replacement: &str) {
    if let Cow::Owned(replaced) = regex.replace_all(text, replacement) {
        *text = replaced;
    }
}

/// Replace a literal pattern in place, allocating only when the pattern is present.
pub(crate) fn replace_literal(text: &mut String, pattern: &str, replacement: &str) {
    if text.contains(pattern) {
        *text = text.replace(pattern, replacement);
    }
}

/// Apply one pass of the artist and title formatting rules.
fn format_tags_once(artist: &str, title: &str) -> (String, String) {
    let mut formatted_artist = artist.to_string();
    let mut formatted_title = title.to_string();

    strip_file_extensions(&mut formatted_artist);
    strip_file_extensions(&mut formatted_title);

    apply_literal_rules(&COMMON_SUBSTITUTES, &mut formatted_artist, &mut formatted_title);
    TITLE_SUBSTITUTES.apply(&mut formatted_title);
    // Convert brackets to parentheses before the spacing rules,
    // so that a bracket group gets the same spacing as a parenthesis group.
    apply_regex_rules(&REGEX_SUBSTITUTES, &mut formatted_artist, &mut formatted_title);
    apply_regex_rules(&REGEX_COMMON_SUBSTITUTES, &mut formatted_artist, &mut formatted_title);
    collapse_unbalanced_parentheses(&mut formatted_artist);
    collapse_unbalanced_parentheses(&mut formatted_title);
    apply_regex_rules(&REGEX_NAME_SUBSTITUTES, &mut formatted_artist, &mut formatted_title);

    apply_regex_rules(&REGEX_SUBSTITUTES, &mut formatted_artist, &mut formatted_title);
    clean_up_artist(&mut formatted_artist);
    strip_dangling_dashes(&mut formatted_artist);
    strip_dangling_dashes(&mut formatted_title);

    split_various_artists(&mut formatted_artist, &mut formatted_title);
    remove_duplicate_artist_from_title(&formatted_artist, &mut formatted_title);
    move_article_to_front(&mut formatted_artist);
    use_parenthesis_for_mix(&mut formatted_title);
    move_feat_from_title_to_artist(&mut formatted_artist, &mut formatted_title);
    replace_dash_in_parentheses(&mut formatted_title);
    fix_nested_parentheses(&mut formatted_title);
    wrap_text_after_parentheses(&mut formatted_title);
    remove_bpm_in_parentheses_from_end(&mut formatted_title);
    remove_unmatched_closing_parenthesis(&mut formatted_artist);
    fix_duplicate_parentheses(&mut formatted_artist);
    fix_duplicate_parentheses(&mut formatted_title);
    extract_feat_from_parentheses(&mut formatted_artist);
    balance_parenthesis(&mut formatted_title);

    clean_up_tags(&mut formatted_artist, &mut formatted_title);

    let is_abbreviation = RE_CHARS_AND_DOTS.is_match(&formatted_title);
    if is_uppercase(&formatted_title) && formatted_title.chars().count() > 10 && !is_abbreviation {
        formatted_title = titlecase_name(&formatted_title);
        // The rules write "feat." in lower case, which does not make an all-caps artist mixed case
        let artist_without_feat = formatted_artist.replace(FEAT_SEPARATOR, " ");
        if is_uppercase(&artist_without_feat) && formatted_artist.chars().count() > 8 {
            formatted_artist = titlecase_name(&formatted_artist);
        }
    } else if is_abbreviation {
        formatted_title = formatted_title.to_uppercase();
    }

    (formatted_artist, formatted_title)
}

/// Format the tags with the given function,
/// and keep the trimmed original title when the rules remove all of it, like "(Original Mix)" or "...",
/// since an empty title would lose the name of the track.
///
/// A title whose featured artists moved to the artist is left empty,
/// also when they were merged into a "feat." section that the artist already had.
/// Restoring it would add the same names again the next time the tags are formatted.
fn keep_emptied_title(
    artist: &str,
    title: &str,
    format_tags: impl Fn(&str, &str) -> (String, String),
) -> (String, String) {
    let (formatted_artist, formatted_title) = format_tags(artist, title);
    let original_title = title.trim();
    if !formatted_title.is_empty() || original_title.is_empty() {
        return (formatted_artist, formatted_title);
    }
    // The title added to the artist when the artist formats differently without it
    let has_feat = RE_FEAT_WORD.is_match(title);
    if has_feat && format_tags(artist, "").0 != formatted_artist {
        return (formatted_artist, formatted_title);
    }
    (formatted_artist, original_title.to_string())
}

/// Apply the character and spacing cleanup rules until they no longer change the artist and title.
///
/// The structural rules that run before can leave brackets, spacing, dashes, or an extension for these rules,
/// and these rules can in turn expose more of the same, like a closing parenthesis that a removed dash hid.
/// Repeating only these cheap rules gives a stable result without running every name rule again.
fn clean_up_tags(artist: &mut String, title: &mut String) {
    for _ in 0..MAX_FORMAT_PASSES {
        let artist_before = artist.clone();
        let title_before = title.clone();

        apply_regex_rules(&REGEX_SUBSTITUTES, artist, title);
        apply_regex_rules(&REGEX_COMMON_SUBSTITUTES, artist, title);
        collapse_unbalanced_parentheses(artist);
        collapse_unbalanced_parentheses(title);
        apply_literal_rules(&COMMON_SUBSTITUTES, artist, title);
        clean_up_artist(artist);
        strip_file_extensions(title);

        if *artist == artist_before && *title == title_before {
            break;
        }
    }
}

/// Apply the cleanup rules that only the artist gets.
///
/// An artist must not start with a dot, which would make the file hidden,
/// slashes between artists become commas, and closing parentheses without a pair are removed from the end.
fn clean_up_artist(artist: &mut String) {
    let trimmed = artist.trim_start_matches(|character: char| character == '.' || character.is_whitespace());
    if trimmed.len() != artist.len() {
        *artist = trimmed.to_string();
    }
    replace_literal(artist, " / ", ", ");
    remove_unmatched_closing_parenthesis(artist);
    strip_file_extensions(artist);
}

/// Apply each regex rule in order to both the artist and the title.
fn apply_regex_rules(rules: &RegexRules, artist: &mut String, title: &mut String) {
    rules.apply(artist);
    rules.apply(title);
}

/// Apply each literal rule in order to both the artist and the title.
fn apply_literal_rules(rules: &LiteralRules, artist: &mut String, title: &mut String) {
    rules.apply(artist);
    rules.apply(title);
}

/// Apply one pass of the album formatting rules.
fn format_album_once(album: &str) -> String {
    // Turn every whitespace run into a single plain space first,
    // so that the literal substitutions see the same spacing as the regex rules.
    let mut formatted_album = album.trim().to_string();
    replace_regex(&mut formatted_album, &RE_IRREGULAR_WHITESPACE, " ");

    COMMON_SUBSTITUTES.apply(&mut formatted_album);

    REGEX_COMMON_SUBSTITUTES.apply(&mut formatted_album);
    collapse_unbalanced_parentheses(&mut formatted_album);

    replace_regex(&mut formatted_album, &RE_WWW, "");
    fix_duplicate_parentheses(&mut formatted_album);
    fix_whitespace(&mut formatted_album);
    formatted_album
}

/// Return true if the text ends with the given ASCII suffix, ignoring ASCII case.
fn ends_with_ignore_ascii_case(text: &str, suffix: &str) -> bool {
    text.get(text.len().saturating_sub(suffix.len())..)
        .is_some_and(|ending| text.len() >= suffix.len() && ending.eq_ignore_ascii_case(suffix))
}

/// Remove the given ASCII suffix from the text, ignoring ASCII case.
fn strip_suffix_ignore_ascii_case(text: &mut String, suffix: &str) {
    if ends_with_ignore_ascii_case(text, suffix) {
        text.truncate(text.len() - suffix.len());
    }
}

/// Remove audio file extensions and the whitespace and dashes around them from the end of the text.
///
/// Runs before the other rules, so that suffix rules like the BPM removal see the name without the extension,
/// and again at the end, since removing a trailing bracket or space can leave an extension at the end.
fn strip_file_extensions(text: &mut String) {
    loop {
        let length = text.len();
        for extension in &FILE_EXTENSIONS {
            strip_suffix_ignore_ascii_case(text, extension);
        }
        strip_dangling_dashes(text);
        if text.len() == length {
            break;
        }
    }
}

/// Remove dashes separated by whitespace from the start and end of the text, and trim it.
///
/// A dash left at either end, such as from "Artist - " with an empty title part,
/// would make the file name "Artist - - Title" that no longer splits back into the artist and title.
/// A dash that touches a word, like in "-Isms" or "Jay-Z", is kept.
fn strip_dangling_dashes(text: &mut String) {
    let mut stripped = text.trim();
    loop {
        let shorter = stripped
            .strip_suffix(" -")
            .or_else(|| stripped.strip_prefix("- "))
            .or_else(|| (stripped == "-").then_some(""))
            .map(str::trim);
        match shorter {
            Some(shorter) => stripped = shorter,
            None => break,
        }
    }
    if stripped.len() != text.len() {
        *text = stripped.to_string();
    }
}

/// Title case an all-caps name, keeping "DJ" and the lower case "feat." that the rules write.
///
/// The name is lower-cased first, since `titlecase` keeps upper case words as they are in mixed case text,
/// and the lower case "feat." makes an all-caps artist mixed case.
fn titlecase_name(text: &str) -> String {
    let mut titled = titlecase::titlecase(&text.to_lowercase());
    replace_regex(&mut titled, &RE_DJ_WORD, "DJ");
    replace_literal(&mut titled, " Feat. ", FEAT_SEPARATOR);
    titled
}

/// Return true if uppercasing the text would not change it.
fn is_uppercase(text: &str) -> bool {
    text.chars()
        .all(|character| character.to_uppercase().eq(std::iter::once(character)))
}

/// Check parenthesis counts match and insert missing.
fn balance_parenthesis(title: &mut String) {
    let open_count = title.matches('(').count();
    let close_count = title.matches(')').count();
    match open_count.cmp(&close_count) {
        Ordering::Greater => add_missing_closing_parentheses(title),
        Ordering::Less => add_missing_opening_parentheses(title),
        Ordering::Equal => {}
    }
}

/// Trim the text and remove the trailing closing parentheses that have no opening pair.
fn remove_unmatched_closing_parenthesis(input: &mut String) {
    *input = input.trim().to_string();
    if !input.contains('(') {
        let trimmed = input.trim_end_matches(|character: char| character == ')' || character.is_whitespace());
        if trimmed.len() != input.len() {
            input.truncate(trimmed.len());
        }
    }
}

/// Split "Various Artists" from artist into artist and title from the title string.
///
/// If the artist is "Various Artists", try to parse artist
/// and title from the title string using " - " as the delimiter.
/// Otherwise, strip a leading "Various Artists - " prefix from the artist.
fn split_various_artists(artist: &mut String, title: &mut String) {
    if artist.eq_ignore_ascii_case("Various Artists") {
        let (parsed_artist, parsed_title) = match title.splitn(2, " - ").collect::<Vec<&str>>().as_slice() {
            [artist, title] => (*artist, *title),
            [no_split] => ("", *no_split),
            _ => ("", ""),
        };
        *artist = parsed_artist.to_string();
        *title = parsed_title.to_string();
    } else {
        *artist = artist.trim_start_matches("Various Artists - ").to_string();
    }
}

/// Remove duplicate artist name from the beginning of the title.
///
/// If the title starts with "Artist - ", strip that prefix.
fn remove_duplicate_artist_from_title(artist: &str, title: &mut String) {
    let artist_with_dash = format!("{artist} - ");
    if title.starts_with(&artist_with_dash) {
        *title = title.replacen(&artist_with_dash, "", 1);
    }
}

/// Remove duplicate parentheses like `((text))` or `( (text) )`, collapsing them to `(text)`.
fn fix_duplicate_parentheses(text: &mut String) {
    while RE_DUPLICATE_PARENS.is_match(text) {
        *text = RE_DUPLICATE_PARENS.replace_all(text, "($1)").to_string();
    }
}

/// Move trailing article ", The" to the front of the name.
///
/// For example, "Temptations, The" becomes "The Temptations".
fn move_article_to_front(name: &mut String) {
    if let Some(captures) = RE_TRAILING_THE.captures(name) {
        let base = captures[1].trim();
        *name = format!("The {base}");
    }
}

/// Move a "feat." section from the title to the end of the artist.
///
/// Featuring artists already present in the artist string are removed
/// before the combined "feat." section is appended.
/// A featured name that is part of a longer artist name, like "Pharrell" in "Pharrell Williams",
/// moves that artist to the "feat." section under the full name.
fn move_feat_from_title_to_artist(artist: &mut String, title: &mut String) {
    if let Some(feat_match) = RE_FEAT.find(title.as_str()) {
        let feat = feat_match.as_str().trim_end_matches(['(', ')', '-']).to_string();

        // Remove the feat from the title
        *title = title.replace(&feat, "").trim().to_string();

        // Format feat artists string: remove "feat. ", and change all "and" variations to "&"
        let feat = RE_FEAT_AND
            .replace_all(&feat.replacen("feat. ", "", 1), " & ")
            .trim()
            .to_string();

        // A comma before the last "&" of a list adds nothing once "and" has become "&"
        let feat = feat.replace(", & ", " & ");

        let feat = remove_featured_artists(artist, &feat);
        if !feat.is_empty() {
            add_featured_artists(artist, &feat);
        }
    }
}

/// Append the featured artist list to the artist as a "feat." section,
/// or merge its names into the "feat." section the artist already has, without repeating a name.
fn add_featured_artists(artist: &mut String, feat: &str) {
    let Some(position) = artist.find(FEAT_SEPARATOR) else {
        artist.push_str(FEAT_SEPARATOR);
        artist.push_str(feat);
        return;
    };
    let existing = artist.get(position + FEAT_SEPARATOR.len()..).unwrap_or_default();
    let mut names: Vec<&str> = split_artist_list(existing)
        .iter()
        .map(|part| part.name.trim())
        .collect();
    let new_names: Vec<&str> = split_artist_list(feat)
        .iter()
        .map(|part| part.name.trim())
        .filter(|name| !name.is_empty() && !names.iter().any(|existing| existing.eq_ignore_ascii_case(name)))
        .collect();
    if new_names.is_empty() {
        return;
    }
    names.extend(new_names);
    let merged = match names.split_last() {
        Some((last, [])) => (*last).to_string(),
        Some((last, rest)) => format!("{} & {last}", rest.join(", ")),
        None => return,
    };
    artist.truncate(position + FEAT_SEPARATOR.len());
    artist.push_str(&merged);
}

/// Remove the artists of a delimited artist list that are among the featured artists,
/// together with the delimiter that joined them to the list, and return the featured artist list.
///
/// An artist is featured when it equals a featured name,
/// or contains it as whole words, like "Pharrell Williams" for "Pharrell".
/// The returned list then names it in full, as the artist list does.
/// Other names are left alone, so "Fire" in "Earth, Wind & Fire" is kept for a featured "Fi".
/// An artist that consists only of featured artists, or holds a "feat." section, is kept.
fn remove_featured_artists(artist: &mut String, feat: &str) -> String {
    let artist_parts = split_artist_list(artist);
    let mut feat_parts = split_artist_list(feat);
    let mut removed = vec![false; artist_parts.len()];
    let mut matched = vec![false; feat_parts.len()];
    for (feat_part, feat_matched) in feat_parts.iter_mut().zip(&mut matched) {
        let feat_name = feat_part.name.trim();
        if feat_name.is_empty() {
            continue;
        }
        let matching = artist_parts
            .iter()
            .position(|part| part.name.trim() == feat_name)
            .or_else(|| {
                artist_parts
                    .iter()
                    .position(|part| !part.name.contains("feat.") && contains_whole_words(part.name, feat_name))
            });
        if let Some(index) = matching
            && let Some(flag) = removed.get_mut(index)
        {
            *flag = true;
            *feat_matched = true;
            if let Some(part) = artist_parts.get(index) {
                feat_part.name = part.name.trim();
            }
        }
    }

    // When the featured names cover the whole artist, the artist stays as it is
    // and the names it already holds are not repeated as featured artists.
    let artist_is_covered = removed.iter().all(|flag| *flag);
    let featured = join_artist_list(
        feat_parts
            .iter()
            .zip(&matched)
            .filter(|(part, feat_matched)| !part.name.trim().is_empty() && (!artist_is_covered || !**feat_matched))
            .map(|(part, _)| part),
    );
    if removed.iter().any(|flag| *flag) && !artist_is_covered {
        let remaining = join_artist_list(
            artist_parts
                .iter()
                .zip(&removed)
                .filter(|(_, removed)| !**removed)
                .map(|(part, _)| part),
        );
        *artist = remaining;
    }
    featured
}

/// Split a delimited artist list into its names with the delimiter before each of them.
fn split_artist_list(text: &str) -> Vec<ArtistPart<'_>> {
    let mut parts = Vec::new();
    let mut rest = text;
    let mut delimiter = "";
    loop {
        let next = ARTIST_DELIMITERS
            .iter()
            .filter_map(|candidate| rest.find(candidate).map(|position| (position, *candidate)))
            .min_by_key(|(position, _)| *position);
        let Some((name, remaining, next_delimiter)) = next.and_then(|(position, next_delimiter)| {
            rest.split_at_checked(position)
                .map(|(name, remaining)| (name, remaining, next_delimiter))
        }) else {
            parts.push(ArtistPart { delimiter, name: rest });
            return parts;
        };
        parts.push(ArtistPart { delimiter, name });
        delimiter = next_delimiter;
        rest = remaining.get(next_delimiter.len()..).unwrap_or_default();
    }
}

/// Join artist names with the delimiters before them, leaving out the delimiter of the first name.
fn join_artist_list<'part, 'artist: 'part>(parts: impl Iterator<Item = &'part ArtistPart<'artist>>) -> String {
    let mut result = String::new();
    for (index, part) in parts.enumerate() {
        if index > 0 {
            result.push_str(part.delimiter);
        }
        result.push_str(part.name.trim());
    }
    result
}

/// Return true when `words` occurs in `text` with no letter or digit directly before or after it.
fn contains_whole_words(text: &str, words: &str) -> bool {
    text.match_indices(words).any(|(position, _)| {
        let before = text.get(..position).and_then(|head| head.chars().next_back());
        let after = text.get(position + words.len()..).and_then(|tail| tail.chars().next());
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// Insert closing parentheses for unclosed opening parentheses.
///
/// An opening parenthesis inside an open group closes that group first,
/// so "(Edit (Remix" becomes "(Edit) (Remix)".
fn add_missing_closing_parentheses(text: &mut String) {
    let mut open_count: usize = 0;
    let mut result = String::new();

    for char in text.chars() {
        match char {
            '(' => {
                if open_count > 0 {
                    // The new group replaces the closed one, so the open count stays the same
                    result.truncate(result.trim_end().len());
                    result.push_str(") ");
                } else {
                    open_count += 1;
                }
            }
            ')' => {
                open_count = open_count.saturating_sub(1);
            }
            _ => {}
        }
        result.push(char);
    }

    for _ in 0..open_count {
        result.push(')');
    }

    *text = result;
}

/// Insert opening parentheses for unopened closing parentheses.
///
/// Works backwards from the end, so a closing parenthesis after an unopened group opens that group,
/// and "Edit) Remix)" becomes "(Edit) (Remix)".
fn add_missing_opening_parentheses(text: &mut String) {
    let mut open_count: usize = 0;
    let mut result = String::new();

    for char in text.chars().rev() {
        match char {
            ')' => {
                if open_count > 0 {
                    // The result is reversed, so this opens the group that follows in the text
                    result.truncate(result.trim_end().len());
                    result.push_str("( ");
                } else {
                    open_count += 1;
                }
            }
            '(' => {
                open_count = open_count.saturating_sub(1);
            }
            _ => {}
        }
        result.push(char);
    }

    for _ in 0..open_count {
        result.push('(');
    }

    *text = result.chars().rev().collect();
}

/// Replace the first " - " separator with parentheses around the mix name.
///
/// For example, "Title - Club Edit" becomes "Title (Club Edit)".
fn use_parenthesis_for_mix(title: &mut String) {
    if title.contains(" - ")
        && let Some(mut index) = title.find(" - ")
    {
        let new_title = title.replacen(" - ", " (", 1);
        title.clear();
        title.push_str(&new_title);
        index += 2;

        // Check for " (" after the replaced part
        if let Some(insert_index) = title
            .get(index..)
            .and_then(|tail| tail.find(" ("))
            .map(|position| position + index)
        {
            title.insert(insert_index, ')');
        } else {
            // Add a closing parenthesis at the end
            title.push(')');
        }
    }
}

/// Flatten nested parentheses into consecutive groups.
///
/// For example, "(Remix (Edit))" becomes "(Remix) (Edit)".
fn fix_nested_parentheses(text: &mut String) {
    let mut depth: usize = 0;
    let mut result = String::new();

    for char in text.chars() {
        match char {
            '(' => {
                // Close the enclosing group before starting a nested one
                if depth > 0 {
                    result.push_str(") ");
                }
                depth += 1;
                result.push(char);
            }
            ')' => {
                // The nested groups were already closed, so only the outermost closing parenthesis is kept
                if depth > 0 {
                    depth -= 1;
                    if depth == 0 {
                        result.push(char);
                    }
                }
            }
            _ => result.push(char),
        }
    }

    // Close a group that is still open at the end
    if depth > 0 {
        result.push(')');
    }

    *text = result
        .replace(" )", ")")
        .replace("( ", "(")
        .replace(" ()", "")
        .replace("() ", "");
}

/// Remove the parentheses around a "(feat. ...)" section in the artist.
fn extract_feat_from_parentheses(artist: &mut String) {
    let start_pattern = "(feat. ";
    if let Some(start) = artist.find(start_pattern)
        && let Some(feature_part) = artist
            .get(start..)
            .and_then(|tail| tail.split_once(')').map(|(part, _)| part))
    {
        let feature_part = format!("{feature_part})");
        let inner = feature_part.trim_start_matches('(').trim_end_matches(')');
        *artist = artist.replacen(&feature_part, inner, 1);
    }
}

/// Remove a trailing BPM and key annotation such as " (128 Am)" from the title.
fn remove_bpm_in_parentheses_from_end(text: &mut String) {
    // Skip some valid titles
    let suffixes = [" (4u)", "33rpm)", "45rpm)", " mix)", " dub)", " eq)", " rip)"];
    if suffixes.iter().any(|suffix| ends_with_ignore_ascii_case(text, suffix)) {
        return;
    }

    let regexes = [
        &RE_BPM_IN_PARENTHESES,
        &RE_BPM_WITH_TEXT,
        &RE_BPM_WITH_KEY,
        &RE_BPM_WITH_TEXT_PARENTHESES,
        &RE_BPM_WITH_EXTRA_TEXT,
    ];
    for regex in regexes {
        if let Cow::Owned(result) = regex.replace_all(text, "") {
            let trimmed = result.trim();
            if !trimmed.is_empty() {
                *text = trimmed.to_string();
            }
            return;
        }
    }
    let trimmed = text.trim();
    if trimmed.len() != text.len() {
        *text = trimmed.to_string();
    }
}

/// Wrap loose text that follows a parenthesis group in its own parentheses.
fn wrap_text_after_parentheses(text: &mut String) {
    let (start, rest) = if text.starts_with('(') {
        // If the text starts with a parenthesis,
        // find the end of the first group and start replacing from there
        if let Some(index) = text.find(") ") {
            text.split_at(index + 2)
        } else {
            return;
        }
    } else {
        ("", text.as_str())
    };

    let mut result = RE_TEXT_AFTER_PARENTHESES
        .replace_all(rest, |captures: &Captures| format!(") ({}) (", &captures[1]))
        .to_string();

    // Wrap the text after the last closing parenthesis, skipping the separator character that follows it.
    // A word that starts right after the parenthesis has no separator, so it gets a space before its group.
    if let Some(index) = result.rfind(')')
        && let Some(separator) = result.get(index + 1..).and_then(|rest| rest.chars().next())
    {
        if separator.is_alphanumeric() {
            result.insert_str(index + 1, " (");
        } else {
            result.insert(index + 1 + separator.len_utf8(), '(');
        }
        result.push(')');
    }

    *text = format!("{start}{result}");
}

/// Split a parenthesis group containing " - " into two separate groups.
fn replace_dash_in_parentheses(text: &mut String) {
    *text = RE_DASH_IN_PARENTHESES
        .replace_all(text, |captures: &Captures| {
            format!("({}) ({})", &captures[1], &captures[2])
        })
        .to_string();
}

#[cfg(test)]
mod test_formatting_helpers {
    use super::*;

    #[test]
    fn test_use_parenthesis_for_mix() {
        let mut title = "Azn Danza - Myles Club Edit".to_string();
        let correct_title = "Azn Danza (Myles Club Edit)".to_string();
        use_parenthesis_for_mix(&mut title);
        assert_eq!(title, correct_title);

        let mut title = "About Damn Time - Purple Disco Machine (Dirty Intro)".to_string();
        let correct_title = "About Damn Time (Purple Disco Machine) (Dirty Intro)".to_string();
        use_parenthesis_for_mix(&mut title);
        assert_eq!(title, correct_title);

        let mut title = "Title - A (Edit)".to_string();
        use_parenthesis_for_mix(&mut title);
        assert_eq!(title, "Title (A) (Edit)");
    }

    #[test]
    fn test_extract_feat_from_parentheses() {
        let mut artist = "Major Lazer (feat. Laidback Luke & Ms. Dynamite)".to_string();
        let correct_artist = "Major Lazer feat. Laidback Luke & Ms. Dynamite".to_string();
        extract_feat_from_parentheses(&mut artist);
        assert_eq!(artist, correct_artist);
    }

    #[test]
    fn test_remove_bpm_in_parentheses_from_end() {
        let test_cases = [
            ("Hot (4U)", "Hot (4U)"),
            (
                "Favorite Song (Trayze My Boo Edit) (130 11a)",
                "Favorite Song (Trayze My Boo Edit)",
            ),
            ("Cut (Trayze Acapella Out) (136)", "Cut (Trayze Acapella Out)"),
            (
                "Signed, Sealed, Delivered (Trayze Nola Bounce Flip) (102 4a)",
                "Signed, Sealed, Delivered (Trayze Nola Bounce Flip)",
            ),
            ("Right Now (Facetyme Remix) (132 Ebm)", "Right Now (Facetyme Remix)"),
            (
                "Lift Me Up (Trayze Drop Leaf Edit) (89 11b)",
                "Lift Me Up (Trayze Drop Leaf Edit)",
            ),
            (
                "Lift Me Up (Trayze Drop Leaf Edit) (89 Mix)",
                "Lift Me Up (Trayze Drop Leaf Edit) (89 Mix)",
            ),
            ("Song (Remix) ", "Song (Remix)"),
        ];

        for (input, expected) in test_cases {
            let mut input_string = input.to_string();
            remove_bpm_in_parentheses_from_end(&mut input_string);
            assert_eq!(input_string, expected);
        }
    }

    #[test]
    fn test_fix_nested_parentheses() {
        let test_cases = vec![
            ("Hello ((World))", "Hello (World)"),
            ("((Hello) World)", "(Hello World)"),
            ("Hello (World)", "Hello (World)"),
            ("(Hello) (World)", "(Hello) (World)"),
            ("(Remix (Edit))", "(Remix) (Edit)"),
            ("Song (Remix (Edit", "Song (Remix) (Edit)"),
        ];

        for (input, expected) in test_cases {
            let mut input_string = input.to_string();
            fix_nested_parentheses(&mut input_string);
            assert_eq!(input_string, expected);
        }
    }

    #[test]
    fn test_wrap_text_after_parentheses() {
        let test_cases = vec![
            ("Hello (World) Test", "Hello (World) (Test)"),
            ("Hello (World) Test (Another)", "Hello (World) (Test) (Another)"),
            (
                "Come And Get Your Love (Nick Bike Extended Mix) (Instrumental) 2.2",
                "Come And Get Your Love (Nick Bike Extended Mix) (Instrumental) (2.2)",
            ),
            (
                "Come And Get Your Love (Nick Bike Remix) Extended Mix (Instrumental) 2.2",
                "Come And Get Your Love (Nick Bike Remix) (Extended Mix) (Instrumental) (2.2)",
            ),
            ("(You Make Me Feel) Mighty Real", "(You Make Me Feel) Mighty Real"),
            (
                "(You Make Me Feel) Mighty Real (Clean) 2.2",
                "(You Make Me Feel) Mighty Real (Clean) (2.2)",
            ),
        ];

        for (input, expected) in test_cases {
            let mut input_string = input.to_string();
            wrap_text_after_parentheses(&mut input_string);
            assert_eq!(input_string, expected);
        }
    }

    #[test]
    fn wraps_text_after_parenthesis_followed_by_multibyte_character() {
        let mut text = String::from("Title (Remix)¡Extra");
        wrap_text_after_parentheses(&mut text);
        assert_eq!(text, "Title (Remix)¡(Extra)");
    }

    #[test]
    fn formats_title_with_multibyte_character_after_parenthesis() {
        let (_, title) = format_tags_for_artist_and_title("", "!{]¡");
        assert_eq!(title, "!¡");
    }

    #[test]
    fn test_valid_bpm_with_key() {
        let valid_cases = [" (50 1A)", "Song (99 12b)", "Something (120 5A)", "Test (100 11a)"];
        for case in valid_cases {
            assert!(RE_BPM_WITH_KEY.is_match(case), "Should match: {case}");
        }
    }

    #[test]
    fn test_invalid_bpm_with_key() {
        let invalid_cases = [
            // Below 50
            " (1 A)",
            // Above 179
            " (200 A)",
            // Extra number
            " (100 5 A)",
            // Not a number
            " (abc G)",
            // Missing letters
            " (60)",
            // Only number and space
            " (60  )",
            // Too many letters
            " (100 ABCD)",
            // No key
            " (100)",
        ];
        for case in invalid_cases {
            assert!(!RE_BPM_WITH_KEY.is_match(case), "Should not match: {case}");
        }
    }
}

#[cfg(test)]
mod test_format_tags_rules {
    use super::*;

    #[test]
    fn titlecases_long_uppercase_title_and_artist() {
        assert_eq!(
            format_tags_for_artist_and_title("ARTIST NAME", "THIS IS A LOUD TITLE"),
            (String::from("Artist Name"), String::from("This Is a Loud Title"))
        );
    }

    #[test]
    fn titlecases_uppercase_title_only_when_longer_than_ten_characters() {
        assert_eq!(format_tags_for_artist_and_title("Artist", "LOUD TITLE").1, "LOUD TITLE");
        assert_eq!(
            format_tags_for_artist_and_title("Artist", "LOUDER TITLE").1,
            "Louder Title"
        );
    }

    #[test]
    fn titlecases_artist_only_when_uppercase_and_longer_than_eight_characters() {
        let title = "THIS IS A LOUD TITLE";
        assert_eq!(format_tags_for_artist_and_title("ABCD EFG", title).0, "ABCD EFG");
        assert_eq!(format_tags_for_artist_and_title("ABCD EFGH", title).0, "Abcd Efgh");
        assert_eq!(
            format_tags_for_artist_and_title("deadmau5 the artist", title).0,
            "deadmau5 the artist"
        );
    }

    #[test]
    fn uppercases_abbreviation_title() {
        assert_eq!(
            format_tags_for_artist_and_title("Artist", "a.b.c.d.e.f").1,
            "A.B.C.D.E.F"
        );
        assert!(is_uppercase("A.B.C. 123"));
        assert!(!is_uppercase("A.b.C."));
    }

    #[test]
    fn removes_file_extension_from_artist_and_title() {
        let expected = (String::from("Artist"), String::from("Song"));
        assert_eq!(format_tags_for_artist_and_title("Artist", "Song.mp3"), expected);
        assert_eq!(format_tags_for_artist_and_title("Artist", "Song.MP3"), expected);
        assert_eq!(format_tags_for_artist_and_title("Artist.aiff", "Song.flac"), expected);
    }

    #[test]
    fn strip_suffix_removes_only_matching_suffix() {
        let mut text = String::from("Song.Mp3");
        strip_suffix_ignore_ascii_case(&mut text, ".mp3");
        assert_eq!(text, "Song");
        strip_suffix_ignore_ascii_case(&mut text, ".mp3");
        assert_eq!(text, "Song");
        let mut short = String::from("p3");
        strip_suffix_ignore_ascii_case(&mut short, ".mp3");
        assert_eq!(short, "p3");
    }

    #[test]
    fn splits_various_artists_title() {
        assert_eq!(
            format_tags_for_artist_and_title("Various Artists", "Artist - Song"),
            (String::from("Artist"), String::from("Song"))
        );
        assert_eq!(
            format_tags_for_artist_and_title("Various Artists", "Song"),
            (String::new(), String::from("Song"))
        );
    }
}

#[cfg(test)]
mod test_format_album {
    use super::*;

    #[test]
    fn trims_whitespace() {
        assert_eq!(format_album("  Some Album  "), "Some Album");
    }

    #[test]
    fn collapses_a_repeated_closing_parenthesis_without_a_pair() {
        assert_eq!(format_album("Album (Deluxe))"), "Album (Deluxe)");
        assert_eq!(format_album("Album ((Deluxe)"), "Album (Deluxe)");
    }

    #[test]
    fn keeps_balanced_nested_parentheses() {
        assert_eq!(format_album("Album (Edit (Remix))"), "Album (Edit (Remix))");
    }

    #[test]
    fn removes_www_prefix() {
        assert_eq!(format_album("www.example.com"), "example.com");
    }

    #[test]
    fn preserves_www_not_at_start() {
        assert_eq!(format_album("Visit www.example.com"), "Visit www.example.com");
    }

    #[test]
    fn normalizes_dashes() {
        assert_eq!(format_album("Album \u{2013} Deluxe"), "Album - Deluxe");
        assert_eq!(format_album("Album \u{2014} Deluxe"), "Album - Deluxe");
    }

    #[test]
    fn replaces_backtick_with_apostrophe() {
        assert_eq!(format_album("Rock `n` Roll"), "Rock 'n' Roll");
    }

    #[test]
    fn collapses_multiple_spaces() {
        assert_eq!(format_album("Album   Name"), "Album Name");
    }

    #[test]
    fn removes_empty_parentheses() {
        assert_eq!(format_album("Album ()"), "Album");
    }

    #[test]
    fn preserves_normal_album_name() {
        assert_eq!(format_album("Dark Side of the Moon"), "Dark Side of the Moon");
    }

    #[test]
    fn handles_empty_string() {
        assert_eq!(format_album(""), "");
    }
}

#[cfg(test)]
mod test_fix_whitespace {
    use super::*;

    #[test]
    fn collapses_multiple_spaces() {
        let mut text = "Hello   World".to_string();
        fix_whitespace(&mut text);
        assert_eq!(text, "Hello World");
    }

    #[test]
    fn trims_leading_and_trailing() {
        let mut text = "  Hello World  ".to_string();
        fix_whitespace(&mut text);
        assert_eq!(text, "Hello World");
    }

    #[test]
    fn handles_tabs() {
        let mut text = "Hello\t\tWorld".to_string();
        fix_whitespace(&mut text);
        assert_eq!(text, "Hello World");
    }

    #[test]
    fn preserves_single_spaces() {
        let mut text = "Hello World".to_string();
        fix_whitespace(&mut text);
        assert_eq!(text, "Hello World");
    }

    #[test]
    fn handles_empty_string() {
        let mut text = String::new();
        fix_whitespace(&mut text);
        assert_eq!(text, "");
    }
}

#[cfg(test)]
mod test_parenthesis_balancing {
    use super::*;

    #[test]
    fn balance_no_change_when_already_balanced() {
        let mut text = "Song (Remix)".to_string();
        balance_parenthesis(&mut text);
        assert_eq!(text, "Song (Remix)");
    }

    #[test]
    fn balance_adds_closing_parenthesis() {
        let mut text = "Song (Remix".to_string();
        balance_parenthesis(&mut text);
        assert_eq!(text, "Song (Remix)");
    }

    #[test]
    fn balance_adds_opening_parenthesis() {
        let mut text = "Song Remix)".to_string();
        balance_parenthesis(&mut text);
        assert_eq!(text, "(Song Remix)");
    }

    #[test]
    fn balance_multiple_groups() {
        let mut text = "Song (Edit) (Remix)".to_string();
        balance_parenthesis(&mut text);
        assert_eq!(text, "Song (Edit) (Remix)");
    }

    #[test]
    fn add_closing_appends_at_end() {
        let mut text = "Song (Remix".to_string();
        add_missing_closing_parentheses(&mut text);
        assert_eq!(text, "Song (Remix)");
    }

    #[test]
    fn add_closing_splits_consecutive_opens() {
        let mut text = "(Hello (World)".to_string();
        add_missing_closing_parentheses(&mut text);
        assert_eq!(text, "(Hello) (World)");
    }

    #[test]
    fn add_closing_closes_every_group_after_a_split() {
        let mut text = "Song (Edit (Remix".to_string();
        add_missing_closing_parentheses(&mut text);
        assert_eq!(text, "Song (Edit) (Remix)");
    }

    #[test]
    fn add_closing_no_change_when_balanced() {
        let mut text = "Song (Remix)".to_string();
        add_missing_closing_parentheses(&mut text);
        assert_eq!(text, "Song (Remix)");
    }

    #[test]
    fn add_opening_prepends_at_start() {
        let mut text = "Song Remix)".to_string();
        add_missing_opening_parentheses(&mut text);
        assert_eq!(text, "(Song Remix)");
    }

    #[test]
    fn add_opening_splits_consecutive_closes() {
        let mut text = "Song Edit) (Remix)".to_string();
        add_missing_opening_parentheses(&mut text);
        assert_eq!(text, "(Song Edit) (Remix)");
    }

    #[test]
    fn add_opening_opens_every_group_after_a_split() {
        let mut text = "Edit) Remix)".to_string();
        add_missing_opening_parentheses(&mut text);
        assert_eq!(text, "(Edit) (Remix)");
    }

    #[test]
    fn add_opening_no_change_when_balanced() {
        let mut text = "Song (Remix)".to_string();
        add_missing_opening_parentheses(&mut text);
        assert_eq!(text, "Song (Remix)");
    }

    #[test]
    fn remove_unmatched_closing_removes_trailing_paren() {
        let mut text = "Artist)".to_string();
        remove_unmatched_closing_parenthesis(&mut text);
        assert_eq!(text, "Artist");
    }

    #[test]
    fn remove_unmatched_closing_preserves_matched_parens() {
        let mut text = "Artist (feat. Someone)".to_string();
        remove_unmatched_closing_parenthesis(&mut text);
        assert_eq!(text, "Artist (feat. Someone)");
    }

    #[test]
    fn remove_unmatched_closing_no_change_without_trailing_paren() {
        let mut text = "Artist".to_string();
        remove_unmatched_closing_parenthesis(&mut text);
        assert_eq!(text, "Artist");
    }

    #[test]
    fn remove_unmatched_closing_trims_whitespace() {
        let mut text = "  Artist)  ".to_string();
        remove_unmatched_closing_parenthesis(&mut text);
        assert_eq!(text, "Artist");
    }
}

#[cfg(test)]
mod test_duplicate_parens_and_article {
    use super::*;

    #[test]
    fn collapses_double_parentheses() {
        let mut text = "Star-Funk ((Volume 42))".to_string();
        fix_duplicate_parentheses(&mut text);
        assert_eq!(text, "Star-Funk (Volume 42)");
    }

    #[test]
    fn collapses_double_parentheses_with_spaces() {
        let mut text = "Star-Funk ( (Volume 42) )".to_string();
        fix_duplicate_parentheses(&mut text);
        assert_eq!(text, "Star-Funk (Volume 42)");
    }

    #[test]
    fn collapses_triple_parentheses() {
        let mut text = "Star-Funk (((Volume 42)))".to_string();
        fix_duplicate_parentheses(&mut text);
        assert_eq!(text, "Star-Funk (Volume 42)");
    }

    #[test]
    fn preserves_adjacent_parentheses() {
        let mut text = "Song (Clean) (Extended)".to_string();
        fix_duplicate_parentheses(&mut text);
        assert_eq!(text, "Song (Clean) (Extended)");
    }

    #[test]
    fn no_change_without_duplicates() {
        let mut text = "Song (Remix)".to_string();
        fix_duplicate_parentheses(&mut text);
        assert_eq!(text, "Song (Remix)");
    }

    #[test]
    fn album_star_funk_double_parens() {
        assert_eq!(format_album("Star-Funk ((Volume 42))"), "Star-Funk (Volume 42)");
    }

    #[test]
    fn moves_trailing_the_to_front() {
        let mut name = "Temptations, The".to_string();
        move_article_to_front(&mut name);
        assert_eq!(name, "The Temptations");
    }

    #[test]
    fn moves_trailing_the_case_insensitive() {
        let mut name = "Rolling Stones, the".to_string();
        move_article_to_front(&mut name);
        assert_eq!(name, "The Rolling Stones");
    }

    #[test]
    fn no_change_when_the_already_at_front() {
        let mut name = "The Temptations".to_string();
        move_article_to_front(&mut name);
        assert_eq!(name, "The Temptations");
    }

    #[test]
    fn no_change_without_trailing_article() {
        let mut name = "Madonna".to_string();
        move_article_to_front(&mut name);
        assert_eq!(name, "Madonna");
    }
}

#[cfg(test)]
mod test_feat_and_dash {
    use super::*;

    #[test]
    fn moves_feat_from_title_to_artist() {
        let mut artist = "DJ".to_string();
        let mut title = "Song feat. Someone".to_string();
        move_feat_from_title_to_artist(&mut artist, &mut title);
        assert_eq!(artist, "DJ feat. Someone");
        assert_eq!(title, "Song");
    }

    #[test]
    fn converts_and_to_ampersand_in_feat() {
        let mut artist = "DJ".to_string();
        let mut title = "Song feat. A and B".to_string();
        move_feat_from_title_to_artist(&mut artist, &mut title);
        assert_eq!(artist, "DJ feat. A & B");
        assert_eq!(title, "Song");
    }

    #[test]
    fn no_change_without_feat() {
        let mut artist = "DJ".to_string();
        let mut title = "Song (Remix)".to_string();
        move_feat_from_title_to_artist(&mut artist, &mut title);
        assert_eq!(artist, "DJ");
        assert_eq!(title, "Song (Remix)");
    }

    #[test]
    fn removes_duplicate_feat_artist_from_artist() {
        let mut artist = "DJ & Someone".to_string();
        let mut title = "Song feat. Someone".to_string();
        move_feat_from_title_to_artist(&mut artist, &mut title);
        assert_eq!(artist, "DJ feat. Someone");
        assert_eq!(title, "Song");
    }

    #[test]
    fn does_not_add_duplicate_feat() {
        let mut artist = "DJ feat. Someone".to_string();
        let mut title = "Song feat. Someone".to_string();
        move_feat_from_title_to_artist(&mut artist, &mut title);
        assert_eq!(artist, "DJ feat. Someone");
        assert_eq!(title, "Song");
    }

    #[test]
    fn replace_dash_splits_into_two_groups() {
        let mut text = "Song (Club - Mix)".to_string();
        replace_dash_in_parentheses(&mut text);
        assert_eq!(text, "Song (Club) (Mix)");
    }

    #[test]
    fn replace_dash_no_change_without_dash() {
        let mut text = "Song (Remix)".to_string();
        replace_dash_in_parentheses(&mut text);
        assert_eq!(text, "Song (Remix)");
    }

    #[test]
    fn replace_dash_handles_multiple_groups() {
        let mut text = "Song (A - B) (C - D)".to_string();
        replace_dash_in_parentheses(&mut text);
        assert_eq!(text, "Song (A) (B) (C) (D)");
    }
}

#[cfg(test)]
mod test_stable_formatting {
    use super::*;

    /// Assert that the tags format to the expected values and that formatting those again changes nothing.
    fn assert_stable_tags(artist: &str, title: &str, expected: (&str, &str)) {
        let formatted = format_tags_for_artist_and_title(artist, title);
        assert_eq!((formatted.0.as_str(), formatted.1.as_str()), expected);
        assert_eq!(format_tags_for_artist_and_title(&formatted.0, &formatted.1), formatted);
    }

    /// Assert that the album formats to the expected value and that formatting it again changes nothing.
    fn assert_stable_album(album: &str, expected: &str) {
        let formatted = format_album(album);
        assert_eq!(formatted, expected);
        assert_eq!(format_album(&formatted), formatted);
    }

    #[test]
    fn wraps_bracket_group_and_following_word_in_one_pass() {
        assert_stable_tags("", "Artist{Artist}Artist", ("", "Artist (Artist) (Artist)"));
    }

    #[test]
    fn removes_every_unmatched_closing_parenthesis_from_artist() {
        assert_stable_tags("])", "", ("", ""));
        assert_stable_tags("Artist))", "Song", ("Artist", "Song"));
    }

    #[test]
    fn does_not_double_the_period_after_featuring() {
        assert_stable_tags("", "featuring.mp3Artist", ("feat. mp3Artist", ""));
    }

    #[test]
    fn leaves_the_title_empty_when_its_featured_artists_merge_into_the_artist() {
        assert_stable_tags(")feat.{", "feat.Remix", (") feat. (& Remix", ""));
        assert_stable_tags(
            "Artist}feat.Guest",
            "feat.. / Remix",
            ("Artist) feat. Guest &, Remix", ""),
        );
        assert_stable_tags("Artist feat. Guest", "feat. Other", ("Artist feat. Guest & Other", ""));
    }

    #[test]
    fn leaves_the_title_empty_when_null_characters_separate_its_featured_artists() {
        assert_stable_tags("Artist", "\u{fffd}w\0Guest", ("Artist feat. Guest", ""));
        assert_stable_tags("", "\u{fffd} w\0\0", ("feat. /", ""));
    }

    #[test]
    fn keeps_a_title_whose_featured_artists_the_artist_already_has() {
        assert_stable_tags(
            "Artist feat. Guest",
            "feat. Guest",
            ("Artist feat. Guest", "feat. Guest"),
        );
    }

    #[test]
    fn removes_dot_after_leading_whitespace_from_artist() {
        assert_stable_tags(" .mp3Artist", "", ("mp3Artist", ""));
    }

    #[test]
    fn removes_stray_closing_parenthesis_after_dash() {
        assert_stable_tags("", "Artist - )Artist", ("", "Artist (Artist)"));
    }

    #[test]
    fn removes_extension_exposed_by_other_rules() {
        assert_stable_tags("", "Title.mp3[", ("", "Title"));
        assert_stable_tags("", "Title.aif.mp3", ("", "Title"));
    }

    #[test]
    fn wraps_word_right_after_closing_parenthesis() {
        let mut text = String::from("Artist(Artist)Artist");
        wrap_text_after_parentheses(&mut text);
        assert_eq!(text, "Artist(Artist) (Artist)");
        assert_stable_tags("Artist", "Song (Remix)Edit", ("Artist", "Song (Remix) (Edit)"));
    }

    #[test]
    fn album_spacing_before_closing_parenthesis_is_stable() {
        assert_stable_album("Artist\u{a0})", "Artist)");
        assert_stable_album("Artist  )", "Artist)");
    }

    #[test]
    fn album_consecutive_opening_parentheses_are_stable() {
        assert_stable_album("Artist((", "Artist (");
        assert_stable_album("[ - )", "[)");
    }

    #[test]
    fn format_until_stable_returns_unchanged_input() {
        let calls = std::cell::Cell::new(0);
        let formatted = format_until_stable(String::from("Done"), |text| {
            calls.set(calls.get() + 1);
            text.clone()
        });
        assert_eq!(formatted, "Done");
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn format_until_stable_repeats_until_unchanged() {
        let formatted = format_until_stable(String::from("aaaa"), |text| text.replacen('a', "", 1));
        assert_eq!(formatted, "");
    }

    #[test]
    fn format_until_stable_stops_after_maximum_passes() {
        let calls = std::cell::Cell::new(0);
        let formatted = format_until_stable(0_usize, |value| {
            calls.set(calls.get() + 1);
            value + 1
        });
        assert_eq!(formatted, MAX_FORMAT_PASSES);
        assert_eq!(calls.get(), MAX_FORMAT_PASSES);
    }
}

#[cfg(test)]
mod test_dangling_dashes {
    use super::*;

    #[test]
    fn removes_a_dash_left_at_the_end_of_the_artist() {
        assert_eq!(
            format_tags_for_artist_and_title("Artist - ", "Song"),
            ("Artist".to_string(), "Song".to_string())
        );
    }

    #[test]
    fn removes_a_dash_left_at_the_start_of_the_title() {
        assert_eq!(
            format_tags_for_artist_and_title("Artist", " - Song"),
            ("Artist".to_string(), "Song".to_string())
        );
    }

    #[test]
    fn removes_repeated_dangling_dashes() {
        assert_eq!(
            format_tags_for_artist_and_title("Artist - -", "- - Song -"),
            ("Artist".to_string(), "Song".to_string())
        );
    }

    #[test]
    fn keeps_dashes_inside_words_and_between_words() {
        assert_eq!(
            format_tags_for_artist_and_title("Jay-Z", "-Isms - Remix"),
            ("Jay-Z".to_string(), "-Isms (Remix)".to_string())
        );
    }

    #[test]
    fn a_lone_dash_becomes_empty() {
        assert_eq!(
            format_tags_for_artist_and_title("-", "Song"),
            (String::new(), "Song".to_string())
        );
    }
}

#[cfg(test)]
mod test_format_filename_dashes {
    use super::*;

    #[test]
    fn forbidden_character_at_the_end_leaves_no_dangling_dash() {
        assert_eq!(
            format_filename("Artist\u{a0}/", "Song?"),
            ("Artist".to_string(), "Song-".to_string())
        );
    }

    #[test]
    fn forbidden_character_at_the_start_leaves_no_dangling_dash() {
        assert_eq!(
            format_filename("Artist", ": Song"),
            ("Artist".to_string(), "Song".to_string())
        );
    }
}

#[cfg(test)]
mod test_single_pass {
    use super::*;

    /// Assert that one pass gives the expected result and that another pass changes nothing.
    fn assert_one_pass(artist: &str, title: &str, expected: (&str, &str)) {
        let formatted = format_tags_once(artist, title);
        assert_eq!((formatted.0.as_str(), formatted.1.as_str()), expected);
        assert_eq!(format_tags_once(&formatted.0, &formatted.1), formatted);
    }

    #[test]
    fn removes_an_extension_that_a_trailing_bracket_hid() {
        assert_one_pass("Artist", "Title.mp3)", ("Artist", "Title"));
        assert_one_pass("Artist", "Title.aif [", ("Artist", "Title"));
    }

    #[test]
    fn removes_a_bracket_left_after_a_dash_at_the_end_of_the_artist() {
        assert_one_pass("Artist]-", "Song", ("Artist", "Song"));
        assert_one_pass("Artist}-", "Song", ("Artist", "Song"));
    }

    #[test]
    fn replaces_artist_slashes_added_with_a_featured_artist() {
        assert_one_pass("Artist /", "Song feat. Guest", ("Artist, feat. Guest", "Song"));
    }

    #[test]
    fn repeats_the_cleanup_for_the_title_until_it_settles() {
        assert_one_pass("Artist", "Song(Intro]-Edit", ("Artist", "Song (Intro) (Edit)"));
    }

    #[test]
    fn repeats_the_cleanup_for_the_artist_until_it_settles() {
        assert_one_pass("Artist - ]Edit", "Song", ("Artist) Edit", "Song"));
    }

    #[test]
    fn keeps_a_formatted_name_unchanged() {
        assert_one_pass(
            "Daft Punk feat. Pharrell Williams & Nile Rodgers",
            "Get Lucky (Drumless Edition)",
            (
                "Daft Punk feat. Pharrell Williams & Nile Rodgers",
                "Get Lucky (Drumless Edition)",
            ),
        );
    }
}

#[cfg(test)]
mod test_regex_rule_properties {
    use proptest::prelude::*;

    use super::*;

    /// Words and symbols that the formatting rules match, so generated text hits many rules at once.
    const RULE_FRAGMENTS: &[&str] = &[
        " ",
        "  ",
        "\t",
        "(",
        ")",
        "[",
        "]",
        "{",
        "}",
        ".",
        "..",
        "!!",
        "*",
        "_",
        "-",
        " - ",
        "/",
        "W/",
        "12",
        "7",
        "inch",
        "in",
        "feat",
        "Ft.",
        "featuring",
        "Rmx",
        "®",
        "Missy Elliot",
        "Gangstarr",
        "sza",
        "Youre",
        "im",
        "Cant",
        "dj",
        "dirty!",
        "Original Mix",
        "DJCity",
        "intro - clean",
        "Intro",
        "outro",
        "Aca",
        "Acap",
        "Acapella",
        "Out",
        "diy",
        "www.",
        ".COM",
        "é",
        "Ö",
        "Song",
        ")(",
        ")-",
        "()",
        ",",
        "`",
        "\u{b4}",
        "o\u{a8}",
        "\u{2013}",
        "\0",
        "\u{fffd}",
        "feat.",
        "(Original Mix/",
        "12\"",
        "(Inst)",
        "Clean-",
        "/Cyberkid ",
        "), Pt. 1",
    ];

    /// Text built from the rule fragments.
    fn rule_text() -> impl Strategy<Value = String> {
        prop::collection::vec(prop::sample::select(RULE_FRAGMENTS), 0..12).prop_map(|fragments| fragments.concat())
    }

    proptest! {
        #[test]
        #[cfg_attr(miri, ignore = "property tests take too long under Miri")]
        fn prefiltered_rules_match_sequential_rules(text in rule_text()) {
            for rules in [&*COMMON_SUBSTITUTES, &*TITLE_SUBSTITUTES] {
                let mut prefiltered = text.clone();
                let mut sequential = text.clone();
                let prefiltered_changed = rules.apply(&mut prefiltered);
                let sequential_changed = rules.apply_sequentially(&mut sequential);
                prop_assert_eq!(&prefiltered, &sequential);
                prop_assert_eq!(prefiltered_changed, sequential_changed);
            }
            for rules in [&*REGEX_SUBSTITUTES, &*REGEX_COMMON_SUBSTITUTES, &*REGEX_NAME_SUBSTITUTES] {
                let mut prefiltered = text.clone();
                let mut sequential = text.clone();
                let prefiltered_changed = rules.apply(&mut prefiltered);
                let sequential_changed = rules.apply_sequentially(&mut sequential);
                prop_assert_eq!(&prefiltered, &sequential);
                prop_assert_eq!(prefiltered_changed, sequential_changed);
            }
        }
    }
}

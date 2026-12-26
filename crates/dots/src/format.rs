//! Dot formatting of file names.
//!
//! Implements `DotFormat`, the pipeline that normalizes separators, brackets, dates,
//! and capitalization into the dot separated naming style.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::{Regex, Replacer};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;
use unicode_segmentation::UnicodeSegmentation;

use crate::DotRenameConfig;
use cli_tools_common::date::Date;
use cli_tools_common::date::{CURRENT_YEAR, RE_CORRECT_DATE_FORMAT, RE_YEAR};

mod label;

static RE_BRACKETS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\[({\]})]+").expect("Failed to create regex pattern for brackets"));

static RE_WHITESPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").expect("Failed to compile whitespace regex"));

static RE_EXCLAMATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"!+").expect("Failed to compile exclamation regex"));

static RE_DOTCOM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(\.com|\.net)\b").expect("Failed to compile .com regex"));

/// A "www." website prefix at the start of a word, so a word such as "Awww" keeps its letters.
static RE_WWW_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bwww\.").expect("Failed to compile www prefix regex"));

static RE_IDENTIFIER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9]{9,20}").expect("Failed to compile id regex"));

static RE_RESOLUTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d{3,4}x\d{3,4}\b").expect("Failed to compile resolution regex"));

static RE_LEADING_DIGITS: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"^\d{5,}\b").expect("Invalid leading digits regex"));

static REPLACE: [(&str, &str); 23] = [
    (" - ", "."),
    (", ", "."),
    (" ", "."),
    ("_", "."),
    ("-", "."),
    ("–", "."),
    (".&.", ".and."),
    ("*", "."),
    ("~", "."),
    ("¡", "."),
    ("#", "."),
    ("$", "."),
    (";", "."),
    ("@", "."),
    ("+", "."),
    ("=", "."),
    (",.", "."),
    (",", "."),
    (".rq", ""),
    ("^", ""),
    ("｜", ""),
    ("`", "'"),
    ("\"", "'"),
];

/// Sentinel value returned by [`map_ascii_replacement_byte`] indicating that a byte should be deleted.
const DELETE_ASCII_BYTE: u8 = u8::MAX;

const RESOLUTIONS: [&str; 7] = ["2160", "1440", "1080", "720", "540", "480", "360"];

/// Formatter for applying dot-style formatting to file and directory names.
#[derive(Debug)]
pub struct DotFormat<'a> {
    config: &'a DotRenameConfig,
}

impl<'a> DotFormat<'a> {
    /// Create a new formatter with the given config reference.
    #[must_use]
    pub const fn new(config: &'a DotRenameConfig) -> Self {
        Self { config }
    }
}

impl DotFormat<'_> {
    /// Format a file or directory name.
    ///
    /// Filenames should be given without the file extension.
    /// This is the main entry point for name formatting and applies all configured transformations including replacements,
    /// date reordering, prefix/suffix, etc.
    #[must_use]
    pub fn format_name(&self, file_name: &str) -> String {
        let mut new_name = String::from(file_name);

        for (pattern, replacement) in &self.config.pre_replace {
            replace_literal(&mut new_name, pattern, replacement);
        }

        Self::apply_replacements(&mut new_name);
        Self::remove_special_characters(&mut new_name);

        if self.config.convert_case {
            new_name = new_name.to_lowercase();
        }

        self.apply_config_replacements(&mut new_name);

        if self.config.remove_random {
            Self::remove_random_identifiers(&mut new_name);
        }

        // Written dates become digits before titlecasing,
        // so the casing of a word does not depend on a month name that is about to disappear.
        Self::convert_written_date_format(&mut new_name);
        Self::apply_titlecase(&mut new_name);

        if let Some(date_flipped_name) = if self.config.rename_directories {
            Date::reorder_directory_date(&new_name)
        } else {
            Date::reorder_filename_date(&new_name, self.config.date_starts_with_year, false, false)
        } {
            new_name = date_flipped_name;
            // Reordering can complete a written date such as "Jan.25.2021", so convert those once more.
            Self::convert_written_date_format(&mut new_name);
        }

        if let Some(ref prefix) = self.config.prefix {
            new_name = Self::apply_prefix(&new_name, prefix);
        }

        if let Some(ref suffix) = self.config.suffix {
            new_name = self.apply_suffix(&new_name, suffix);
        }

        if !self.config.move_to_start.is_empty() {
            self.move_to_start(&mut new_name);
        }
        if !self.config.move_to_end.is_empty() {
            self.move_to_end(&mut new_name);
        }
        if !self.config.move_date_after_prefix.is_empty() {
            self.move_date_after_prefix(&mut new_name);
        }
        if !self.config.remove_from_start.is_empty() {
            self.remove_from_start(&mut new_name);
        }

        // Apply regex replacements (workaround for prefix regex)
        // Skip reordering if name (after prefix) starts with 5+ digits followed by a boundary
        if !self.config.regex_replace_after.is_empty() {
            let skip_reorder = self.config.prefix.as_ref().is_some_and(|prefix| {
                new_name
                    .strip_prefix(prefix)
                    .map(|rest| rest.strip_prefix('.').unwrap_or(rest))
                    .is_some_and(Self::starts_with_five_or_more_digits)
            });

            if !skip_reorder {
                for (regex, replacement) in &self.config.regex_replace_after {
                    replace_regex(&mut new_name, regex, replacement);
                }
            }
        }

        // Remove consecutive duplicate patterns from substitutions and prefix_dir
        if !self.config.deduplicate_patterns.is_empty() {
            Self::remove_consecutive_duplicates(&mut new_name, &self.config.deduplicate_patterns);
        }

        remove_extra_dots(&mut new_name);

        new_name
    }

    /// Format name without applying prefix/suffix (used for recursive mode).
    #[must_use]
    pub fn format_name_without_prefix_suffix(&self, file_name: &str) -> String {
        let mut new_name = String::from(file_name);

        for (pattern, replacement) in &self.config.pre_replace {
            replace_literal(&mut new_name, pattern, replacement);
        }

        Self::apply_replacements(&mut new_name);
        Self::remove_special_characters(&mut new_name);

        if self.config.convert_case {
            new_name = new_name.to_lowercase();
        }

        self.apply_config_replacements(&mut new_name);

        if self.config.remove_random {
            Self::remove_random_identifiers(&mut new_name);
        }

        // Written dates become digits before titlecasing,
        // so the casing of a word does not depend on a month name that is about to disappear.
        Self::convert_written_date_format(&mut new_name);
        Self::apply_titlecase(&mut new_name);

        if let Some(date_flipped_name) = if self.config.rename_directories {
            Date::reorder_directory_date(&new_name)
        } else {
            Date::reorder_filename_date(&new_name, self.config.date_starts_with_year, false, false)
        } {
            new_name = date_flipped_name;
            // Reordering can complete a written date such as "Jan.25.2021", so convert those once more.
            Self::convert_written_date_format(&mut new_name);
        }

        if !self.config.move_to_start.is_empty() {
            self.move_to_start(&mut new_name);
        }
        if !self.config.move_to_end.is_empty() {
            self.move_to_end(&mut new_name);
        }
        if !self.config.move_date_after_prefix.is_empty() {
            self.move_date_after_prefix(&mut new_name);
        }
        if !self.config.remove_from_start.is_empty() {
            self.remove_from_start(&mut new_name);
        }

        remove_extra_dots(&mut new_name);

        new_name
    }

    /// Format a name for use as a directory name.
    ///
    /// This applies the same formatting as `format_name` but replaces dots with spaces,
    /// which is the convention for directory names.
    #[must_use]
    pub fn format_directory_name(&self, name: &str) -> String {
        let name = self.format_name(name);
        Date::replace_file_date_with_directory_date(&name).replace('.', " ")
    }

    /// Format a single file using its parent directory name as prefix/suffix.
    #[must_use]
    pub fn format_file_with_parent_prefix_suffix(&self, path: &Path) -> Option<PathBuf> {
        let parent_dir = path.parent()?;
        let parent_name = cli_tools_common::get_normalized_dir_name(parent_dir).ok()?;
        let formatted_parent = self.format_name_without_prefix_suffix(&parent_name);

        let (file_name, file_extension) = cli_tools_common::get_normalized_file_name_and_extension(path).ok()?;
        let formatted_name = self.format_name_without_prefix_suffix(&file_name);

        // Apply prefix or suffix based on config
        let mut name = if self.config.prefix_dir_recursive {
            Self::apply_prefix(&formatted_name, &formatted_parent)
        } else {
            self.apply_suffix(&formatted_name, &formatted_parent)
        };
        remove_extra_dots(&mut name);
        if name.is_empty() {
            return None;
        }

        let extension = normalize_extension(&file_extension);
        let formatted_filename = if extension.is_empty() {
            name
        } else {
            format!("{name}.{extension}")
        };
        Some(path.with_file_name(formatted_filename))
    }

    /// Normalize text using the pre-replacement, separator, special character,
    /// and optional case steps that [`Self::format_name`] runs before literal replacements.
    #[must_use]
    pub fn normalize_for_replacement(&self, text: &str) -> String {
        let mut normalized = String::from(text);
        for (pattern, replacement) in &self.config.pre_replace {
            replace_literal(&mut normalized, pattern, replacement);
        }
        Self::apply_replacements(&mut normalized);
        Self::remove_special_characters(&mut normalized);
        if self.config.convert_case {
            normalized = normalized.to_lowercase();
        }
        normalized
    }

    /// Check if the name starts with 5 or more digits followed by a boundary.
    /// Used to skip `prefix_dir` reordering for filenames with leading numeric identifiers.
    pub fn starts_with_five_or_more_digits(name: &str) -> bool {
        RE_LEADING_DIGITS.is_match(name)
    }

    /// Convert date with written month name to numeral date.
    ///
    /// For example:
    /// ```not_rust
    /// "Jan.3.2020" -> "2020.01.03"
    /// "December.6.2023" -> "2023.12.06"
    /// "23.May.2016" -> "2016.05.23"
    /// ```
    pub fn convert_written_date_format(name: &mut String) {
        *name = Date::convert_written_dates(name);
    }

    /// Normalize a literal replacement or filter pattern using the separator, special character,
    /// and optional case rules applied before literal replacements.
    ///
    /// Returns `None` when normalization empties the pattern
    /// or collapses a dotless separator-only pattern into dots,
    /// avoiding accidental matches against every dot separator.
    #[must_use]
    pub fn normalize_literal_pattern(pattern: &str, convert_case: bool) -> Option<String> {
        let mut normalized = String::from(pattern);
        Self::apply_replacements(&mut normalized);
        Self::remove_special_characters(&mut normalized);
        if convert_case {
            normalized = normalized.to_lowercase();
        }
        if normalized.is_empty() || (!pattern.contains('.') && normalized.trim_matches('.').is_empty()) {
            None
        } else {
            Some(normalized)
        }
    }

    /// Apply suffix to the filename, handling various matching scenarios.
    fn apply_suffix(&self, name: &str, suffix: &str) -> String {
        let mut new_name = name.to_string();

        if let Some(range) = label::find_label(&new_name, suffix)
            && range.start == 0
        {
            new_name.replace_range(range, "");
        }

        if let Some(range) = label::find_label(&new_name, suffix) {
            new_name.replace_range(range, suffix);
            self.remove_from_start(&mut new_name);
            return new_name;
        }

        // A trailing part of the label, in any spelling, is replaced with the full label so it is not duplicated.
        label::replace_trailing_label(&new_name, suffix).unwrap_or_else(|| format!("{new_name}.{suffix}"))
    }

    /// Apply user-configured replacements from args and config file.
    fn apply_config_replacements(&self, name: &mut String) {
        for (pattern, replacement) in &self.config.replace {
            if let Some(normalized) = Self::normalize_literal_pattern(pattern, self.config.convert_case) {
                replace_literal(name, &normalized, replacement);
            }
        }

        for (regex, replacement) in &self.config.regex_replace {
            replace_regex(name, regex, replacement);
        }
    }

    /// Move configured patterns to the start of the filename.
    fn move_to_start(&self, name: &mut String) {
        for re in &self.config.move_to_start {
            if let Some(matched) = re.find(name) {
                let pattern = matched.as_str();
                *name = format!("{pattern}.{}", re.replace(name, ""));
            }
        }
    }

    /// Move configured patterns to the end of the filename.
    fn move_to_end(&self, name: &mut String) {
        for re in &self.config.move_to_end {
            if let Some(matched) = re.find(name) {
                let pattern = matched.as_str();
                *name = format!("{}.{pattern}", re.replace_all(name, ""));
            }
        }
    }

    /// Move a date that follows one of the configured prefixes to directly after that prefix.
    ///
    /// Only dates that start after the prefix are moved,
    /// so a prefix that already contains a date leaves the name as it is.
    fn move_date_after_prefix(&self, name: &mut String) {
        for prefix in &self.config.move_date_after_prefix {
            if !name.starts_with(prefix) {
                continue;
            }
            let insert_pos = prefix.len();
            if let Some(date_match) = RE_CORRECT_DATE_FORMAT.find_at(name, insert_pos) {
                let date = date_match.as_str().to_string();
                let mut new_name = name.clone();

                // Remove the date from its current location
                new_name.replace_range(date_match.range(), "");
                new_name.insert_str(insert_pos, &format!(".{date}."));

                *name = new_name;
            } else if let Some(date_match) = RE_YEAR.find_at(name, insert_pos)
                && let Ok(date) = date_match.as_str().parse::<i32>()
                && date <= *CURRENT_YEAR
            {
                let mut new_name = name.clone();

                new_name.replace_range(date_match.range(), "");
                new_name.insert_str(insert_pos, &format!(".{date}."));

                *name = new_name;
            }
        }
    }

    /// Remove configured patterns from the prefix before their last occurrence in the filename.
    fn remove_from_start(&self, name: &mut String) {
        for re in &self.config.remove_from_start {
            if let Some(last_match) = re.find_iter(name).last()
                && let Some((before_last, after_last)) = name.split_at_checked(last_match.start())
            {
                // Remove all occurrences from the first part using regex
                *name = format!("{}.{after_last}", re.replace_all(before_last, ""));
            }
        }
    }

    /// Apply prefix to the filename, handling various matching scenarios.
    fn apply_prefix(name: &str, prefix: &str) -> String {
        let mut new_name = name.to_string();

        if let Some(range) = label::find_label(&new_name, prefix)
            && range.start > 0
        {
            new_name.replace_range(range, "");
        }

        // A leading part of the label, in any spelling, is replaced with the full label so it is not duplicated.
        if let Some(replaced) = label::replace_leading_label(&new_name, prefix) {
            return replaced;
        }

        format!("{prefix}.{new_name}")
    }

    /// Apply titlecase formatting.
    fn apply_titlecase(name: &mut String) {
        let trimmed = name.trim_matches('.');
        if trimmed.len() != name.len() {
            *name = trimmed.to_string();
        }
        // Temporarily convert dots back to whitespace so titlecase works
        if name.contains('.') {
            *name = name.replace('.', " ");
        }
        *name = titlecase::titlecase(name);
        // Case conversion can decompose a letter, for example "İ" into "I" and a combining dot,
        // so compose it again to keep names in the same normalized form as the input.
        if !name.is_ascii() {
            *name = name.nfc().collect();
        }
        if name.contains(' ') {
            *name = name.replace(' ', ".");
        }
        // Fix encoding capitalization
        replace_literal(name, "X265", "x265");
        replace_literal(name, "X264", "x264");
    }

    /// Apply static and pre-configured replacements to a filename.
    fn apply_replacements(name: &mut String) {
        if name.is_ascii()
            && !name.contains("rq")
            && !name.contains("www")
            && !contains_ascii_case_insensitive(name.as_bytes(), b"com")
            && !contains_ascii_case_insensitive(name.as_bytes(), b"net")
        {
            apply_ascii_replacements_fast(name);
            Self::replace_separated_ampersands(name);
            return;
        }

        // Apply static replacements
        for (pattern, replacement) in REPLACE {
            replace_literal(name, pattern, replacement);
        }

        replace_regex(name, &RE_WWW_PREFIX, "");
        replace_regex(name, &RE_BRACKETS, ".");
        replace_regex(name, &RE_DOTCOM, ".");
        replace_regex(name, &RE_EXCLAMATION, ".");
        replace_regex(name, &RE_WHITESPACE, ".");
        collapse_consecutive_dots_in_place(name);
        Self::replace_separated_ampersands(name);
    }

    /// Replace every ampersand standing alone between dots with "and".
    ///
    /// Adjacent ampersands share a dot, so a single pass of `str::replace` would miss every second one.
    /// Replacing until none is left keeps formatting idempotent.
    fn replace_separated_ampersands(name: &mut String) {
        while name.contains(".&.") {
            *name = name.replace(".&.", ".and.");
        }
    }

    /// Remove consecutive duplicate occurrences of patterns from the name.
    /// For example, "Some.Name.Some.Name.File" with pattern "Some.Name." becomes "Some.Name.File"
    fn remove_consecutive_duplicates(name: &mut String, patterns: &[(Regex, String)]) {
        for (regex, replacement) in patterns {
            replace_regex(name, regex, regex::NoExpand(replacement.as_str()));
        }
    }

    /// Return whether `text` contains at least six ASCII digits.
    fn has_at_least_six_digits(text: &str) -> bool {
        text.chars().filter(char::is_ascii_digit).count() >= 6
    }

    /// Only retain alphanumeric characters and a few common filename characters.
    ///
    /// Combining marks are kept when they follow an allowed character,
    /// so a letter written in decomposed form, such as the one case conversion produces for "İ", survives.
    fn remove_special_characters(name: &mut String) {
        if name.is_ascii() {
            if !name.bytes().all(is_allowed_ascii_byte) {
                name.retain(|character| is_allowed_ascii_byte(character as u8));
            }
            collapse_consecutive_dots_in_place(name);
            Self::replace_separated_ampersands(name);
            return;
        }

        let is_allowed = |character: char| {
            character.is_alphanumeric()
                || character == '-'
                || character == '_'
                || character == '.'
                || character == '\''
                || character == '&'
        };
        let cleaned: String = name
            // Split the string into graphemes (for handling emojis and complex characters)
            .graphemes(true)
            .filter(|grapheme| {
                let mut characters = grapheme.chars();
                characters.next().is_some_and(is_allowed)
                    && characters.all(|character| is_allowed(character) || is_combining_mark(character))
            })
            .collect();

        *name = cleaned;
        // Removing a character can leave its neighbouring dots or an ampersand side by side,
        // so normalize them again before later steps match dates and words.
        collapse_consecutive_dots_in_place(name);
        Self::replace_separated_ampersands(name);
    }

    /// Remove random-looking identifier tokens from `name` while keeping resolutions and whitelisted names.
    fn remove_random_identifiers(name: &mut String) {
        *name = RE_IDENTIFIER
            .replace_all(name, |caps: &regex::Captures| {
                let matched_str = &caps[0];
                if Self::has_at_least_six_digits(matched_str)
                    && !RE_RESOLUTION.is_match(matched_str)
                    && !RESOLUTIONS.iter().any(|&number| matched_str.contains(number))
                    && !name.contains("hash2")
                {
                    String::new()
                } else {
                    matched_str.trim().to_string()
                }
            })
            .into_owned();
    }
}

/// Replace two or more consecutive dots with a single dot in place.
pub fn collapse_consecutive_dots_in_place(text: &mut String) {
    if let Some(first_run) = find_double_dot(text.as_bytes()) {
        *text = collapse_dots_from(text, first_run);
    }
}

/// Replace two or more consecutive dots with a single dot.
#[must_use]
pub fn collapse_consecutive_dots(text: &str) -> String {
    find_double_dot(text.as_bytes()).map_or_else(|| text.to_string(), |first_run| collapse_dots_from(text, first_run))
}

/// Replace two or more consecutive dots with a single dot,
/// then strip any leading or trailing dots.
pub fn remove_extra_dots(text: &mut String) {
    let trimmed = text.trim_matches('.');
    if trimmed.is_empty() {
        text.clear();
        return;
    }
    if let Some(first_run) = find_double_dot(trimmed.as_bytes()) {
        *text = collapse_dots_from(trimmed, first_run);
        return;
    }
    if trimmed.len() == text.len() {
        return;
    }
    if trimmed.as_ptr() == text.as_ptr() {
        text.truncate(trimmed.len());
    } else {
        *text = trimmed.to_string();
    }
}

/// Normalize a file extension by lowercasing it and mapping common aliases.
///
/// For example, `JPEG` becomes `jpg` and `TXT` becomes `txt`.
#[must_use]
pub fn normalize_extension(extension: &str) -> String {
    let lowered = extension.to_lowercase();
    match lowered.as_str() {
        "jpeg" => "jpg".to_string(),
        _ => lowered,
    }
}

/// Return whether `byte` is an allowed ASCII filename character retained by `remove_special_characters`.
const fn is_allowed_ascii_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'\'' | b'&')
}

/// Return the byte index of the first `".."` pair in `bytes`, or `None` if no consecutive dots exist.
fn find_double_dot(bytes: &[u8]) -> Option<usize> {
    bytes.windows(2).position(|pair| pair == b"..")
}

/// Collapse all runs of two or more dots in `text`, starting from the first known run at `first_run`.
fn collapse_dots_from(text: &str, first_run: usize) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(bytes.len());
    if let Some(prefix) = text.get(..=first_run) {
        output.push_str(prefix);
    }
    let mut index = first_run + 1;
    while index < bytes.len() {
        while bytes.get(index) == Some(&b'.') {
            index += 1;
        }
        let segment_start = index;
        while let Some(&byte) = bytes.get(index) {
            if byte == b'.' && bytes.get(index + 1) == Some(&b'.') {
                index += 1;
                break;
            }
            index += 1;
        }
        if let Some(segment) = text.get(segment_start..index) {
            output.push_str(segment);
        }
    }
    output
}

/// Return whether `haystack` contains the lowercase ASCII `needle` case-insensitively.
fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

/// Map one ASCII byte for the single-pass fast path of `DotFormat::apply_replacements`.
///
/// Returns [`DELETE_ASCII_BYTE`] for bytes to drop, `b'.'` for separators/brackets/exclamations/whitespace,
/// `b'\''` for normalized quotes, and the original byte otherwise.
const fn map_ascii_replacement_byte(byte: u8) -> u8 {
    match byte {
        b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r' | b'_' | b'-' | b'*' | b'~' | b'#' | b'$' | b';' | b'@' | b'+'
        | b'=' | b',' | b'[' | b'(' | b'{' | b']' | b')' | b'}' | b'!' => b'.',
        b'^' => DELETE_ASCII_BYTE,
        b'`' | b'"' => b'\'',
        other => other,
    }
}

/// Apply all ASCII single-character replacements and collapse consecutive dots in one pass,
/// avoiding allocation when `name` is already normalized.
fn apply_ascii_replacements_fast(name: &mut String) {
    let bytes = name.as_bytes();
    let mut needs_change = false;
    let mut prev_dot = false;
    for &byte in bytes {
        let mapped = map_ascii_replacement_byte(byte);
        if mapped != byte || (mapped == b'.' && prev_dot) {
            needs_change = true;
            break;
        }
        prev_dot = mapped == b'.';
    }
    if !needs_change {
        return;
    }

    let mut output = String::with_capacity(bytes.len());
    let mut last_was_dot = false;
    for &byte in bytes {
        let mapped = map_ascii_replacement_byte(byte);
        if mapped == DELETE_ASCII_BYTE {
            continue;
        }
        if mapped == b'.' {
            if last_was_dot {
                continue;
            }
            last_was_dot = true;
        } else {
            last_was_dot = false;
        }
        output.push(char::from(mapped));
    }
    *name = output;
}

/// Replace every occurrence of `pattern` in `name`, allocating only when it occurs.
fn replace_literal(name: &mut String, pattern: &str, replacement: &str) {
    if name.contains(pattern) {
        *name = name.replace(pattern, replacement);
    }
}

/// Replace every match of `regex` in `name`, allocating only when it matches.
fn replace_regex(name: &mut String, regex: &Regex, replacement: impl Replacer) {
    if let Cow::Owned(replaced) = regex.replace_all(name, replacement) {
        *name = replaced;
    }
}

#[cfg(test)]
mod collapse_consecutive_dots_tests {
    use super::*;

    #[test]
    fn no_dots() {
        assert_eq!(collapse_consecutive_dots("hello"), "hello");
    }

    #[test]
    fn single_dots_unchanged() {
        assert_eq!(collapse_consecutive_dots("a.b.c"), "a.b.c");
    }

    #[test]
    fn double_dots_collapsed() {
        assert_eq!(collapse_consecutive_dots("a..b"), "a.b");
    }

    #[test]
    fn triple_dots_collapsed() {
        assert_eq!(collapse_consecutive_dots("a...b"), "a.b");
    }

    #[test]
    fn many_consecutive_dots_collapsed() {
        assert_eq!(collapse_consecutive_dots("a.....b"), "a.b");
    }

    #[test]
    fn multiple_groups_of_dots() {
        assert_eq!(collapse_consecutive_dots("a..b...c..d"), "a.b.c.d");
    }

    #[test]
    fn empty_string() {
        assert_eq!(collapse_consecutive_dots(""), "");
    }

    #[test]
    fn only_dots() {
        assert_eq!(collapse_consecutive_dots("...."), ".");
    }

    #[test]
    fn filename_with_double_dots() {
        assert_eq!(collapse_consecutive_dots("video..1080p.mp4"), "video.1080p.mp4");
    }

    #[test]
    fn in_place_mutates_string() {
        let mut text = String::from("a..b...c");
        collapse_consecutive_dots_in_place(&mut text);
        assert_eq!(text, "a.b.c");
    }

    #[test]
    fn in_place_no_change_needed() {
        let mut text = String::from("a.b.c");
        collapse_consecutive_dots_in_place(&mut text);
        assert_eq!(text, "a.b.c");
    }

    #[test]
    fn trim_removes_leading_and_trailing_dots() {
        let mut text = String::from("..a..b..");
        remove_extra_dots(&mut text);
        assert_eq!(text, "a.b");
    }

    #[test]
    fn trim_only_dots_becomes_empty() {
        let mut text = String::from("....");
        remove_extra_dots(&mut text);
        assert_eq!(text, "");
    }

    #[test]
    fn trim_no_change_needed() {
        let mut text = String::from("a.b.c");
        remove_extra_dots(&mut text);
        assert_eq!(text, "a.b.c");
    }
}

#[cfg(test)]
mod test_dot_format {
    use std::sync::LazyLock;

    use regex::Regex;

    use super::*;

    static FORMATTER: LazyLock<DotFormat<'static>> = LazyLock::new(|| DotFormat::new(LazyLock::force(&DEFAULT_CONFIG)));

    static DEFAULT_CONFIG: LazyLock<DotRenameConfig> = LazyLock::new(DotRenameConfig::default);

    static REMOVE_RANDOM_CONFIG: LazyLock<DotRenameConfig> = LazyLock::new(|| DotRenameConfig {
        remove_random: true,
        ..Default::default()
    });

    static FORMATTER_REMOVE_RANDOM: LazyLock<DotFormat<'static>> =
        LazyLock::new(|| DotFormat::new(LazyLock::force(&REMOVE_RANDOM_CONFIG)));

    #[test]
    fn test_format_basic() {
        assert_eq!(FORMATTER.format_name("Some file"), "Some.File");
        assert_eq!(FORMATTER.format_name("some file"), "Some.File");
        assert_eq!(FORMATTER.format_name("word"), "Word");
        assert_eq!(FORMATTER.format_name("__word__"), "Word");
        assert_eq!(FORMATTER.format_name("testCAP CAP WORD GL"), "testCAP.CAP.WORD.GL");
        assert_eq!(FORMATTER.format_name("test CAP CAP WORD GL"), "Test.CAP.CAP.WORD.GL");
        assert_eq!(FORMATTER.format_name("CAP WORD GL"), "Cap.Word.Gl");
    }

    #[test]
    fn test_format_convert_case() {
        let config = DotRenameConfig {
            convert_case: true,
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);
        assert_eq!(formatter.format_name("CAP WORD GL"), "Cap.Word.Gl");
        assert_eq!(formatter.format_name("testCAP CAP WORD GL"), "Testcap.Cap.Word.Gl");
        assert_eq!(formatter.format_name("test CAP CAP WORD GL"), "Test.Cap.Cap.Word.Gl");
    }

    #[test]
    fn test_format_name_with_newlines() {
        assert_eq!(
            FORMATTER.format_name("Meeting \tNotes \n(2023) - Draft\r\n"),
            "Meeting.Notes.2023.Draft"
        );
    }

    #[test]
    fn test_format_name_no_brackets() {
        assert_eq!(FORMATTER.format_name("John Doe - Document"), "John.Doe.Document");
    }

    #[test]
    fn test_format_name_with_brackets() {
        assert_eq!(
            FORMATTER.format_name("Project Report - [Final Version]"),
            "Project.Report.Final.Version"
        );
        assert_eq!(
            FORMATTER.format_name("Code {Snippet} (example)"),
            "Code.Snippet.Example"
        );
    }

    #[test]
    fn test_format_name_with_parentheses() {
        assert_eq!(
            FORMATTER.format_name("Meeting Notes (2023) - Draft"),
            "Meeting.Notes.2023.Draft"
        );
    }

    #[test]
    fn test_format_name_with_extra_dots() {
        assert_eq!(FORMATTER.format_name("file..with...dots"), "File.With.Dots");
        assert_eq!(
            FORMATTER.format_name("...leading.and.trailing.dots..."),
            "Leading.and.Trailing.Dots"
        );
    }

    #[test]
    fn test_format_name_with_exclamations() {
        assert_eq!(FORMATTER.format_name("Exciting!Document!!"), "Exciting.Document");
        assert_eq!(FORMATTER.format_name("Hello!!!World!!"), "Hello.World");
    }

    #[test]
    fn test_format_name_with_dotcom() {
        assert_eq!(
            FORMATTER.format_name("visit.website.com.for.details"),
            "Visit.Website.for.Details"
        );
        assert_eq!(
            FORMATTER.format_name("Contact us at email@domain.net"),
            "Contact.Us.at.Email.Domain"
        );
        assert_eq!(FORMATTER.format_name("Contact.company.test"), "Contact.Company.Test");
    }

    #[test]
    fn test_format_name_removes_www_only_at_word_start() {
        assert_eq!(FORMATTER.format_name("www.website.com.video"), "Website.Video");
        assert_eq!(FORMATTER.format_name("Clip www.www.site"), "Clip.Site");
        assert_eq!(FORMATTER.format_name("Awww.Cute.Cat"), "Awww.Cute.Cat");
    }

    #[test]
    fn test_format_name_with_combined_cases() {
        assert_eq!(
            FORMATTER.format_name("Amazing [Stuff]!! Visit my.site.com..now"),
            "Amazing.Stuff.Visit.My.Site.Now"
        );
    }

    #[test]
    fn test_format_name_with_weird_characters() {
        assert_eq!(
            FORMATTER.format_name("Weird-Text-~File-Name-@Example#"),
            "Weird.Text.File.Name.Example"
        );
    }

    #[test]
    fn test_format_name_empty_string() {
        assert_eq!(FORMATTER.format_name(""), "");
    }

    #[test]
    fn test_format_name_no_changes() {
        assert_eq!(FORMATTER.format_name("SingleWord"), "SingleWord");
    }

    #[test]
    fn test_format_name_full_resolution() {
        assert_eq!(
            FORMATTER_REMOVE_RANDOM.format_name("test.string.with resolution. 1234x900"),
            "Test.String.With.Resolution.1234x900"
        );
        assert_eq!(
            FORMATTER_REMOVE_RANDOM.format_name("resolution 719x719"),
            "Resolution.719x719"
        );
        assert_eq!(
            FORMATTER_REMOVE_RANDOM.format_name("resolution 122225x719"),
            "Resolution"
        );
    }

    #[test]
    fn test_move_to_start() {
        let config = DotRenameConfig {
            move_to_start: vec![Regex::new(r"\bTest\b").unwrap()],
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);
        assert_eq!(
            formatter.format_name("This is a test string test"),
            "Test.This.Is.a.String.Test"
        );
        assert_eq!(
            formatter.format_name("Test.This.Is.a.test.string.test"),
            "Test.This.Is.a.Test.String.Test"
        );
        assert_eq!(formatter.format_name("test"), "Test");
        assert_eq!(formatter.format_name("Test"), "Test");
        assert_eq!(
            formatter.format_name("TestOther should not be broken"),
            "TestOther.Should.Not.Be.Broken"
        );
        assert_eq!(formatter.format_name("Test-Something-else"), "Test.Something.Else");
    }

    #[test]
    fn test_move_to_end() {
        let config = DotRenameConfig {
            move_to_end: vec![Regex::new(r"\bTest\b").unwrap()],
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);
        assert_eq!(
            formatter.format_name("This is a test string test"),
            "This.Is.a.String.Test"
        );
        assert_eq!(
            formatter.format_name("Test.This.Is.a.test.string.test"),
            "This.Is.a.String.Test"
        );
        assert_eq!(formatter.format_name("test"), "Test");
        assert_eq!(formatter.format_name("Test"), "Test");
    }

    #[test]
    fn test_move_to_end_word_boundary() {
        let config = DotRenameConfig {
            move_to_end: vec![Regex::new(r"(?i)\bav1\b").unwrap()],
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);
        // Should not match "av1" embedded inside a word
        assert_eq!(
            formatter.format_name("0habwjvd71npnljav1rl8.1080p"),
            "0habwjvd71npnljav1rl8.1080p"
        );
        // Should match "av1" as a standalone word
        assert_eq!(
            formatter.format_name("video.1080p.av1.something"),
            "Video.1080p.Something.Av1"
        );
    }

    #[test]
    fn test_remove_identifier() {
        assert_eq!(
            FORMATTER_REMOVE_RANDOM.format_name("This is a string test ^[640e54a564228]"),
            "This.Is.a.String.Test"
        );
        assert_eq!(
            FORMATTER_REMOVE_RANDOM.format_name("This.Is.a.test.string.65f09e4248e03..."),
            "This.Is.a.Test.String"
        );
        assert_eq!(FORMATTER_REMOVE_RANDOM.format_name("test Ph5d9473a841fe9"), "Test");
        assert_eq!(FORMATTER_REMOVE_RANDOM.format_name("Test-355989849"), "Test");
    }

    #[test]
    fn test_format_date() {
        assert_eq!(
            FORMATTER.format_name("This is a test string test 1.1.2014"),
            "This.Is.a.Test.String.Test.2014.01.01"
        );
        assert_eq!(
            FORMATTER.format_name("Test.This.Is.a.test.string.test.30.05.2020"),
            "Test.This.Is.a.Test.String.Test.2020.05.30"
        );
        assert_eq!(
            FORMATTER.format_name("Testing date 30.05.2020 in the middle"),
            "Testing.Date.2020.05.30.in.the.Middle"
        );
    }

    #[test]
    fn test_format_date_mm_dd_yyyy() {
        // MM.DD.YYYY format where day > 12 (unambiguous American date format)
        assert_eq!(FORMATTER.format_name("01.26.2019.2160p.x264"), "2019.01.26.2160p.x264");
        assert_eq!(
            FORMATTER.format_name("video 03.15.2020 1080p"),
            "Video.2020.03.15.1080p"
        );
        assert_eq!(
            FORMATTER.format_name("12.25.2021.holiday.video"),
            "2021.12.25.Holiday.Video"
        );
        assert_eq!(
            FORMATTER.format_name("clip 06.30.2022 720p x265"),
            "Clip.2022.06.30.720p.x265"
        );
        // Day 31 with resolution
        assert_eq!(FORMATTER.format_name("file 07.31.2019 480p"), "File.2019.07.31.480p");
        // Day 13 (minimum unambiguous day)
        assert_eq!(FORMATTER.format_name("test 01.13.2023"), "Test.2023.01.13");
    }

    #[test]
    fn test_format_date_with_adjacent_resolution() {
        // Resolution labels adjacent to dates should not interfere with date parsing
        assert_eq!(FORMATTER.format_name("01.26.2019.2160p.x264"), "2019.01.26.2160p.x264");
        assert_eq!(FORMATTER.format_name("02.14.2020.1440p.hevc"), "2020.02.14.1440p.Hevc");
        assert_eq!(
            FORMATTER.format_name("11.22.2018.1080p.bluray"),
            "2018.11.22.1080p.Bluray"
        );
        assert_eq!(FORMATTER.format_name("04.28.2017.360p.web"), "2017.04.28.360p.Web");
    }

    #[test]
    fn test_format_date_year_first() {
        let config = DotRenameConfig {
            date_starts_with_year: true,
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);

        assert_eq!(
            formatter.format_name("This is a test string test 1.1.2014"),
            "This.Is.a.Test.String.Test.2014.01.01"
        );
        assert_eq!(
            formatter.format_name("Test.This.Is.a.test.string.test.30.05.2020"),
            "Test.This.Is.a.Test.String.Test.2020.05.30"
        );
        assert_eq!(
            formatter.format_name("Test.This.Is.a.test.string.test.24.02.20"),
            "Test.This.Is.a.Test.String.Test.2024.02.20"
        );
        assert_eq!(
            formatter.format_name("Testing date 16.10.20 in the middle"),
            "Testing.Date.2016.10.20.in.the.Middle"
        );
    }

    #[test]
    fn case_insensitive_prefix_and_suffix_handle_unicode_lowercase_length_changes() {
        let lowercase_i_with_dot = format!("i{}", '\u{307}');
        assert_eq!(
            DotFormat::apply_prefix("İ.name", &lowercase_i_with_dot),
            format!("{lowercase_i_with_dot}.name")
        );
        assert_eq!(
            FORMATTER.apply_suffix("name.İ", &lowercase_i_with_dot),
            format!("name.{lowercase_i_with_dot}")
        );
    }

    #[test]
    fn test_prefix_dir() {
        let config = DotRenameConfig {
            prefix: Some("Test.One.Two".to_string()),
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);

        assert_eq!(formatter.format_name("example"), "Test.One.Two.Example");
        assert_eq!(formatter.format_name("two example"), "Test.One.Two.Example");
        assert_eq!(formatter.format_name("1"), "Test.One.Two.1");
        assert_eq!(formatter.format_name("Test one  two three"), "Test.One.Two.Three");
        assert_eq!(formatter.format_name("three"), "Test.One.Two.Three");
        assert_eq!(formatter.format_name("test.one.two"), "Test.One.Two");
        assert_eq!(formatter.format_name(" test one two "), "Test.One.Two");
        assert_eq!(formatter.format_name("Test.One.Two"), "Test.One.Two");
    }

    #[test]
    fn test_starts_with_five_or_more_digits() {
        assert!(
            DotFormat::starts_with_five_or_more_digits("12345 Content"),
            "5 digits with a space should match"
        );
        assert!(
            DotFormat::starts_with_five_or_more_digits("123456789.Content"),
            "9 digits should match"
        );
        assert!(
            DotFormat::starts_with_five_or_more_digits("37432195.Video"),
            "8 digits should match"
        );
        assert!(
            !DotFormat::starts_with_five_or_more_digits("1234.Content"),
            "4 digits should not match"
        );
        assert!(
            !DotFormat::starts_with_five_or_more_digits("Content.12345"),
            "digits not at start should not match"
        );
        assert!(
            !DotFormat::starts_with_five_or_more_digits("12345Content"),
            "digits without a boundary should not match"
        );
    }

    #[test]
    fn test_prefix_dir_with_leading_digits() {
        // Build regex patterns for prefix directory date reordering
        let escaped_name = regex::escape("Prefix");
        let prefix_regex_start_full_date = Regex::new(&format!(
            "^({escaped_name}\\.)(.{{1,32}}?\\.)((20(?:0[0-9]|1[0-9]|2[0-5]))\\.(?:1[0-2]|0?[1-9])\\.(?:[12]\\d|3[01]|0?[1-9])\\.)",
        ))
        .expect("Failed to compile prefix dir full date regex");

        let prefix_regex_start_year = Regex::new(&format!(
            "^({escaped_name}\\.)(.{{1,32}}?\\.)((20(?:0[0-9]|1[0-9]|2[0-5]))\\.)",
        ))
        .expect("Failed to compile prefix dir year regex");

        let prefix_regex_end_full_date = Regex::new(&format!(
            "({escaped_name}\\.)((20(?:0[0-9]|1[0-9]|2[0-5]))\\.(?:1[0-2]|0?[1-9])\\.(?:[12]\\d|3[01]|0?[1-9])\\.)(.{{1,32}}?)$",
        ))
        .expect("Failed to compile prefix dir end full date regex");

        let prefix_regex_end_year = Regex::new(&format!(
            "({escaped_name}\\.)((20(?:0[0-9]|1[0-9]|2[0-5]))\\.)(.{{1,32}}?)$",
        ))
        .expect("Failed to compile prefix dir end year regex");

        let regexes = vec![
            (prefix_regex_start_full_date, "$2$3$1".to_string()),
            (prefix_regex_start_year, "$2$3$1".to_string()),
            (prefix_regex_end_full_date, "$2$1$4".to_string()),
            (prefix_regex_end_year, "$2$1$4".to_string()),
        ];

        let config = DotRenameConfig {
            prefix: Some("Prefix".to_string()),
            regex_replace_after: regexes,
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);

        // 5+ digits at start should NOT be reordered (prefix stays at start)
        assert_eq!(
            formatter.format_name("12345 content 2024.01.15 rest"),
            "Prefix.12345.Content.2024.01.15.Rest",
            "5+ digits should keep prefix at start"
        );

        // Real-world example: 8-digit ID with date should keep prefix at start
        assert_eq!(
            formatter.format_name("37432195_video_2021-06-28_18-24"),
            "Prefix.37432195.Video.2021.06.28.18.24",
            "8-digit ID should keep prefix at start"
        );

        // 4 digits at start SHOULD be reordered (prefix moves after date)
        assert_eq!(
            formatter.format_name("1234 content 2024.01.15 rest"),
            "1234.Content.2024.01.15.Prefix.Rest",
            "4 digits should allow reordering"
        );

        // Content without leading digits should be reordered
        assert_eq!(
            formatter.format_name("content 2024.01.15 rest"),
            "Content.2024.01.15.Prefix.Rest",
            "No leading digits should allow reordering"
        );
    }

    #[test]
    fn test_prefix_dir_start_option() {
        // With prefix_dir_start = true, no reordering regexes are added
        let config = DotRenameConfig {
            prefix: Some("Prefix".to_string()),
            prefix_dir_start: true,
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);

        assert_eq!(
            formatter.format_name("content 2024.01.15 rest"),
            "Prefix.Content.2024.01.15.Rest",
            "prefix_dir_start should keep prefix at start"
        );

        assert_eq!(
            formatter.format_name("1234 content 2024.01.15 rest"),
            "Prefix.1234.Content.2024.01.15.Rest",
            "prefix_dir_start should keep prefix at start even with 4 digits"
        );

        assert_eq!(
            formatter.format_name("37432195_video_2021-06-28_18-24"),
            "Prefix.37432195.Video.2021.06.28.18.24",
            "prefix_dir_start should keep prefix at start for numeric IDs"
        );
    }

    #[test]
    fn test_prefix_with_explicit_name() {
        let config = DotRenameConfig {
            prefix: Some("My.Prefix".to_string()),
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);

        assert_eq!(formatter.format_name("some file name"), "My.Prefix.Some.File.Name");
        assert_eq!(formatter.format_name("another_file"), "My.Prefix.Another.File");
    }

    #[test]
    fn test_suffix_with_explicit_name() {
        let config = DotRenameConfig {
            suffix: Some("My.Suffix".to_string()),
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);

        assert_eq!(formatter.format_name("some file name"), "Some.File.Name.My.Suffix");
        assert_eq!(formatter.format_name("another_file"), "Another.File.My.Suffix");
    }

    #[test]
    fn test_format_name_without_prefix_suffix() {
        let formatter = DotFormat::new(&DEFAULT_CONFIG);

        assert_eq!(
            formatter.format_name_without_prefix_suffix("Some_File_Name"),
            "Some.File.Name"
        );
        assert_eq!(
            formatter.format_name_without_prefix_suffix("test 2024-01-15 video"),
            "Test.2024.01.15.Video"
        );
    }

    #[test]
    fn test_prefix_and_suffix_together() {
        let config = DotRenameConfig {
            prefix: Some("Prefix".to_string()),
            suffix: Some("Suffix".to_string()),
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);

        let result = formatter.format_name("file name");
        assert_eq!(result, "Prefix.File.Name.Suffix");
    }

    #[test]
    fn test_prefix_already_present_in_filename() {
        let config = DotRenameConfig {
            prefix: Some("Artist.Name".to_string()),
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);

        assert_eq!(
            formatter.format_name("Artist Name - Song Title"),
            "Artist.Name.Song.Title"
        );
        assert_eq!(
            formatter.format_name("artist.name.song.title"),
            "Artist.Name.Song.Title"
        );
    }

    #[test]
    fn test_suffix_already_present_in_filename() {
        let config = DotRenameConfig {
            suffix: Some("2024".to_string()),
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);

        assert_eq!(formatter.format_name("song title 2024"), "Song.Title.2024");
    }
}

#[cfg(test)]
mod written_date_tests {
    use super::*;

    #[test]
    fn test_single_date() {
        let mut input = "Mar.23.2016".to_string();
        DotFormat::convert_written_date_format(&mut input);
        assert_eq!(input, "2016.03.23");

        let mut input = "23.mar.2016".to_string();
        DotFormat::convert_written_date_format(&mut input);
        assert_eq!(input, "2016.03.23");

        let mut input = "March.1.2011".to_string();
        DotFormat::convert_written_date_format(&mut input);
        assert_eq!(input, "2011.03.01");

        let mut input = "1.March.2011".to_string();
        DotFormat::convert_written_date_format(&mut input);
        assert_eq!(input, "2011.03.01");

        let mut input = "December.20.2023".to_string();
        DotFormat::convert_written_date_format(&mut input);
        assert_eq!(input, "2023.12.20");

        let mut input = "20.December.2023".to_string();
        DotFormat::convert_written_date_format(&mut input);
        assert_eq!(input, "2023.12.20");
    }

    #[test]
    fn test_multiple_dates() {
        let mut input = "Mar.23.2016 Jun.17.2015".to_string();
        DotFormat::convert_written_date_format(&mut input);
        assert_eq!(input, "2016.03.23 2015.06.17");
    }

    #[test]
    fn test_mixed_text() {
        let mut input = "Event on Apr.5.2021 at noon".to_string();
        DotFormat::convert_written_date_format(&mut input);
        assert_eq!(input, "Event on 2021.04.05 at noon");
    }

    #[test]
    fn test_edge_case_single_digit_day() {
        let mut input = "Jan.03.2020".to_string();
        DotFormat::convert_written_date_format(&mut input);
        assert_eq!(input, "2020.01.03");
    }

    #[test]
    fn test_no_date_in_text() {
        let mut input = "This text has no date".to_string();
        DotFormat::convert_written_date_format(&mut input);
        assert_eq!(input, "This text has no date");
    }

    #[test]
    fn test_leading_and_trailing_spaces() {
        let mut input = "Something.Feb.Jun.09.2022".to_string();
        DotFormat::convert_written_date_format(&mut input);
        assert_eq!(input, "Something.Feb.2022.06.09");
    }

    #[test]
    fn non_ascii_digits_are_not_treated_as_a_date() {
        let mut input = "Jan.\u{663}.2020".to_string();
        DotFormat::convert_written_date_format(&mut input);
        assert_eq!(input, "Jan.\u{663}.2020");

        let mut input = "\u{ff13}.March.2020".to_string();
        DotFormat::convert_written_date_format(&mut input);
        assert_eq!(input, "\u{ff13}.March.2020");
    }

    #[test]
    fn format_name_keeps_non_ascii_digits_in_a_written_date() {
        let config = DotRenameConfig::default();
        let formatter = DotFormat::new(&config);
        assert_eq!(formatter.format_name("Jan \u{663} 2020"), "Jan.\u{663}.2020");
    }
}

#[cfg(test)]
mod move_date_tests {
    use std::sync::LazyLock;

    use super::*;

    static MOVE_DATE_CONFIG: LazyLock<DotRenameConfig> = LazyLock::new(|| DotRenameConfig {
        move_date_after_prefix: vec!["Test".to_string(), "Prefix".to_string()],
        date_starts_with_year: true,
        ..Default::default()
    });

    static FORMATTER: LazyLock<DotFormat<'static>> =
        LazyLock::new(|| DotFormat::new(LazyLock::force(&MOVE_DATE_CONFIG)));

    #[test]
    fn test_valid_date() {
        assert_eq!(
            FORMATTER.format_name("Test something 2010.11.16"),
            "Test.2010.11.16.Something"
        );
        assert_eq!(
            FORMATTER.format_name("Test something 1080p 2010.11.16"),
            "Test.2010.11.16.Something.1080p"
        );
    }

    #[test]
    fn test_short_date() {
        assert_eq!(
            FORMATTER.format_name("Test something else 25.05.30"),
            "Test.2025.05.30.Something.Else"
        );
    }

    #[test]
    fn test_no_match_with_valid_date() {
        assert_eq!(
            FORMATTER.format_name("something else 2024.01.01"),
            "Something.Else.2024.01.01"
        );
        assert_eq!(
            FORMATTER.format_name("something else 2160p 24.05.28"),
            "Something.Else.2160p.2024.05.28"
        );
    }

    #[test]
    fn non_ascii_digit_year_is_not_moved() {
        assert_eq!(
            FORMATTER.format_name("Test something 20\u{662}\u{663}"),
            "Test.Something.20\u{662}\u{663}"
        );
    }

    #[test]
    fn prefix_that_contains_the_year_does_not_panic() {
        let config = DotRenameConfig {
            move_date_after_prefix: vec!["Show.2021".to_string()],
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);
        assert_eq!(formatter.format_name("Show 2021"), "Show.2021");
        assert_eq!(formatter.format_name("Show 2021 Live"), "Show.2021.Live");
    }

    #[test]
    fn prefix_that_contains_a_full_date_does_not_panic() {
        let config = DotRenameConfig {
            move_date_after_prefix: vec!["Show.2021.05.06".to_string()],
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);
        assert_eq!(formatter.format_name("Show 2021.05.06"), "Show.2021.05.06");
    }
}

#[cfg(test)]
mod test_remove_from_start {
    use std::sync::LazyLock;

    use super::*;
    use crate::DotsConfig;

    static REMOVE_START_CONFIG: LazyLock<DotRenameConfig> = LazyLock::new(|| DotRenameConfig {
        remove_from_start: DotsConfig::compile_remove_from_start_patterns(vec!["Test".to_string(), "test".to_string()])
            .unwrap(),
        ..Default::default()
    });

    static FORMATTER: LazyLock<DotFormat<'static>> =
        LazyLock::new(|| DotFormat::new(LazyLock::force(&REMOVE_START_CONFIG)));

    #[test]
    fn test_no_patterns() {
        assert_eq!(FORMATTER.format_name("test.string.test"), "String.Test");
    }

    #[test]
    fn test_single_occurrence() {
        assert_eq!(FORMATTER.format_name("test.string"), "Test.String");
    }

    #[test]
    fn test_multiple_occurrences() {
        assert_eq!(FORMATTER.format_name("test.string.test.test"), "String.Test");
        assert_eq!(
            FORMATTER.format_name("test.string.test.something.test"),
            "String.Something.Test"
        );
    }

    #[test]
    fn test_partial_word_match() {
        assert_eq!(FORMATTER.format_name("testing.test.contest"), "Testing.Test.Contest");
    }

    #[test]
    fn test_consecutive_patterns() {
        assert_eq!(FORMATTER.format_name("test.test.test.test"), "Test");
    }
}

#[cfg(test)]
mod test_deduplicate_patterns {
    use std::sync::LazyLock;

    use regex::Regex;

    use super::*;

    static DEDUP_CONFIG: LazyLock<DotRenameConfig> = LazyLock::new(|| DotRenameConfig {
        replace: vec![("SomeName.".to_string(), "Some.Name.".to_string())],
        deduplicate_patterns: vec![(
            Regex::new(r"(Some\.Name\.){2,}").expect("valid regex"),
            "Some.Name.".to_string(),
        )],
        ..Default::default()
    });

    static FORMATTER: LazyLock<DotFormat<'static>> = LazyLock::new(|| DotFormat::new(LazyLock::force(&DEDUP_CONFIG)));

    #[test]
    fn test_no_duplicates() {
        assert_eq!(FORMATTER.format_name("Some.Name.File"), "Some.Name.File");
    }

    #[test]
    fn test_double_duplicate() {
        assert_eq!(FORMATTER.format_name("SomeName.SomeName.File"), "Some.Name.File");
        assert_eq!(FORMATTER.format_name("SomeName.Some.Name.File"), "Some.Name.File");
        assert_eq!(
            FORMATTER.format_name("Some.SomeName.Some.Name.File"),
            "Some.Some.Name.File"
        );
        assert_eq!(
            FORMATTER.format_name("Something.SomeName.Some.Name.File"),
            "Something.Some.Name.File"
        );
    }

    #[test]
    fn test_triple_duplicate() {
        assert_eq!(
            FORMATTER.format_name("SomeName.SomeName.SomeName.File"),
            "Some.Name.File"
        );
        assert_eq!(
            FORMATTER.format_name("SomeName.SomeName.Some.Name.File"),
            "Some.Name.File"
        );
        assert_eq!(FORMATTER.format_name("SomeName.File"), "Some.Name.File");
        assert_eq!(FORMATTER.format_name("Some.Name.File"), "Some.Name.File");
    }

    #[test]
    fn test_substitute_creates_duplicate() {
        assert_eq!(FORMATTER.format_name("Some.Name.SomeName.File"), "Some.Name.File");
    }

    #[test]
    fn test_mixed_case_duplicates() {
        let config = DotRenameConfig {
            deduplicate_patterns: vec![(Regex::new(r"(Test\.){2,}").expect("valid regex"), "Test.".to_string())],
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);
        assert_eq!(formatter.format_name("Test.Test.File"), "Test.File");
    }
}

#[cfg(test)]
mod normalize_extension_tests {
    use super::*;

    #[test]
    fn lowercases_extension() {
        assert_eq!(normalize_extension("TXT"), "txt");
        assert_eq!(normalize_extension("Mp4"), "mp4");
    }

    #[test]
    fn maps_jpeg_to_jpg() {
        assert_eq!(normalize_extension("jpeg"), "jpg");
        assert_eq!(normalize_extension("JPEG"), "jpg");
        assert_eq!(normalize_extension("Jpeg"), "jpg");
    }

    #[test]
    fn returns_already_normal_extension() {
        assert_eq!(normalize_extension("jpg"), "jpg");
        assert_eq!(normalize_extension("png"), "png");
        assert_eq!(normalize_extension("mp4"), "mp4");
    }

    #[test]
    fn handles_empty_extension() {
        assert_eq!(normalize_extension(""), "");
    }
}

#[cfg(test)]
mod test_idempotent_formatting {
    use super::*;

    /// Names that once formatted differently on a second run.
    const NAMES: &[&str] = &[
        "&[&",
        "Tom & & Jerry",
        "İ[2021",
        "Movie[&😀[Movie",
        "Show 30 😀 2021",
        "Jan[25.05.30[2021Movie",
        "é&Jan.3.2020[",
    ];

    #[test]
    fn formatting_twice_gives_the_same_name() {
        let config = DotRenameConfig::default();
        let formatter = DotFormat::new(&config);
        for name in NAMES {
            let once = formatter.format_name(name);
            assert_eq!(formatter.format_name(&once), once, "{name:?}");
            let directory = formatter.format_directory_name(name);
            assert_eq!(formatter.format_directory_name(&directory), directory, "{name:?}");
        }
    }

    #[test]
    fn adjacent_ampersands_all_become_and() {
        let config = DotRenameConfig::default();
        let formatter = DotFormat::new(&config);
        assert_eq!(formatter.format_name("Tom & & Jerry"), "Tom.and.and.Jerry");
    }

    #[test]
    fn move_date_after_prefix_does_not_move_second_year_ahead_of_full_date() {
        let config = DotRenameConfig {
            move_date_after_prefix: vec!["Test.".to_string()],
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);
        assert_eq!(
            formatter.format_name("Test something 1998.05.06 2020"),
            "Test.1998.05.06.Something.2020"
        );
    }

    #[test]
    fn decomposed_letters_are_kept_and_composed() {
        let config = DotRenameConfig::default();
        let formatter = DotFormat::new(&config);
        assert_eq!(formatter.format_name("Cafe\u{301} 2021"), "Café.2021");
        assert_eq!(formatter.format_name("İstanbul"), "İstanbul");
    }

    #[test]
    fn removed_characters_do_not_leave_double_dots_before_a_date() {
        let config = DotRenameConfig::default();
        let formatter = DotFormat::new(&config);
        assert_eq!(
            formatter.format_name("Show 05.30 😀 2021"),
            formatter.format_name("Show 05.30 2021")
        );
    }

    #[test]
    fn unicode_long_s_in_written_month_does_not_panic() {
        let config = DotRenameConfig::default();
        let formatter = DotFormat::new(&config);
        let _ = formatter.format_name("ſep 15 2020");
        let _ = formatter.format_name("Auguſt 15 2020");
        let _ = formatter.format_name("15 ſep 2020");
        let _ = formatter.format_name("15 Auguſt 2020");
    }
}

#[cfg(test)]
mod test_names_without_replacements {
    use regex::Regex;

    use super::*;

    #[test]
    fn already_formatted_name_is_unchanged() {
        let config = DotRenameConfig::default();
        let formatter = DotFormat::new(&config);

        assert_eq!(formatter.format_name("Plain.Name.2024.01.15"), "Plain.Name.2024.01.15");
        assert_eq!(formatter.format_name("Word"), "Word");
    }

    #[test]
    fn configured_replacements_that_do_not_match_leave_the_name_unchanged() {
        let config = DotRenameConfig {
            pre_replace: vec![("zzz".to_string(), "y".to_string())],
            replace: vec![("qqq".to_string(), "w".to_string())],
            regex_replace: vec![(Regex::new("[0-9]{9}").unwrap(), "n".to_string())],
            regex_replace_after: vec![(Regex::new("^Nothing[0-9]").unwrap(), "x".to_string())],
            deduplicate_patterns: vec![(Regex::new(r"(Plain\.){2,}").unwrap(), "Plain.".to_string())],
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);

        assert_eq!(formatter.format_name("Plain.Name.Here"), "Plain.Name.Here");
        assert_eq!(
            formatter.format_name_without_prefix_suffix("Plain.Name.Here"),
            "Plain.Name.Here"
        );
    }

    #[test]
    fn matching_replacements_still_apply() {
        let config = DotRenameConfig {
            pre_replace: vec![("Old".to_string(), "New".to_string())],
            replace: vec![("Name".to_string(), "Title".to_string())],
            regex_replace: vec![(Regex::new("[0-9]{3}").unwrap(), "Num".to_string())],
            regex_replace_after: vec![(Regex::new(r"^(\w+)\.(\w+)").unwrap(), "$2.$1".to_string())],
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);

        assert_eq!(formatter.format_name("Old Name 123"), "Title.New.Num");
    }

    #[test]
    fn trimmed_and_encoding_names_format_as_before() {
        let config = DotRenameConfig::default();
        let formatter = DotFormat::new(&config);

        assert_eq!(formatter.format_name(".Show.X265."), "Show.x265");
        assert_eq!(formatter.format_name("show x264 X265"), "Show.x264.x265");
    }
}

#[cfg(test)]
mod test_replacement_normalization_and_no_expand {
    use regex::Regex;

    use super::*;

    #[test]
    fn deduplicate_patterns_treats_dollar_signs_literally() {
        let config = DotRenameConfig {
            deduplicate_patterns: vec![(
                Regex::new(r"(Foo\$1\.){2,}").expect("valid regex"),
                "Foo$1.".to_string(),
            )],
            ..Default::default()
        };
        let mut name = String::from("Foo$1.Foo$1.Bar");
        DotFormat::remove_consecutive_duplicates(&mut name, &config.deduplicate_patterns);
        assert_eq!(name, "Foo$1.Bar");
    }

    #[test]
    fn replace_matches_spaced_and_case_folded_patterns() {
        let spaced_config = DotRenameConfig {
            replace: vec![("some words".to_string(), String::new())],
            ..Default::default()
        };
        let spaced = DotFormat::new(&spaced_config);
        assert_eq!(spaced.format_name("my some words file"), "My.File");
        assert_eq!(spaced.format_name("my.some.words.file"), "My.File");
        assert_eq!(spaced.format_name("my_some_words_file"), "My.File");

        let case_config = DotRenameConfig {
            convert_case: true,
            replace: vec![("FOO".to_string(), String::new())],
            ..Default::default()
        };
        let cased = DotFormat::new(&case_config);
        assert_eq!(cased.format_name("my_FOO_file"), "My.File");
        assert_eq!(cased.format_name("my_foo_file"), "My.File");
    }
}

#[cfg(test)]
mod test_format_mutation_gaps {
    use super::*;
    use crate::DotsConfig;

    #[test]
    fn format_name_without_prefix_suffix_runs_all_reordering_and_removal_steps() {
        let config = DotRenameConfig {
            move_to_start: DotsConfig::compile_word_boundary_patterns(vec!["Lead".to_string()]).unwrap(),
            move_to_end: DotsConfig::compile_word_boundary_patterns(vec!["Tail".to_string()]).unwrap(),
            move_date_after_prefix: vec!["Lead.".to_string()],
            remove_from_start: DotsConfig::compile_remove_from_start_patterns(vec!["Junk".to_string()]).unwrap(),
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);

        assert_eq!(
            formatter.format_name_without_prefix_suffix("Junk.Junk.Tail.Title.Lead.2023.05.01"),
            "Lead.2023.05.01.Junk.Title.Tail"
        );
    }

    #[test]
    fn normalize_literal_pattern_distinguishes_dots_from_dotless_separators() {
        assert_eq!(DotFormat::normalize_literal_pattern(".", false), Some(".".to_string()));
        assert_eq!(DotFormat::normalize_literal_pattern(" ", false), None);
        assert_eq!(DotFormat::normalize_literal_pattern("@@@", false), None);
    }

    #[test]
    fn move_date_after_prefix_moves_valid_standalone_year_and_skips_future_year() {
        let config = DotRenameConfig {
            move_date_after_prefix: vec!["Studio.".to_string()],
            ..Default::default()
        };
        let formatter = DotFormat::new(&config);

        assert_eq!(formatter.format_name("Studio.Clip.2020"), "Studio.2020.Clip");
        assert_eq!(formatter.format_name("Studio.Clip.2099"), "Studio.Clip.2099");
    }

    #[test]
    fn apply_prefix_handles_existing_leading_and_middle_prefix() {
        assert_eq!(DotFormat::apply_prefix("Show.Episode", "Show"), "Show.Episode");
        assert_eq!(
            DotFormat::apply_prefix("Episode.Show.Part", "Show"),
            "Show.Episode..Part"
        );
    }

    #[test]
    fn remove_special_characters_retains_underscores_and_ampersands() {
        let mut text = String::from("a_b&c@d");
        DotFormat::remove_special_characters(&mut text);
        assert_eq!(text, "a_b&cd");
    }

    #[test]
    fn ascii_fast_replacements_match_reference_pipeline_across_all_ascii_bytes() {
        fn reference_apply_replacements(input: &str) -> String {
            let mut name = input.to_string();
            for (pattern, replacement) in REPLACE {
                replace_literal(&mut name, pattern, replacement);
            }
            replace_regex(&mut name, &RE_WWW_PREFIX, "");
            replace_regex(&mut name, &RE_BRACKETS, ".");
            replace_regex(&mut name, &RE_DOTCOM, ".");
            replace_regex(&mut name, &RE_EXCLAMATION, ".");
            replace_regex(&mut name, &RE_WHITESPACE, ".");
            let consecutive = Regex::new(r"\.{2,}").unwrap();
            replace_regex(&mut name, &consecutive, ".");
            DotFormat::replace_separated_ampersands(&mut name);
            name
        }

        // Every single ASCII byte surrounded by dots and letters.
        for byte in 0u8..128 {
            let ch = char::from(byte);
            for sample in [format!("a{ch}b"), format!("a.{ch}.b"), format!("{ch}{ch}")] {
                let mut fast = sample.clone();
                DotFormat::apply_replacements(&mut fast);
                assert_eq!(fast, reference_apply_replacements(&sample), "mismatch for {sample:?}");
            }
        }

        for sample in [
            "Movie Title (2023) [1080p] - Final!!",
            "a - & - b",
            "a.^.&.b",
            "a..&.b",
            "visit.website.com.for.details",
            "www_example_net_rq",
            "a^b^c..d...e",
            "Plain.Name.2024.01.15",
            "Cafe\u{301} – [2024] ｜ \"Draft\" `1`",
        ] {
            let mut fast = sample.to_string();
            DotFormat::apply_replacements(&mut fast);
            assert_eq!(fast, reference_apply_replacements(sample), "mismatch for {sample:?}");
        }
    }
}

#[cfg(test)]
mod test_directory_label_prefix {
    use super::*;

    /// Format a file stem with the given directory label as the prefix.
    fn format_with_prefix(label: &str, stem: &str) -> String {
        let config = DotRenameConfig {
            prefix: Some(label.to_string()),
            ..Default::default()
        };
        DotFormat::new(&config).format_name(stem)
    }

    /// Format a file stem with the given directory label as the suffix.
    fn format_with_suffix(label: &str, stem: &str) -> String {
        let config = DotRenameConfig {
            suffix: Some(label.to_string()),
            ..Default::default()
        };
        DotFormat::new(&config).format_name(stem)
    }

    #[test]
    fn spaced_directory_label_is_not_duplicated_by_partial_file_label() {
        // Directory "Something Second" with file "Something.1.mp4".
        assert_eq!(
            format_with_prefix("Something.Second", "Something.1"),
            "Something.Second.1"
        );
    }

    #[test]
    fn joined_file_label_matches_spaced_directory_label() {
        // Directory "Something Second" with file "SomethingSecond.1.mp4".
        assert_eq!(
            format_with_prefix("Something.Second", "SomethingSecond.1"),
            "Something.Second.1"
        );
    }

    #[test]
    fn spaced_file_label_matches_joined_directory_label() {
        // Directory "SomethingSecond" with file "Something.Second.1.mp4".
        assert_eq!(
            format_with_prefix("SomethingSecond", "Something.Second.1"),
            "SomethingSecond.1"
        );
    }

    #[test]
    fn label_word_ending_in_www_keeps_its_letters() {
        assert_eq!(format_with_prefix("Awww.Aaa", "Awww.Aaa.Awww.1"), "Awww.Aaa.1");
    }

    #[test]
    fn repeated_label_in_mixed_spellings_collapses() {
        assert_eq!(
            format_with_prefix("Something.Second", "Something.Second.Something.1"),
            "Something.Second.1"
        );
        assert_eq!(
            format_with_prefix("Something.Second", "Something.Second.SomethingSecond.1"),
            "Something.Second.1"
        );
        assert_eq!(
            format_with_prefix("SomethingSecond", "Something.Second.SomethingSecond.1"),
            "SomethingSecond.1"
        );
    }

    #[test]
    fn label_matching_ignores_case_and_separators() {
        for stem in [
            "something.second.1",
            "SOMETHING.SECOND.1",
            "Something Second 1",
            "something_second.1",
            "Something-Second.1",
            "SOMETHINGSECOND.1",
        ] {
            assert_eq!(
                format_with_prefix("Something.Second", stem),
                "Something.Second.1",
                "stem {stem:?}"
            );
            assert_eq!(
                format_with_prefix("SomethingSecond", stem),
                "SomethingSecond.1",
                "stem {stem:?} with joined label"
            );
        }
    }

    #[test]
    fn full_label_in_file_name_is_kept_once() {
        for label in ["Something.Second", "SomethingSecond", "Something"] {
            assert_eq!(format_with_prefix(label, &format!("{label}.1")), format!("{label}.1"));
        }
    }

    #[test]
    fn leading_partial_label_is_expanded_to_full_label() {
        assert_eq!(
            format_with_prefix("Something.Second", "Something.1"),
            "Something.Second.1"
        );
        assert_eq!(format_with_prefix("Something.Second", "Something"), "Something.Second");
        assert_eq!(
            format_with_prefix("Something.Second", "Something 1"),
            "Something.Second.1"
        );
    }

    #[test]
    fn dot_suffix_of_label_still_matches() {
        assert_eq!(
            format_with_prefix("Test.One.Two", "two example"),
            "Test.One.Two.Example"
        );
        assert_eq!(format_with_prefix("Test.One.Two", "three"), "Test.One.Two.Three");
    }

    #[test]
    fn partial_words_are_not_treated_as_the_label() {
        assert_eq!(
            format_with_prefix("Something.Second", "Somethings.1"),
            "Something.Second.Somethings.1"
        );
        assert_eq!(
            format_with_prefix("Something.Second", "Some.1"),
            "Something.Second.Some.1"
        );
        assert_eq!(
            format_with_prefix("SomethingSecond", "SomethingSecondary.1"),
            "SomethingSecond.SomethingSecondary.1"
        );
    }

    #[test]
    fn a_label_inside_a_longer_word_is_not_the_label() {
        assert_eq!(
            format_with_prefix("Art", "Modern Artists Talk"),
            "Art.Modern.Artists.Talk"
        );
        assert_eq!(format_with_prefix("Art", "Artists Talk"), "Art.Artists.Talk");
        assert_eq!(format_with_suffix("Art", "Artists Talk"), "Artists.Talk.Art");
        assert_eq!(
            format_with_suffix("Art", "Modern Artists Talk"),
            "Modern.Artists.Talk.Art"
        );
        assert_eq!(format_with_suffix("Art", "Smart Talk"), "Smart.Talk.Art");
    }

    #[test]
    fn a_whole_label_after_a_longer_word_is_found() {
        assert_eq!(
            format_with_prefix("Art", "Modern Artists Art Talk"),
            "Art.Modern.Artists.Talk"
        );
        assert_eq!(
            format_with_prefix("Something.Second", "Clip SomethingSecond 1"),
            "Something.Second.Clip.1"
        );
        assert_eq!(
            format_with_suffix("Something.Second", "SomethingSecond Clip 1"),
            "Clip.1.Something.Second"
        );
        assert_eq!(
            format_with_suffix("Art", "Modern Artists Art Talk"),
            "Modern.Artists.Art.Talk"
        );
    }

    #[test]
    fn unrelated_file_name_gets_the_label_prepended() {
        assert_eq!(
            format_with_prefix("Something.Second", "Other.1"),
            "Something.Second.Other.1"
        );
        assert_eq!(format_with_prefix("Something.Second", "1"), "Something.Second.1");
    }

    #[test]
    fn suffix_matches_joined_and_partial_labels() {
        assert_eq!(
            format_with_suffix("Something.Second", "1.SomethingSecond"),
            "1.Something.Second"
        );
        assert_eq!(
            format_with_suffix("Something.Second", "1.Something.Second"),
            "1.Something.Second"
        );
        assert_eq!(
            format_with_suffix("Something.Second", "1.Something"),
            "1.Something.Second"
        );
        assert_eq!(format_with_suffix("Something.Second", "1.Second"), "1.Something.Second");
    }

    #[test]
    fn suffix_does_not_match_partial_words_or_unrelated_names() {
        assert_eq!(
            format_with_suffix("Something.Second", "1.Somethings"),
            "1.Somethings.Something.Second"
        );
        assert_eq!(
            format_with_suffix("Something.Second", "1.Other"),
            "1.Other.Something.Second"
        );
    }

    #[test]
    fn suffix_matching_ignores_case_and_separators() {
        for stem in ["1.something second", "1.SOMETHING_SECOND", "1.SomethingSecond"] {
            assert_eq!(
                format_with_suffix("Something.Second", stem),
                "1.Something.Second",
                "stem {stem:?}"
            );
        }
    }
}

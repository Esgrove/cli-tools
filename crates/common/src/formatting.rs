//! Text, number, byte size, duration, and timestamp formatting helpers.
//!
//! Provides human-readable formatting and parsing utilities shared across the `cli-tools` crates,
//! including byte size parsing and formatting, duration formatting, match highlighting,
//! and repeated filename separator collapsing.

use anyhow::{Context, Result};
use colored::{ColoredString, Colorize};
use jiff::{Timestamp, tz::TimeZone};

use crate::{RE_REPEATED_SEPARATORS, simd};

/// Bytes per kilobyte.
const KB: u64 = 1024;
/// Bytes per megabyte.
const MB: u64 = KB * 1024;
/// Bytes per gigabyte.
const GB: u64 = MB * 1024;
/// Bytes per terabyte.
const TB: u64 = GB * 1024;

/// Decimal bytes per kilobyte.
const DECIMAL_KB: u128 = 1_000;
/// Decimal bytes per megabyte.
const DECIMAL_MB: u128 = 1_000_000;
/// Decimal bytes per gigabyte.
const DECIMAL_GB: u128 = 1_000_000_000;
/// Decimal bytes per terabyte.
const DECIMAL_TB: u128 = 1_000_000_000_000;

/// Byte range of a highlighted match in text.
#[derive(Debug, Clone, Copy)]
pub struct MatchRange {
    /// Start position of the match, inclusive.
    pub start: usize,
    /// End position of the match, exclusive.
    pub end: usize,
}

impl MatchRange {
    /// Extract the matched substring from the given text.
    #[must_use]
    pub fn extract_from<'a>(&self, text: &'a str) -> Option<&'a str> {
        text.get(self.start..self.end)
    }
}

/// Helper method to assert floating point equality in test cases.
///
/// # Panics
/// Panics if the difference between `a` and `b` exceeds scaled `f64::EPSILON`.
#[inline]
pub fn assert_f64_eq(a: f64, b: f64) {
    let epsilon = f64::EPSILON * a.abs().max(b.abs()).max(1.0);
    assert!(
        (a - b).abs() <= epsilon,
        "Values are not equal: {a} and {b} (epsilon = {epsilon})"
    );
}

/// Format text with an optional match highlighted in green.
#[must_use]
pub fn format_text_with_highlight(text: &str, match_range: Option<MatchRange>) -> String {
    match_range.map_or_else(
        || text.to_string(),
        |range| {
            let Some(before) = text.get(..range.start) else {
                return text.to_string();
            };
            let Some(matched) = text.get(range.start..range.end) else {
                return text.to_string();
            };
            let Some(after) = text.get(range.end..) else {
                return text.to_string();
            };
            format!("{before}{}{after}", matched.green())
        },
    )
}

/// Format bool value as a coloured string.
#[must_use]
pub fn colorize_bool(value: bool) -> ColoredString {
    if value { "true".green() } else { "false".red() }
}

/// Collapse repeated filename separators and trim separators from both ends.
///
/// This is useful when producing a cleaned display filename
/// after removing tokens such as codecs, resolutions, or release tags.
/// Consecutive separators made from dots, hyphens, underscores,
/// or whitespace are reduced to the first separator in each sequence,
/// then any remaining separator is trimmed from both ends.
///
/// # Examples
///
/// ```
/// let cleaned = cli_tools_common::collapse_repeated_separators("Movie..Title__x265--1080p ");
/// assert_eq!(cleaned, "Movie.Title_x265-1080p");
/// ```
#[must_use]
pub fn collapse_repeated_separators(text: &str) -> String {
    const SEPARATORS: simd::ByteSet = simd::ByteSet::new(b".-_ \t\n\x0b\x0c\r");
    let trim = |character: char| matches!(character, '.' | '-' | '_') || character.is_whitespace();
    // Unicode whitespace also counts as a separator, so only ASCII text can skip the regex.
    if text.is_ascii() && !simd::has_adjacent_bytes_in(text.as_bytes(), &SEPARATORS) {
        return text.trim_matches(trim).to_string();
    }
    let collapsed = RE_REPEATED_SEPARATORS.replace_all(text, |captures: &regex::Captures<'_>| {
        captures[0]
            .chars()
            .next()
            .map_or_else(String::new, |character| character.to_string())
    });

    collapsed.trim_matches(trim).to_string()
}

/// Format a number with comma thousands separators, for example 1234567 as "1,234,567".
///
/// # Examples
///
/// ```
/// use cli_tools_common::format_number;
///
/// assert_eq!(format_number(999), "999");
/// assert_eq!(format_number(1_234_567), "1,234,567");
/// ```
#[must_use]
pub fn format_number(number: u64) -> String {
    let digits = number.to_string();
    let length = digits.len();
    let mut formatted = String::with_capacity(length + length.saturating_sub(1) / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (length - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(digit);
    }
    formatted
}

/// Format bytes as human-readable size.
///
/// # Examples
///
/// ```
/// use cli_tools_common::format_size;
///
/// assert_eq!(format_size(0), "0 B");
/// assert_eq!(format_size(512), "512 B");
/// assert_eq!(format_size(1024), "1.00 KB");
/// assert_eq!(format_size(1_048_576), "1.00 MB");
/// assert_eq!(format_size(1_073_741_824), "1.00 GB");
/// ```
#[must_use]
pub fn format_size(bytes: u64) -> String {
    if bytes >= TB {
        format!("{:.2} TB", bytes as f64 / TB as f64)
    } else if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// Parse a human-readable byte size string such as `"100MB"`, `"1.5 GiB"`, or `"512"`.
///
/// Accepts bare byte counts, decimal units (`B`, `K`/`KB`, `M`/`MB`, `G`/`GB`, `T`/`TB`),
/// and binary units (`KiB`, `MiB`, `GiB`, `TiB`), all case-insensitive with optional whitespace.
/// Fractional values are rounded to the nearest byte.
///
/// # Examples
///
/// ```
/// use cli_tools_common::parse_size;
///
/// assert_eq!(parse_size("512").unwrap(), 512);
/// assert_eq!(parse_size("10MB").unwrap(), 10_000_000);
/// assert_eq!(parse_size("1.5 GiB").unwrap(), 1_610_612_736);
/// ```
///
/// # Errors
///
/// Returns an error if the string is empty, negative, malformed, uses an unknown unit,
/// or exceeds `u64::MAX`.
pub fn parse_size(text: &str) -> Result<u64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Size cannot be empty");
    }

    let split_index = trimmed
        .find(|character: char| !character.is_ascii_digit() && character != '.')
        .unwrap_or(trimmed.len());
    let number_part = trimmed.get(..split_index).unwrap_or_default();
    let unit_part = trimmed.get(split_index..).unwrap_or_default().trim();

    if number_part.is_empty() {
        anyhow::bail!("Invalid size '{text}': expected a non-negative number");
    }

    let multiplier = size_unit_multiplier(unit_part)
        .with_context(|| format!("Invalid size '{text}': unknown unit '{unit_part}'"))?;

    let bytes = if let Some((whole_str, fraction_str)) = number_part.split_once('.') {
        if fraction_str.contains('.') || (whole_str.is_empty() && fraction_str.is_empty()) {
            anyhow::bail!("Invalid size '{text}': malformed number '{number_part}'");
        }
        let whole: u128 = if whole_str.is_empty() {
            0
        } else {
            whole_str
                .parse()
                .with_context(|| format!("Invalid size '{text}': number out of range"))?
        };
        let whole_bytes = whole
            .checked_mul(multiplier)
            .with_context(|| format!("Size '{text}' overflows 64-bit byte count"))?;

        // Retain at most 18 fractional digits so the denominator fits in u128 without overflow.
        let significant_fraction = fraction_str.trim_end_matches('0');
        let capped_fraction = significant_fraction.get(..18).unwrap_or(significant_fraction);
        let fraction_bytes = if capped_fraction.is_empty() {
            0
        } else {
            let fraction_value: u128 = capped_fraction
                .parse()
                .with_context(|| format!("Invalid size '{text}': malformed fractional part"))?;
            let denominator = 10_u128.pow(capped_fraction.len() as u32);
            let scaled = fraction_value
                .checked_mul(multiplier)
                .with_context(|| format!("Size '{text}' overflows 64-bit byte count"))?;
            scaled
                .checked_add(denominator / 2)
                .with_context(|| format!("Size '{text}' overflows 64-bit byte count"))?
                / denominator
        };

        whole_bytes
            .checked_add(fraction_bytes)
            .with_context(|| format!("Size '{text}' overflows 64-bit byte count"))?
    } else {
        let whole: u128 = number_part
            .parse()
            .with_context(|| format!("Invalid size '{text}': number out of range"))?;
        whole
            .checked_mul(multiplier)
            .with_context(|| format!("Size '{text}' overflows 64-bit byte count"))?
    };

    u64::try_from(bytes).with_context(|| format!("Size '{text}' overflows 64-bit byte count"))
}

/// Format duration as a human-readable string.
#[must_use]
pub fn format_duration(duration: std::time::Duration) -> String {
    let secs = duration.as_secs();
    if secs >= 3600 {
        format!("{}h {:02}m {:02}s", secs / 3600, (secs % 3600) / 60, secs % 60)
    } else if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// Format duration from seconds as a human-readable string.
/// Negative and non-finite values are treated as zero.
#[must_use]
pub fn format_duration_seconds(seconds: f64) -> String {
    if !seconds.is_finite() {
        return "0.0s".to_string();
    }
    // Ensure non-negative value before converting to avoid sign loss
    let seconds = seconds.max(0.0);
    // Round sub-minute values that would otherwise format as "60.0s" up into the minute branch.
    let secs = if (59.95..60.0).contains(&seconds) {
        60
    } else {
        seconds as u64
    };
    if secs >= 3600 {
        format!("{}h {:02}m {:02}s", secs / 3600, (secs % 3600) / 60, secs % 60)
    } else if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{seconds:.1}s")
    }
}

/// Return the singular noun for a count of one and the plural for any other count, zero included.
#[must_use]
pub const fn pluralize(count: usize, singular: &'static str, plural: &'static str) -> &'static str {
    if count == 1 { singular } else { plural }
}

/// Format a count and noun, with the singular only for a count of one.
#[must_use]
pub fn count_label(count: usize, singular: &'static str, plural: &'static str) -> String {
    format!("{count} {}", pluralize(count, singular, plural))
}

/// Format a Unix timestamp as a local datetime string.
#[must_use]
pub fn format_timestamp(timestamp: i64) -> String {
    Timestamp::from_second(timestamp).map_or_else(
        |_| "unknown".to_string(),
        |timestamp| {
            timestamp
                .to_zoned_datetime(TimeZone::system())
                .strftime("%Y-%m-%d %H:%M")
                .to_string()
        },
    )
}

/// Byte multiplier for a case-insensitive decimal or binary size unit suffix.
fn size_unit_multiplier(unit: &str) -> Result<u128> {
    match unit.to_ascii_lowercase().as_str() {
        "" | "b" => Ok(1),
        "k" | "kb" => Ok(DECIMAL_KB),
        "m" | "mb" => Ok(DECIMAL_MB),
        "g" | "gb" => Ok(DECIMAL_GB),
        "t" | "tb" => Ok(DECIMAL_TB),
        "kib" => Ok(u128::from(KB)),
        "mib" => Ok(u128::from(MB)),
        "gib" => Ok(u128::from(GB)),
        "tib" => Ok(u128::from(TB)),
        _ => anyhow::bail!("Supported units: B, KB, MB, GB, TB, KiB, MiB, GiB, TiB"),
    }
}

#[cfg(test)]
mod repeated_separator_tests {
    use super::*;

    #[test]
    fn leaves_empty_string_empty() {
        assert_eq!(collapse_repeated_separators(""), "");
    }

    #[test]
    fn leaves_string_without_separators_unchanged() {
        assert_eq!(collapse_repeated_separators("MovieTitle2024"), "MovieTitle2024");
    }

    #[test]
    fn collapses_repeated_dots() {
        assert_eq!(collapse_repeated_separators("movie..title"), "movie.title");
        assert_eq!(collapse_repeated_separators("movie....title"), "movie.title");
    }

    #[test]
    fn collapses_repeated_hyphens() {
        assert_eq!(collapse_repeated_separators("movie--title"), "movie-title");
        assert_eq!(collapse_repeated_separators("movie----title"), "movie-title");
    }

    #[test]
    fn collapses_repeated_underscores() {
        assert_eq!(collapse_repeated_separators("movie__title"), "movie_title");
        assert_eq!(collapse_repeated_separators("movie____title"), "movie_title");
    }

    #[test]
    fn collapses_repeated_spaces() {
        assert_eq!(collapse_repeated_separators("movie  title"), "movie title");
        assert_eq!(collapse_repeated_separators("movie    title"), "movie title");
    }

    #[test]
    fn collapses_repeated_tabs_and_newlines() {
        assert_eq!(collapse_repeated_separators("movie\t\ttitle"), "movie\ttitle");
        assert_eq!(collapse_repeated_separators("movie\n\n\ntitle"), "movie\ntitle");
    }

    #[test]
    fn collapses_mixed_separator_sequence_to_first_separator() {
        assert_eq!(collapse_repeated_separators("movie.-_ title"), "movie.title");
        assert_eq!(collapse_repeated_separators("movie_-. title"), "movie_title");
        assert_eq!(collapse_repeated_separators("movie -_.title"), "movie title");
    }

    #[test]
    fn collapses_multiple_sequences_independently() {
        assert_eq!(
            collapse_repeated_separators("movie..title__2024--1080p"),
            "movie.title_2024-1080p"
        );
    }

    #[test]
    fn trims_separators_from_ends() {
        assert_eq!(collapse_repeated_separators("--movie.title__"), "movie.title");
        assert_eq!(collapse_repeated_separators("  movie.title  "), "movie.title");
        assert_eq!(collapse_repeated_separators("..movie.title.."), "movie.title");
    }

    #[test]
    fn all_separators_becomes_empty() {
        assert_eq!(collapse_repeated_separators("..."), "");
        assert_eq!(collapse_repeated_separators("---___   "), "");
    }

    #[test]
    fn preserves_single_inner_separators() {
        assert_eq!(
            collapse_repeated_separators("movie-title_part one.two"),
            "movie-title_part one.two"
        );
    }

    #[test]
    fn preserves_unicode_text() {
        assert_eq!(collapse_repeated_separators("Tähtien..Sota"), "Tähtien.Sota");
        assert_eq!(collapse_repeated_separators("映画__タイトル"), "映画_タイトル");
    }

    #[test]
    fn handles_realistic_codec_label_removal_leftovers() {
        assert_eq!(collapse_repeated_separators("Movie..Title..1080p"), "Movie.Title.1080p");
        assert_eq!(collapse_repeated_separators("Movie.Title."), "Movie.Title");
        assert_eq!(collapse_repeated_separators(".Movie.Title"), "Movie.Title");
    }
}

#[cfg(test)]
mod format_size_tests {
    use super::*;

    #[test]
    fn bytes_only() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1), "1 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1023), "1023 B");
    }

    #[test]
    fn kilobytes() {
        assert_eq!(format_size(1024), "1.00 KB");
        assert_eq!(format_size(1536), "1.50 KB");
        assert_eq!(format_size(10240), "10.00 KB");
    }

    #[test]
    fn megabytes() {
        assert_eq!(format_size(1024 * 1024), "1.00 MB");
        assert_eq!(format_size(1024 * 1024 + 512 * 1024), "1.50 MB");
        assert_eq!(format_size(100 * 1024 * 1024), "100.00 MB");
    }

    #[test]
    fn gigabytes() {
        assert_eq!(format_size(1024 * 1024 * 1024), "1.00 GB");
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn terabytes() {
        assert_eq!(format_size(1024 * 1024 * 1024 * 1024), "1.00 TB");
        assert_eq!(format_size(2 * 1024 * 1024 * 1024 * 1024), "2.00 TB");
    }

    #[test]
    fn formats_bytes_below_one_kilobyte() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1), "1 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1023), "1023 B");
    }

    #[test]
    fn formats_kilobytes() {
        assert_eq!(format_size(1024), "1.00 KB");
        assert_eq!(format_size(1536), "1.50 KB");
        assert_eq!(format_size(2048), "2.00 KB");
        assert_eq!(format_size(1024 * 1023), "1023.00 KB");
    }

    #[test]
    fn formats_megabytes() {
        assert_eq!(format_size(1_048_576), "1.00 MB");
        assert_eq!(format_size(1_572_864), "1.50 MB");
        assert_eq!(format_size(10_485_760), "10.00 MB");
        assert_eq!(format_size(104_857_600), "100.00 MB");
    }

    #[test]
    fn formats_gigabytes() {
        assert_eq!(format_size(1_073_741_824), "1.00 GB");
        assert_eq!(format_size(1_610_612_736), "1.50 GB");
        assert_eq!(format_size(10_737_418_240), "10.00 GB");
        assert_eq!(format_size(107_374_182_400), "100.00 GB");
    }

    #[test]
    fn formats_terabytes() {
        assert_eq!(format_size(1_099_511_627_776), "1.00 TB");
        assert_eq!(format_size(1_649_267_441_664), "1.50 TB");
        assert_eq!(format_size(10_995_116_277_760), "10.00 TB");
    }

    #[test]
    fn formats_petabyte_range_values_as_terabytes() {
        assert_eq!(format_size(1_125_899_906_842_624), "1024.00 TB");
        assert_eq!(format_size(u64::MAX), "16777216.00 TB");
    }

    #[test]
    fn formats_values_just_below_each_unit_boundary() {
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024 * 1024 - 1), "1024.00 KB");
        assert_eq!(format_size(1024 * 1024 * 1024 - 1), "1024.00 MB");
        assert_eq!(format_size(1024u64 * 1024 * 1024 * 1024 - 1), "1024.00 GB");
    }

    #[test]
    fn formats_two_decimal_places() {
        assert_eq!(format_size(1536), "1.50 KB");
        // 2047 / 1024 = 1.9990234375, which rounds to two decimals
        assert_eq!(format_size(2047), "2.00 KB");
    }
}

#[cfg(test)]
mod format_number_tests {
    use super::*;

    #[test]
    fn keeps_numbers_below_one_thousand() {
        assert_eq!(format_number(0), "0");
        assert_eq!(format_number(7), "7");
        assert_eq!(format_number(999), "999");
    }

    #[test]
    fn separates_thousands() {
        assert_eq!(format_number(1_000), "1,000");
        assert_eq!(format_number(12_345), "12,345");
        assert_eq!(format_number(123_456), "123,456");
        assert_eq!(format_number(1_234_567), "1,234,567");
    }

    #[test]
    fn formats_the_largest_value() {
        assert_eq!(format_number(u64::MAX), "18,446,744,073,709,551,615");
    }

    #[test]
    fn formats_zero() {
        assert_eq!(format_number(0), "0");
    }

    #[test]
    fn formats_small_numbers_without_separators() {
        assert_eq!(format_number(1), "1");
        assert_eq!(format_number(12), "12");
        assert_eq!(format_number(123), "123");
        assert_eq!(format_number(999), "999");
    }

    #[test]
    fn formats_thousands() {
        assert_eq!(format_number(1000), "1,000");
        assert_eq!(format_number(1234), "1,234");
        assert_eq!(format_number(12345), "12,345");
        assert_eq!(format_number(123_456), "123,456");
    }

    #[test]
    fn formats_millions() {
        assert_eq!(format_number(1_000_000), "1,000,000");
        assert_eq!(format_number(1_234_567), "1,234,567");
        assert_eq!(format_number(12_345_678), "12,345,678");
        assert_eq!(format_number(123_456_789), "123,456,789");
    }

    #[test]
    fn formats_billions() {
        assert_eq!(format_number(1_000_000_000), "1,000,000,000");
        assert_eq!(format_number(1_234_567_890), "1,234,567,890");
    }
}

#[cfg(test)]
mod format_duration_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn seconds_only() {
        assert_eq!(format_duration(Duration::from_secs(0)), "0s");
        assert_eq!(format_duration(Duration::from_secs(1)), "1s");
        assert_eq!(format_duration(Duration::from_secs(59)), "59s");
    }

    #[test]
    fn minutes_and_seconds() {
        assert_eq!(format_duration(Duration::from_mins(1)), "1m 00s");
        assert_eq!(format_duration(Duration::from_secs(90)), "1m 30s");
        assert_eq!(format_duration(Duration::from_secs(3599)), "59m 59s");
    }

    #[test]
    fn hours_minutes_seconds() {
        assert_eq!(format_duration(Duration::from_hours(1)), "1h 00m 00s");
        assert_eq!(format_duration(Duration::from_secs(3661)), "1h 01m 01s");
        assert_eq!(format_duration(Duration::from_secs(7325)), "2h 02m 05s");
    }

    #[test]
    fn format_duration_seconds_basic() {
        assert_eq!(format_duration_seconds(0.0), "0.0s");
        assert_eq!(format_duration_seconds(1.5), "1.5s");
        assert_eq!(format_duration_seconds(59.9), "59.9s");
    }

    #[test]
    fn format_duration_seconds_minutes() {
        assert_eq!(format_duration_seconds(60.0), "1m 00s");
        assert_eq!(format_duration_seconds(90.0), "1m 30s");
    }

    #[test]
    fn format_duration_seconds_hours() {
        assert_eq!(format_duration_seconds(3600.0), "1h 00m 00s");
        assert_eq!(format_duration_seconds(3661.0), "1h 01m 01s");
    }

    #[test]
    fn format_duration_seconds_negative() {
        assert_eq!(format_duration_seconds(-10.0), "0.0s");
    }
}

#[cfg(test)]
mod colorize_bool_tests {
    use super::*;

    #[test]
    fn colorize_true() {
        let result = colorize_bool(true);
        assert!(result.to_string().contains("true"));
    }

    #[test]
    fn colorize_false() {
        let result = colorize_bool(false);
        assert!(result.to_string().contains("false"));
    }
}

#[cfg(test)]
mod assert_f64_eq_tests {
    use super::*;

    #[test]
    fn equal_values() {
        assert_f64_eq(1.0, 1.0);
        assert_f64_eq(0.0, 0.0);
        assert_f64_eq(-1.0, -1.0);
    }

    #[test]
    fn very_close_values() {
        assert_f64_eq(1.0, 1.0 + f64::EPSILON / 2.0);
    }

    #[test]
    #[should_panic(expected = "Values are not equal")]
    fn different_values() {
        assert_f64_eq(1.0, 2.0);
    }

    #[test]
    #[should_panic(expected = "Values are not equal")]
    fn close_values() {
        assert_f64_eq(1.0, 1.0 + f64::EPSILON + f64::EPSILON);
    }
}

#[cfg(test)]
mod text_highlight_tests {
    use super::*;

    #[test]
    fn match_range_extracts_selected_substring() {
        let range = MatchRange { start: 6, end: 11 };
        assert_eq!(range.extract_from("hello world"), Some("world"));
    }

    #[test]
    fn format_text_without_range_returns_original_text() {
        assert_eq!(format_text_with_highlight("hello world", None), "hello world");
    }

    #[test]
    fn format_text_with_range_preserves_prefix_match_and_suffix() {
        let formatted = format_text_with_highlight("before MATCH after", Some(MatchRange { start: 7, end: 12 }));

        assert!(formatted.starts_with("before "));
        assert!(formatted.contains("MATCH"));
        assert!(formatted.ends_with(" after"));
    }
}

#[cfg(test)]
mod test_parse_size {
    use super::*;

    #[test]
    fn parses_bare_bytes_and_decimal_units() {
        assert_eq!(parse_size("0").unwrap(), 0);
        assert_eq!(parse_size("512").unwrap(), 512);
        assert_eq!(parse_size("512B").unwrap(), 512);
        assert_eq!(parse_size(" 512 b ").unwrap(), 512);
        assert_eq!(parse_size("10KB").unwrap(), 10_000);
        assert_eq!(parse_size("10k").unwrap(), 10_000);
        assert_eq!(parse_size("10MB").unwrap(), 10_000_000);
        assert_eq!(parse_size("10m").unwrap(), 10_000_000);
        assert_eq!(parse_size("2GB").unwrap(), 2_000_000_000);
        assert_eq!(parse_size("2g").unwrap(), 2_000_000_000);
        assert_eq!(parse_size("3TB").unwrap(), 3_000_000_000_000);
        assert_eq!(parse_size("3t").unwrap(), 3_000_000_000_000);
    }

    #[test]
    fn parses_binary_units_case_insensitively() {
        assert_eq!(parse_size("1KiB").unwrap(), 1024);
        assert_eq!(parse_size("1 kib").unwrap(), 1024);
        assert_eq!(parse_size("2MiB").unwrap(), 2 * 1024 * 1024);
        assert_eq!(parse_size("4GiB").unwrap(), 4 * 1024 * 1024 * 1024);
        assert_eq!(parse_size("1TiB").unwrap(), 1024 * 1024 * 1024 * 1024);
    }

    #[test]
    fn parses_fractional_values_with_rounding() {
        assert_eq!(parse_size("1.5KB").unwrap(), 1_500);
        assert_eq!(parse_size("1.5 KiB").unwrap(), 1_536);
        assert_eq!(parse_size("1.5GiB").unwrap(), 1_610_612_736);
        assert_eq!(parse_size(".5KB").unwrap(), 500);
        assert_eq!(parse_size("2.0MB").unwrap(), 2_000_000);
        assert_eq!(parse_size("1.000000000000000000001GB").unwrap(), 1_000_000_000);
    }

    #[test]
    fn accepts_max_u64_bytes_and_rejects_overflow() {
        assert_eq!(parse_size(&u64::MAX.to_string()).unwrap(), u64::MAX);
        assert!(parse_size("18446744073709551616").is_err());
        assert!(parse_size("999999999TiB").is_err());
    }

    #[test]
    fn rejects_empty_negative_non_numeric_and_unknown_units() {
        for invalid in [
            "",
            "   ",
            "-10MB",
            "+10MB",
            "NaN",
            "inf",
            "MB",
            ".",
            "1.2.3MB",
            "10XB",
            "10 MB extra",
            "10_000",
        ] {
            assert!(parse_size(invalid).is_err(), "expected error for {invalid:?}");
        }
    }
}

#[cfg(test)]
mod test_formatting_edge_cases {
    use super::*;

    #[test]
    fn pluralization_handles_zero_one_and_many() {
        assert_eq!(pluralize(0, "file", "files"), "files");
        assert_eq!(pluralize(1, "file", "files"), "file");
        assert_eq!(pluralize(2, "file", "files"), "files");
        assert_eq!(count_label(0, "file", "files"), "0 files");
        assert_eq!(count_label(2, "file", "files"), "2 files");
    }

    #[test]
    fn formats_valid_and_out_of_range_timestamps() {
        assert_ne!(format_timestamp(0), "unknown");
        assert_eq!(format_timestamp(i64::MAX), "unknown");
    }

    #[test]
    fn format_duration_seconds_rounds_boundary_and_rejects_non_finite() {
        assert_eq!(format_duration_seconds(59.96), "1m 00s");
        assert_eq!(format_duration_seconds(f64::INFINITY), "0.0s");
        assert_eq!(format_duration_seconds(f64::NAN), "0.0s");
    }

    #[test]
    fn assert_f64_eq_scales_epsilon_for_large_magnitudes() {
        assert_f64_eq(1_000_000.0, 1_000_000.0 + 1e-11);
    }
}

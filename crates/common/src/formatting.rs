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

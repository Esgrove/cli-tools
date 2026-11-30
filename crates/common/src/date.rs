//! Date parsing and formatting for file names.
//!
//! Holds the date regexes, the `Date` type, and the helpers that find dates in names
//! and reorder them into the `yyyy.mm.dd` format.

use std::{borrow::Cow, ops::Range, sync::LazyLock};

use jiff::{Timestamp, tz::TimeZone};
use regex::{Captures, Regex};

pub static CURRENT_YEAR: LazyLock<i32> =
    LazyLock::new(|| i32::from(Timestamp::now().to_zoned_datetime(TimeZone::system()).year()));

pub static RE_YEAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(20[0-9]{2})\b").expect("Failed to create regex pattern for yyyy year"));

pub static RE_CORRECT_DATE_FORMAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?P<year>[12][0-9]{3})\.(?P<month>1[0-2]|0?[1-9])\.(?P<day>[12][0-9]|3[01]|0?[1-9])\b")
        .expect("Failed to create regex pattern for correct date")
});

static RE_DD_MM_YYYY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<date>(?P<day>[12][0-9]|3[01]|0?[1-9])\.(?P<month>1[0-2]|0?[1-9])\.(?P<year>[0-9]{4}))")
        .expect("Failed to create regex pattern for dd.mm.yyyy")
});

static RE_YYYY_MM_DD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<date>(?P<year>[12][0-9]{3})\.(?P<month>1[0-2]|0?[1-9])\.(?P<day>[12][0-9]|3[01]|0?[1-9]))")
        .expect("Failed to create regex pattern for yyyy.mm.dd")
});

#[cfg(test)]
static RE_FULL_DATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:\b|[^0-9])(?P<date>(?:[12][0-9]|3[01]|0?[1-9])\.(?:1[0-2]|0?[1-9])\.[0-9]{4})(?:\b|[^0-9])")
        .expect("Failed to create regex pattern for full date")
});

static RE_FULL_DATE_RAW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<date>(?:[12][0-9]|3[01]|0?[1-9])\.(?:1[0-2]|0?[1-9])\.[0-9]{4})")
        .expect("Failed to create regex pattern for full date")
});

/// Regex for MM.DD.YYYY format where day > 12 (unambiguous cases).
/// Only matches when the day component is 13-31, making it clearly MM.DD.YYYY format.
static RE_FULL_DATE_MDY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<date>(?:1[0-2]|0?[1-9])\.(?:1[3-9]|2[0-9]|3[01])\.[0-9]{4})")
        .expect("Failed to create regex pattern for MM.DD.YYYY full date")
});

static RE_SHORT_DATE_DAY_FIRST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<date>(?:[12][0-9]|3[01]|0?[1-9])\.(?:1[0-2]|0?[1-9])\.[0-9]{2})")
        .expect("Failed to create regex pattern for short date")
});

static RE_SHORT_DATE_YEAR_FIRST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<date>[0-9]{2}\.(?:1[0-2]|0?[1-9])\.(?:[12][0-9]|3[01]|0?[1-9]))")
        .expect("Failed to create regex pattern for short date")
});

/// Month name pattern matched in written date formats.
const MONTH_PATTERN: &str = r"(?:Jan(?:uary)?|Feb(?:ruary)?|Mar(?:ch)?|Apr(?:il)?|May|June?|July?|Aug(?:ust)?|Sep(?:t(?:ember)?)?|Oct(?:ober)?|Nov(?:ember)?|Dec(?:ember)?)";

/// Regex matching written dates like `Jan.15.2024` or `September.5.2020`.
static RE_WRITTEN_MONTH_DAY_YEAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b(?P<month>{MONTH_PATTERN})[.\s]+(?P<day>[12][0-9]|3[01]|0?[1-9])(?:st|nd|rd|th)?[.\s]+(?P<year>[12][0-9]{{3}})\b"
    ))
    .expect("Failed to create regex for written month-day-year dates")
});

/// Regex matching written dates like `15.Jan.2024` or `5.September.2020`.
static RE_WRITTEN_DAY_MONTH_YEAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b(?P<day>[12][0-9]|3[01]|0?[1-9])(?:st|nd|rd|th)?[.\s]+(?P<month>{MONTH_PATTERN})[.\s]+(?P<year>[12][0-9]{{3}})\b"
    ))
    .expect("Failed to create regex for written day-month-year dates")
});

/// Regex matching written dates like `2024.Jan.15`.
static RE_WRITTEN_YEAR_MONTH_DAY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b(?P<year>[12][0-9]{{3}})[.\s]+(?P<month>{MONTH_PATTERN})[.\s]+(?P<day>[12][0-9]|3[01]|0?[1-9])(?:st|nd|rd|th)?\b"
    ))
    .expect("Failed to create regex for written year-month-day dates")
});

/// A validated calendar date with year, month, and day components.
pub struct Date {
    pub year: i32,
    pub month: i32,
    pub day: i32,
}

impl Date {
    /// Check that date is valid.
    ///
    /// The year has to be after 1990 and not in the future, and the day has to exist in that month,
    /// so 31.02 and 29.02 outside a leap year are rejected.
    #[must_use]
    pub fn try_from(year: i32, month: i32, day: i32) -> Option<Self> {
        if year > *CURRENT_YEAR || year <= 1990 {
            return None;
        }
        jiff::civil::Date::new(
            i16::try_from(year).ok()?,
            i8::try_from(month).ok()?,
            i8::try_from(day).ok()?,
        )
        .ok()?;
        Some(Self { year, month, day })
    }

    /// Parse a date from a 2-digit year string.
    ///
    /// Years 91 through 99 resolve to 1991 through 1999,
    /// and years 00 through 90 resolve to 2000 through 2090 subject to [`Self::try_from`].
    #[must_use]
    pub fn parse_from_short(year: &str, month: &str, day: &str) -> Option<Self> {
        if year.chars().count() != 2 {
            return None;
        }
        let two_digit = year.parse::<i32>().ok()?;
        let full_year = if two_digit > 90 {
            1900 + two_digit
        } else {
            2000 + two_digit
        };
        let month = month.parse::<i32>().ok()?;
        let day = day.parse::<i32>().ok()?;
        Self::try_from(full_year, month, day)
    }

    /// Parse a date from regex captures named `year`, `month`, and `day`.
    #[must_use]
    pub fn parse_date_from_match(_name: &str, caps: &Captures) -> Option<Self> {
        let year = caps.name("year")?.as_str().parse::<i32>().ok()?;
        let month = caps.name("month")?.as_str().parse::<i32>().ok()?;
        let day = caps.name("day")?.as_str().parse::<i32>().ok()?;
        Self::try_from(year, month, day)
    }

    /// Parse a date from DD.MM.YYYY string components.
    #[must_use]
    pub fn parse_date_from_dd_mm_yyyy(day: &str, month: &str, year: &str) -> Option<Self> {
        Self::parse_components(year, month, day)
    }

    /// Parse a date from MM.DD.YYYY string components.
    #[must_use]
    pub fn parse_date_from_mm_dd_yyyy(month: &str, day: &str, year: &str) -> Option<Self> {
        Self::parse_components(year, month, day)
    }

    /// Parse year, month, and day strings into a validated [`Date`].
    fn parse_components(year: &str, month: &str, day: &str) -> Option<Self> {
        let year = year.parse::<i32>().ok()?;
        let month = month.parse::<i32>().ok()?;
        let day = day.parse::<i32>().ok()?;
        Self::try_from(year, month, day)
    }

    /// Swap year and day fields.
    /// Assumes the current year is actually the day and the current day is a 2-digit suffix for the year.
    ///
    /// For example: `2005.12.23` -> `2023.12.05`.
    #[must_use]
    pub fn swap_year(&self) -> Option<Self> {
        // Use the last two digits of `year` as the new day
        let new_day = self.year % 100;

        // Prepend "20" to the existing day field to form a new year
        let new_year = 2000 + self.day;

        Self::try_from(new_year, self.month, new_day)
    }

    /// Format the date with dashes (`YYYY-MM-DD`).
    #[must_use]
    pub fn dash_format(&self) -> String {
        format!("{}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// Format the date with dots (`YYYY.MM.DD`).
    #[must_use]
    pub fn dot_format(&self) -> String {
        self.to_string()
    }

    /// Convert validated English written dates such as `Jan.15.2024` into `YYYY.MM.DD` format.
    ///
    /// Invalid calendar dates such as `Feb.31.2020` are left untouched.
    #[must_use]
    pub fn convert_written_dates(name: &str) -> String {
        let replace_written = |text: &str, regex: &Regex| -> Option<String> {
            let replaced = regex.replace_all(text, |captures: &Captures<'_>| {
                let Some(month) = captures
                    .name("month")
                    .and_then(|matched| parse_month_name(matched.as_str()))
                else {
                    return captures[0].to_string();
                };
                let Some(day) = captures
                    .name("day")
                    .and_then(|matched| matched.as_str().parse::<i32>().ok())
                else {
                    return captures[0].to_string();
                };
                let Some(year) = captures
                    .name("year")
                    .and_then(|matched| matched.as_str().parse::<i32>().ok())
                else {
                    return captures[0].to_string();
                };
                Self::try_from(year, month, day).map_or_else(|| captures[0].to_string(), |date| date.dot_format())
            });
            match replaced {
                Cow::Owned(converted) => Some(converted),
                Cow::Borrowed(_) => None,
            }
        };

        let mut result = Cow::Borrowed(name);
        for regex in [
            &*RE_WRITTEN_MONTH_DAY_YEAR,
            &*RE_WRITTEN_DAY_MONTH_YEAR,
            &*RE_WRITTEN_YEAR_MONTH_DAY,
        ] {
            if let Some(converted) = replace_written(&result, regex) {
                result = Cow::Owned(converted);
            }
        }
        result.into_owned()
    }

    /// Check if filename contains a matching date and reorder it.
    pub fn reorder_filename_date(filename: &str, year_first: bool, swap_year: bool, _verbose: bool) -> Option<String> {
        if let Some((original_range, valid_date)) =
            find_first_matching_date(&RE_YYYY_MM_DD, filename, has_non_digit_boundaries, |captures| {
                Self::parse_date_from_match(filename, captures)
            })
        {
            if swap_year {
                let swapped_date = valid_date.swap_year()?;
                return replace_range(filename, original_range, &swapped_date.dot_format());
            }
            return None;
        }

        // Check for full dates in MM.DD.YYYY format (unambiguous when day > 12)
        if let Some((date_range, flip_date)) =
            find_last_matching_date(&RE_FULL_DATE_MDY, filename, has_non_digit_boundaries, |captures| {
                let date_str = captures.name("date")?.as_str();
                let numbers: Vec<&str> = date_str.split('.').map(str::trim).filter(|s| !s.is_empty()).collect();
                let [month, day, year] = numbers.as_slice() else {
                    return None;
                };
                Self::parse_date_from_mm_dd_yyyy(month, day, year).map(|date| date.to_string())
            })
        {
            return replace_range(filename, date_range, &flip_date);
        }

        // Check for full dates in DD.MM.YYYY format (European style)
        if let Some((date_range, flip_date)) =
            find_last_matching_date(&RE_FULL_DATE_RAW, filename, has_non_digit_boundaries, |captures| {
                let date_str = captures.name("date")?.as_str();
                let numbers: Vec<&str> = date_str.split('.').map(str::trim).filter(|s| !s.is_empty()).collect();
                let [day, month, year] = numbers.as_slice() else {
                    return None;
                };
                Self::parse_date_from_dd_mm_yyyy(day, month, year).map(|date| date.to_string())
            })
        {
            return replace_range(filename, date_range, &flip_date);
        }

        // Check for short dates
        if let Some((date_range, flip_date)) = find_last_matching_date(
            &RE_SHORT_DATE_DAY_FIRST,
            filename,
            has_non_alnum_boundaries,
            |captures| {
                let date_str = captures.name("date")?.as_str();
                let numbers: Vec<&str> = date_str.split('.').map(str::trim).filter(|s| !s.is_empty()).collect();
                let [first, month, third] = numbers.as_slice() else {
                    return None;
                };
                (year_first && first.len() == 2)
                    .then(|| Self::parse_from_short(first, month, third))
                    .flatten()
                    .or_else(|| Self::parse_from_short(third, month, first))
                    .map(|date| date.to_string())
            },
        ) {
            return replace_range(filename, date_range, &flip_date);
        }

        // Check for short dates in YY.MM.DD order (for example 00.12.25) when year_first is set
        if year_first
            && let Some((date_range, flip_date)) = find_last_matching_date(
                &RE_SHORT_DATE_YEAR_FIRST,
                filename,
                has_non_alnum_boundaries,
                |captures| {
                    let date_str = captures.name("date")?.as_str();
                    let numbers: Vec<&str> = date_str.split('.').map(str::trim).filter(|s| !s.is_empty()).collect();
                    let [year, month, day] = numbers.as_slice() else {
                        return None;
                    };
                    Self::parse_from_short(year, month, day).map(|date| date.to_string())
                },
            )
        {
            return replace_range(filename, date_range, &flip_date);
        }

        None
    }

    /// Check if directory name contains a matching date and reorder it.
    #[must_use]
    pub fn reorder_directory_date(name: &str) -> Option<String> {
        Self::reorder_directory_date_with_options(name, false, false)
    }

    /// Check if directory name contains a matching date and reorder it into a leading `YYYY-MM-DD` prefix.
    ///
    /// Supports `DD.MM.YYYY`, `YYYY.MM.DD` (swapping day and two-digit year suffix when `swap_year` is `true`),
    /// and two-digit short dates (`DD.MM.YY`, or `YY.MM.DD` when `year_first` is `true`).
    #[must_use]
    pub fn reorder_directory_date_with_options(name: &str, year_first: bool, swap_year: bool) -> Option<String> {
        // Handle dd.mm.yyyy format
        if let Some((date_range, date)) =
            find_first_matching_date(&RE_DD_MM_YYYY, name, has_non_digit_boundaries, |captures| {
                Self::parse_date_from_match(name, captures)
            })
        {
            return Self::format_directory_date(name, date_range, &date);
        }

        // Handle yyyy.mm.dd format
        if let Some((date_range, valid_date)) =
            find_first_matching_date(&RE_YYYY_MM_DD, name, has_non_digit_boundaries, |captures| {
                Self::parse_date_from_match(name, captures)
            })
        {
            let date = if swap_year { valid_date.swap_year()? } else { valid_date };
            return Self::format_directory_date(name, date_range, &date);
        }

        // Handle short dates (dd.mm.yy, or yy.mm.dd when year_first is set)
        if let Some((date_range, date)) =
            find_first_matching_date(&RE_SHORT_DATE_DAY_FIRST, name, has_non_alnum_boundaries, |captures| {
                let date_str = captures.name("date")?.as_str();
                let numbers: Vec<&str> = date_str
                    .split('.')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .collect();
                let [first, month, third] = numbers.as_slice() else {
                    return None;
                };
                (year_first && first.len() == 2)
                    .then(|| Self::parse_from_short(first, month, third))
                    .flatten()
                    .or_else(|| Self::parse_from_short(third, month, first))
            })
        {
            return Self::format_directory_date(name, date_range, &date);
        }

        // Handle short dates in yy.mm.dd order (for example 00.12.25) when year_first is set
        if year_first
            && let Some((date_range, date)) =
                find_first_matching_date(&RE_SHORT_DATE_YEAR_FIRST, name, has_non_alnum_boundaries, |captures| {
                    let date_str = captures.name("date")?.as_str();
                    let numbers: Vec<&str> = date_str
                        .split('.')
                        .map(str::trim)
                        .filter(|part| !part.is_empty())
                        .collect();
                    let [year, month, day] = numbers.as_slice() else {
                        return None;
                    };
                    Self::parse_from_short(year, month, day)
                })
        {
            return Self::format_directory_date(name, date_range, &date);
        }

        None
    }

    /// Convert a formatted date (`YYYY.MM.DD`) to a date separated with dashes instead of dots.
    ///
    /// For example: `Name.2025.12.24` -> `Name.2025-12-24`.
    pub fn replace_file_date_with_directory_date(name: &str) -> Cow<'_, str> {
        if let Some((date_range, date)) =
            find_first_matching_date(&RE_YYYY_MM_DD, name, has_non_digit_boundaries, |captures| {
                Self::parse_date_from_match(name, captures)
            })
            && let Some(replaced) = replace_range(name, date_range, &date.dash_format())
        {
            return Cow::Owned(replaced);
        }
        Cow::Borrowed(name)
    }

    /// Place `date` in `YYYY-MM-DD` form ahead of the surrounding directory text outside `date_range`.
    fn format_directory_date(name: &str, date_range: Range<usize>, date: &Self) -> Option<String> {
        let before = name.get(..date_range.start)?;
        let after = name.get(date_range.end..)?;
        let remainder = Self::format_directory_remainder(before, after);
        Some(format!("{}{remainder}", date.dash_format()))
    }

    /// Format the text surrounding a date removed from a directory name.
    fn format_directory_remainder(before: &str, after: &str) -> String {
        let separators = "_-.";
        let before_trimmed = before.trim();
        let after_trimmed = after.trim();

        if before_trimmed.is_empty() && after_trimmed.is_empty() {
            return String::new();
        }

        if before_trimmed.is_empty() {
            if after.starts_with(|character: char| separators.contains(character)) {
                return after.trim().to_string();
            }
            return format!(" {after_trimmed}");
        }

        if after_trimmed.is_empty() {
            if let Some((separator, rest)) = before_trimmed
                .chars()
                .next_back()
                .filter(|separator| separators.contains(*separator))
                .and_then(|separator| before_trimmed.strip_suffix(separator).map(|rest| (separator, rest)))
            {
                let rest_trimmed = rest.trim();
                if rest_trimmed.is_empty() {
                    return String::new();
                }
                return format!("{separator}{rest_trimmed}");
            }
            return format!(" {before_trimmed}");
        }

        // Trailing separator only (for example `"Trip 31.12.2023."`).
        if after_trimmed.chars().count() == 1
            && let Some(separator) = after_trimmed.chars().next()
            && separators.contains(separator)
        {
            return format!("{separator}{before_trimmed}");
        }

        // Date sat in the middle of the directory name. Join the two halves without duplicating separators.
        let joined = match (before.chars().next_back(), after.chars().next()) {
            (Some(left), Some(right)) if left == right && (separators.contains(left) || left.is_whitespace()) => {
                let left_part = before.strip_suffix(left).unwrap_or(before).trim_end();
                let right_part = after.strip_prefix(right).unwrap_or(after).trim_start();
                if left.is_whitespace() {
                    format!("{left_part} {right_part}")
                } else {
                    format!("{left_part}{left}{right_part}")
                }
            }
            _ => format!("{before_trimmed} {after_trimmed}"),
        };
        format!(" {}", joined.trim())
    }
}

impl std::fmt::Display for Date {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}.{:02}.{:02}", self.year, self.month, self.day)
    }
}

/// Check that a byte range is not adjacent to ASCII digits.
fn has_non_digit_boundaries(text: &str, range: &Range<usize>) -> bool {
    let before_ok = text
        .as_bytes()
        .get(..range.start)
        .and_then(|bytes| bytes.last())
        .is_none_or(|byte| !byte.is_ascii_digit());
    let after_ok = text
        .as_bytes()
        .get(range.end..)
        .and_then(|bytes| bytes.first())
        .is_none_or(|byte| !byte.is_ascii_digit());
    before_ok && after_ok
}

/// Check that a byte range is not adjacent to ASCII letters or digits.
fn has_non_alnum_boundaries(text: &str, range: &Range<usize>) -> bool {
    let before_ok = text
        .as_bytes()
        .get(..range.start)
        .and_then(|bytes| bytes.last())
        .is_none_or(|byte| !byte.is_ascii_alphanumeric());
    let after_ok = text
        .as_bytes()
        .get(range.end..)
        .and_then(|bytes| bytes.first())
        .is_none_or(|byte| !byte.is_ascii_alphanumeric());
    before_ok && after_ok
}

/// Scan `text` for the first non-overlapping valid date match without consuming surrounding separators.
fn find_first_matching_date<T>(
    regex: &Regex,
    text: &str,
    boundary_check: fn(&str, &Range<usize>) -> bool,
    mut parse: impl FnMut(&Captures<'_>) -> Option<T>,
) -> Option<(Range<usize>, T)> {
    let mut offset = 0;
    while offset < text.len() {
        let captures = regex.captures_at(text, offset)?;
        let date_match = captures.name("date")?;
        let range = date_match.range();
        if boundary_check(text, &range)
            && let Some(parsed) = parse(&captures)
        {
            return Some((range, parsed));
        }
        offset = next_char_boundary(text, range.start);
    }
    None
}

/// Scan `text` for the last valid date match without consuming surrounding separators.
fn find_last_matching_date<T>(
    regex: &Regex,
    text: &str,
    boundary_check: fn(&str, &Range<usize>) -> bool,
    mut parse: impl FnMut(&Captures<'_>) -> Option<T>,
) -> Option<(Range<usize>, T)> {
    let mut offset = 0;
    let mut best = None;
    while offset < text.len() {
        let Some(captures) = regex.captures_at(text, offset) else {
            break;
        };
        let Some(date_match) = captures.name("date") else {
            break;
        };
        let range = date_match.range();
        if boundary_check(text, &range)
            && let Some(parsed) = parse(&captures)
        {
            best = Some((range.clone(), parsed));
            offset = range.end;
        } else {
            offset = next_char_boundary(text, range.start);
        }
    }
    best
}

/// Return the next UTF-8 character boundary strictly after `index`.
fn next_char_boundary(text: &str, index: usize) -> usize {
    text.get(index..)
        .and_then(|rest| rest.chars().next())
        .map_or(text.len(), |character| index + character.len_utf8())
}

/// Parse an English month name or abbreviation (case-insensitive) into 1..=12.
fn parse_month_name(month: &str) -> Option<i32> {
    let prefix: String = month.chars().take(3).flat_map(char::to_lowercase).collect();
    match prefix.as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

/// Replace the byte range of a regex match in the text.
fn replace_range(text: &str, range: std::ops::Range<usize>, replacement: &str) -> Option<String> {
    let before = text.get(..range.start)?;
    let after = text.get(range.end..)?;
    Some(format!("{before}{replacement}{after}"))
}

#[cfg(test)]
mod regex_tests {
    use super::*;

    #[test]
    fn correct_date_format() {
        assert!(RE_CORRECT_DATE_FORMAT.is_match("2023.12.30"));
        assert!(RE_CORRECT_DATE_FORMAT.is_match("2024.11.30.txt"));
        assert!(RE_CORRECT_DATE_FORMAT.is_match("2020.01.01"));

        assert!(!RE_CORRECT_DATE_FORMAT.is_match("23.12.30"));
        assert!(!RE_CORRECT_DATE_FORMAT.is_match("0123.12.30"));
        assert!(!RE_CORRECT_DATE_FORMAT.is_match("0000.00.30"));
        assert!(!RE_CORRECT_DATE_FORMAT.is_match("0100.1.2"));
        assert!(!RE_CORRECT_DATE_FORMAT.is_match("2000.1.0"));
        assert!(!RE_CORRECT_DATE_FORMAT.is_match("2024.25.06"));
        assert!(!RE_CORRECT_DATE_FORMAT.is_match("2024.13.01"));
    }

    #[test]
    fn resolution_prefix_or_invalid_month_does_not_block_real_date() {
        assert_eq!(
            Date::reorder_filename_date("video.1080.05.12.2023.mp4", false, false, false),
            Some("video.1080.2023.12.05.mp4".to_string())
        );
        assert_eq!(
            Date::reorder_filename_date("build.2024.25.06.05.12.2023.mp4", false, false, false),
            Some("build.2024.25.06.2023.12.05.mp4".to_string())
        );
    }

    #[test]
    fn short_date_year_first_handles_year_2000_with_day_above_12() {
        assert_eq!(
            Date::reorder_filename_date("clip.00.12.25.mp4", true, false, false),
            Some("clip.2000.12.25.mp4".to_string())
        );
    }

    #[test]
    fn directory_date_does_not_slice_adjacent_digits() {
        assert_eq!(Date::reorder_directory_date("Project 123.05.2024"), None);
        assert_eq!(Date::reorder_directory_date("Archive 01.02.20245"), None);
        assert_eq!(Date::reorder_directory_date("Build 2024.05.123"), None);
        assert_eq!(
            Date::replace_file_date_with_directory_date("Build.12024.05.123"),
            "Build.12024.05.123"
        );
    }

    #[test]
    fn full_date_valid_dates() {
        let valid_cases = [
            "01.02.2024",
            "10.12.2024",
            "1.12.2024",
            "1.2.2024",
            "12.1.2024",
            "_1.2.2024_",
            "11.1.2024.txt",
            "test-11.01.2024.txt",
            "file.11.01.2024.10.txt",
            "test 1.2.2024",
            "some01.02.2024test",
        ];

        for &case in &valid_cases {
            assert!(RE_FULL_DATE.is_match(case), "Expected to match: {case}");
        }
    }

    #[test]
    fn full_date_invalid_dates() {
        let invalid_cases = [
            "01.02.20000",
            "00.02.2024",
            "001.02.2024",
            "01.002.2024",
            "01.2.200",
            "2024.01.001",
            "123.12.2024",
            "01.12.999",
        ];

        for &case in &invalid_cases {
            assert!(!RE_FULL_DATE.is_match(case), "Expected NOT to match: {case}");
        }
    }
}

#[cfg(test)]
mod date_reorder_tests {
    use super::*;

    #[test]
    fn normal_date() {
        let filename = "20.12.23.txt";
        let correct = "2023.12.20.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        let filename = "30.12.23.txt";
        let correct = "2023.12.30.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some(correct.to_string())
        );

        let filename = "ABCGIO1848.09.06.2022.720p.mp4";
        let correct = "ABCGIO1848.2022.06.09.720p.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );
    }

    #[test]
    fn full_date() {
        let filename = "report_20.12.2023.txt";
        let correct = "report_2023.12.20.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        let filename = "01.06.2020.mp4";
        let correct = "2020.06.01.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        let filename = "31.12.2024.New.Years.Eve";
        let correct = "2024.12.31.New.Years.Eve";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        let filename = "recording 15.03.2019 final.mp4";
        let correct = "recording 2019.03.15 final.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // Full date at end of string without extension
        let filename = "backup_28.02.2022";
        let correct = "backup_2022.02.28";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // Full date with single-digit day and month
        let filename = "log_5.3.2021.txt";
        let correct = "log_2021.03.05.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // year_first flag should not affect full 4-digit year dates
        let filename = "event_20.12.2023.txt";
        let correct = "event_2023.12.20.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some(correct.to_string())
        );
    }

    #[test]
    fn short_date() {
        let filename = "report_20.12.23.txt";
        let correct = "report_2023.12.20.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        let filename = "clip_30.01.22.mp4";
        let correct = "clip_2022.01.30.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // Short date at start of string
        let filename = "15.06.21.concert.mp4";
        let correct = "2021.06.15.concert.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // Short date at end of string
        let filename = "session.25.11.19";
        let correct = "session.2019.11.25";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // Short date with space boundary
        let filename = "meeting 14.03.20 notes.txt";
        let correct = "meeting 2020.03.14 notes.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );
    }

    #[test]
    fn single_digit_date() {
        let filename = "report_1.2.23.txt";
        let correct = "report_2023.02.01.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        let filename = "note_3.9.24.mp4";
        let correct = "note_2024.09.03.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // Single-digit day with double-digit month
        let filename = "clip_5.12.22.mkv";
        let correct = "clip_2022.12.05.mkv";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // Double-digit day with single-digit month
        let filename = "video_28.3.21.avi";
        let correct = "video_2021.03.28.avi";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );
    }

    #[test]
    fn single_digit_date_with_full_year() {
        let filename = "report_8.7.2023.txt";
        let correct = "report_2023.07.08.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        let filename = "log_1.1.2020.csv";
        let correct = "log_2020.01.01.csv";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        let filename = "event 9.12.2024 party.mp4";
        let correct = "event 2024.12.09 party.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        let filename = "3.6.2018.txt";
        let correct = "2018.06.03.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );
    }
}

#[cfg(test)]
mod date_format_detection_tests {
    use super::*;

    #[test]
    fn no_date() {
        let filename = "report.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);
        let filename = "123.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);
        let filename = "00.11.22.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some("2000.11.22.txt".to_string())
        );
        let filename = "00.13.22.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);
        let filename = "name1000.5.22.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        // Just text, no numbers at all
        let filename = "holiday.photos.summer";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // Single number
        let filename = "version.2.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // Two numbers but not three
        let filename = "chapter.12.05.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        // Empty string
        let filename = "";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // Only dots
        let filename = "...";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // Numbers with dashes instead of dots
        let filename = "report-20-12-23.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // Year-only
        let filename = "photos.2024.vacation";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // Numbers too large for any date component
        let filename = "item.99.99.99.bin";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
    }

    #[test]
    fn correct_date_format() {
        let filename = "report_2023.12.20.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        let filename = "2024.01.01.newyear.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        let filename = "clip.2019.06.15.720p.mkv";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // At end of string
        let filename = "backup_2022.03.31";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // At start of string
        let filename = "2020.11.28.recording";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // With space boundaries
        let filename = "show 2021.07.04 special.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // Single-digit month and day in correct format
        let filename = "note_2023.1.5.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
    }

    #[test]
    fn correct_date_format_year_first() {
        let filename = "report_2023.12.20.txt";
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        // year_first flag should not change behavior for already correct dates
        let filename = "2024.06.15.photo.jpg";
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "meeting 2019.01.30 notes.txt";
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);
    }
}

#[cfg(test)]
mod year_first_tests {
    use super::*;

    #[test]
    fn full_date_year_first() {
        let filename = "report_23.12.20.txt";
        let correct = "report_2023.12.20.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some(correct.to_string())
        );

        let filename = "clip_24.06.15.mp4";
        let correct = "clip_2024.06.15.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some(correct.to_string())
        );

        let filename = "note_21.01.30.txt";
        let correct = "note_2021.01.30.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some(correct.to_string())
        );
    }

    #[test]
    fn year_first_changes_short_date_interpretation() {
        // Without year_first: 24.06.12 → day=24 is > 12, so unambiguous DD.MM.YY
        let filename = "meeting.24.06.12.mp4";
        let correct_day_first = "meeting.2012.06.24.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct_day_first.to_string())
        );

        // With year_first: 24.06.12 → year=24, month=06, day=12
        let correct_year_first = "meeting.2024.06.12.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some(correct_year_first.to_string())
        );

        // Without year_first: 23.01.05 → day=23, month=01, year=05
        let filename = "show.23.01.05.mkv";
        let correct_day_first = "show.2005.01.23.mkv";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct_day_first.to_string())
        );

        // With year_first: 23.01.05 → year=23, month=01, day=05
        let correct_year_first = "show.2023.01.05.mkv";
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some(correct_year_first.to_string())
        );
    }

    #[test]
    fn year_first_with_ambiguous_short_dates() {
        // All three components <= 12: interpretation depends on year_first
        let filename = "file.12.06.11.txt";
        // year_first=false: DD.MM.YY → day=12, month=06, year=11
        let correct_day_first = "file.2011.06.12.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct_day_first.to_string())
        );

        // year_first=true: YY.MM.DD → year=12, month=06, day=11
        let correct_year_first = "file.2012.06.11.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some(correct_year_first.to_string())
        );

        // Another ambiguous case
        let filename = "clip.10.03.08.avi";
        let correct_day_first = "clip.2008.03.10.avi";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct_day_first.to_string())
        );
        let correct_year_first = "clip.2010.03.08.avi";
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some(correct_year_first.to_string())
        );
    }

    #[test]
    fn year_first_does_not_affect_full_year_dates() {
        // DD.MM.YYYY: year_first flag should not change interpretation
        let filename = "event_15.03.2024.txt";
        let correct = "event_2024.03.15.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some(correct.to_string())
        );

        // MM.DD.YYYY with unambiguous day > 12
        let filename = "report.01.25.2020.mp4";
        let correct = "report.2020.01.25.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some(correct.to_string())
        );
    }

    #[test]
    fn year_first_with_various_boundaries() {
        // With dot separator
        let filename = "show.22.11.05.recording";
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some("show.2022.11.05.recording".to_string())
        );

        // With space boundaries
        let filename = "show 22.11.05 recording";
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some("show 2022.11.05 recording".to_string())
        );

        // At start of string
        let filename = "21.03.15.concert.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some("2021.03.15.concert.mp4".to_string())
        );

        // At end of string
        let filename = "backup.20.01.09";
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some("backup.2020.01.09".to_string())
        );

        // With underscore boundary
        let filename = "log_19.06.12_final.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some("log_2019.06.12_final.txt".to_string())
        );
    }
}

#[cfg(test)]
mod invalid_date_tests {
    use super::*;

    #[test]
    fn not_a_valid_date() {
        let filename = "test-EKS510.13.720p.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "testing08.12.1080p.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        // Month 13 is invalid
        let filename = "data.31.13.2024.csv";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // Day 0 is invalid
        let filename = "file.0.12.2023.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // Month 0 is invalid
        let filename = "file.15.0.2023.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // Resolution-like numbers should not be dates
        let filename = "video.1920.1080.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        let filename = "render.3840.2160.output.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // Year too far in the future
        let filename = "plan.01.06.2099.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // Year too old
        let filename = "archive.15.03.1980.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
    }

    #[test]
    fn days_past_the_end_of_the_month_are_invalid() {
        assert_eq!(
            Date::reorder_filename_date("Video 31.02.2020.mp4", false, false, false),
            None
        );
        assert_eq!(
            Date::reorder_filename_date("Clip 2.31.2020.mp4", false, false, false),
            None
        );
        assert_eq!(
            Date::reorder_filename_date("Note 31.04.2021.txt", false, false, false),
            None
        );
        assert_eq!(Date::reorder_directory_date("Trip 31.04.2021"), None);
        assert_eq!(Date::reorder_directory_date("Trip 30.02.2021"), None);
        assert!(Date::try_from(2020, 2, 29).is_some(), "2020 is a leap year");
        assert!(Date::try_from(2021, 2, 29).is_none());
    }

    #[test]
    fn only_the_matched_date_is_rewritten() {
        let renamed = Date::reorder_filename_date("Show 11.2.20 1.2.20.mp4", false, false, false)
            .expect("a short date should be found");
        assert!(renamed.starts_with("Show 11.2.20 "), "{renamed}");
        assert!(!renamed.contains("12020"), "{renamed}");

        let renamed = Date::reorder_filename_date("Show 11.12.2020 1.12.2020.mp4", false, false, false)
            .expect("a full date should be found");
        assert!(renamed.starts_with("Show 11.12.2020 "), "{renamed}");
    }
}

#[cfg(test)]
mod ordinal_tests {
    use super::*;

    #[test]
    fn ordinal_numbers_not_detected_as_date() {
        // "2nd" should not be split into date digit "2" + leftover "nd"
        let filename = "01.04.2nd.Live";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "01.04.1st.Recording";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "03.05.3rd.Edition";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "10.04.4th.Season";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);
    }

    #[test]
    fn ordinal_higher_numbers_not_detected_as_date() {
        // Higher ordinals that could be confused with months or days
        let filename = "01.04.5th.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "01.04.9th.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "01.04.10th.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "01.04.11th.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "01.04.12th.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        // Two-digit ordinals that look like valid day values
        let filename = "01.04.21st.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "01.04.22nd.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "01.04.23rd.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "01.04.31st.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);
    }

    #[test]
    fn ordinal_at_different_positions_not_detected_as_date() {
        // Ordinal at the start before two numbers
        let filename = "2nd.01.04.Live";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "1st.03.05.Song";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "3rd.10.12.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "22nd.01.04.Live";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        // Ordinal in the middle position
        let filename = "01.2nd.04.Live";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "05.1st.12.Recording";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        // Only ordinal and numbers at string boundaries
        let filename = "2nd.01.04";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "1st.05.12";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "23rd.01.04";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);
    }

    #[test]
    fn ordinal_at_end_of_string_not_detected_as_date() {
        let filename = "01.04.2nd";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "01.04.1st";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "01.04.3rd";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "01.04.22nd";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);
    }

    #[test]
    fn ordinal_with_varied_name_lengths_not_detected_as_date() {
        // Very short names
        let filename = "01.04.2nd.A";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "01.04.3rd.X";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        // Long multi-part names
        let filename = "01.04.2nd.Live.Recording.Session";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "Some.Long.Name.01.04.3rd.Edition.Remastered";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);
    }

    #[test]
    fn ordinal_with_different_boundaries_not_detected_as_date() {
        // With spaces as boundaries
        let filename = "Show 01.04.2nd Live";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "Song 03.05.1st Recording";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "Album 2nd.01.04 Live";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        // File extensions
        let filename = "Show.01.04.2nd.txt";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "Show.01.04.3rd.csv";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "Show.01.04.1st.avi";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        // Ordinal right before file extension
        let filename = "Show.01.04.2nd.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "Show.03.05.1st.mkv";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        // Mixed spaces and dots with ordinals
        let filename = "Concert 01.04.2nd.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "Concert.01.04 2nd Live.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);
    }

    #[test]
    fn ordinal_with_nearby_real_date() {
        // Ordinal adjacent to full year: real date is detected and flipped,
        // but the ordinal itself is not consumed as part of the date
        let filename = "3rd.01.04.2024.Live";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some("3rd.2024.04.01.Live".to_string())
        );

        let filename = "1st.10.12.2023.Song";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some("1st.2023.12.10.Song".to_string())
        );

        // Ordinal between numbers that don't form a date without it
        let filename = "Show.01.04.2nd.24.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        // Real short date before ordinal: date is detected, ordinal is not part of it
        let filename = "Show.24.01.04.2nd.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some("Show.2004.01.24.2nd.mp4".to_string())
        );
        assert_eq!(
            Date::reorder_filename_date(filename, true, false, false),
            Some("Show.2024.01.04.2nd.mp4".to_string())
        );

        // Already correct date format followed by ordinal: skipped (already year-first)
        let filename = "2024.01.04.3rd.Edition";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        let filename = "2023.10.12.1st.Song";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        let filename = "2024.06.15.22nd.Anniversary.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // Ordinal after full year date that needs flipping
        let filename = "01.04.2024.3rd.Edition";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some("2024.04.01.3rd.Edition".to_string())
        );

        let filename = "10.12.2023.1st.Song";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some("2023.12.10.1st.Song".to_string())
        );

        let filename = "06.15.2024.22nd.Anniversary.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some("2024.06.15.22nd.Anniversary.mp4".to_string())
        );
    }
}

#[cfg(test)]
mod extra_numbers_tests {
    use super::*;

    #[test]
    fn extra_numbers() {
        let name = "meeting.500.2023.02.03";
        assert_eq!(Date::reorder_filename_date(name, true, false, false), None);
        let name = "something.500.24.07.12";
        let correct = "something.500.2012.07.24";
        assert_eq!(
            Date::reorder_filename_date(name, false, false, false),
            Some(correct.to_string())
        );
        let name = "something.500.24.07.12";
        let correct = "something.500.2024.07.12";
        assert_eq!(
            Date::reorder_filename_date(name, true, false, false),
            Some(correct.to_string())
        );
        let name = "meeting 0000.2019-11-17";
        assert_eq!(Date::reorder_filename_date(name, true, false, false), None);
        let name = "meeting 0000.11.22.pdf";
        assert_eq!(Date::reorder_filename_date(name, true, false, false), None);
        let name = "meeting 00.11.2022.pdf";
        assert_eq!(Date::reorder_filename_date(name, false, false, false), None);
        let name = "2000.11.2022.pdf";
        assert_eq!(Date::reorder_filename_date(name, false, false, false), None);
        let name = "2000.11.200.pdf";
        assert_eq!(Date::reorder_filename_date(name, false, false, false), None);
        let name = "1080.11.200.pdf";
        assert_eq!(Date::reorder_filename_date(name, false, false, false), None);
        let name = "600.00.11.2222.pdf";
        assert_eq!(Date::reorder_filename_date(name, false, false, false), None);
        let name = "99 meeting 20 2019-11-17";
        assert_eq!(Date::reorder_filename_date(name, true, false, false), None);
    }
}

#[cfg(test)]
mod swap_year_tests {
    use super::*;

    #[test]
    fn swap_year() {
        let filename = "2023.12.05.jpg";
        let correct = "2005.12.23.jpg";
        let result = Date::reorder_filename_date(filename, false, true, true);
        assert_eq!(result, Some(correct.to_string()));

        let filename = "photo 2023.12.05.jpg";
        let correct = "photo 2005.12.23.jpg";
        let result = Date::reorder_filename_date(filename, false, true, true);
        assert_eq!(result, Some(correct.to_string()));

        let filename = "photo-2001.09.24.jpg";
        let correct = "photo-2024.09.01.jpg";
        let result = Date::reorder_filename_date(filename, true, true, true);
        assert_eq!(result, Some(correct.to_string()));

        let filename = "clip.2001.01.09.mov";
        let correct = "clip.2009.01.01.mov";
        let result = Date::reorder_filename_date(filename, true, true, true);
        assert_eq!(result, Some(correct.to_string()));
    }

    #[test]
    fn swap_year_with_various_extensions() {
        let filename = "2010.06.20.mp4";
        let correct = "2020.06.10.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );

        let filename = "2010.06.20.mkv";
        let correct = "2020.06.10.mkv";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );

        let filename = "2010.06.20.txt";
        let correct = "2020.06.10.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );

        let filename = "2003.11.22.avi";
        let correct = "2022.11.03.avi";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );
    }

    #[test]
    fn swap_year_at_different_positions() {
        // Date at start of filename
        let filename = "2005.12.23.holiday.clip";
        let correct = "2023.12.05.holiday.clip";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );

        // Date in the middle
        let filename = "vacation.2005.12.23.final.mp4";
        let correct = "vacation.2023.12.05.final.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );

        // Date at end of string
        let filename = "archive.2005.12.23";
        let correct = "archive.2023.12.05";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );

        // Date with space boundaries
        let filename = "show 2003.08.21 episode.mp4";
        let correct = "show 2021.08.03 episode.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );

        // Date with dash boundary
        let filename = "rec-2002.11.18.mp4";
        let correct = "rec-2018.11.02.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );
    }

    #[test]
    fn swap_year_with_single_digit_result() {
        // Swap produces single-digit day (should be zero-padded)
        let filename = "2001.06.20.mp4";
        let correct = "2020.06.01.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );

        let filename = "2003.09.15.mkv";
        let correct = "2015.09.03.mkv";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );

        let filename = "2009.01.24.txt";
        let correct = "2024.01.09.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );
    }

    #[test]
    fn swap_year_does_not_apply_to_non_correct_format() {
        // DD.MM.YYYY gets reordered but NOT swapped, even with swap flag
        let filename = "05.12.2023.jpg";
        let correct = "2023.12.05.jpg";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );

        // Short date DD.MM.YY gets reordered but NOT swapped
        let filename = "15.06.23.mp4";
        let correct = "2023.06.15.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );

        // MM.DD.YYYY gets reordered but NOT swapped
        let filename = "03.15.2020.txt";
        let correct = "2020.03.15.txt";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );
    }

    #[test]
    fn swap_year_with_year_first_flag() {
        // year_first should not affect swap behavior on correct format dates
        let filename = "2005.12.23.jpg";
        let correct = "2023.12.05.jpg";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );
        assert_eq!(
            Date::reorder_filename_date(filename, true, true, false),
            Some(correct.to_string())
        );

        let filename = "2010.06.20.mp4";
        let correct = "2020.06.10.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );
        assert_eq!(
            Date::reorder_filename_date(filename, true, true, false),
            Some(correct.to_string())
        );
    }

    #[test]
    fn swap_year_boundary_values() {
        // Day 1 → year suffix 01
        let filename = "2001.06.20.mp4";
        let correct = "2020.06.01.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );

        // Day 31 → year suffix 31 (would be 2031, likely future/invalid)
        let filename = "2001.01.31.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, true, false), None);

        // Day matches current year suffix → year becomes same as original year suffix
        let filename = "2010.05.10.mp4";
        let correct = "2010.05.10.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );
    }

    #[test]
    fn swap_year_invalid_future_year() {
        let future_suffix = (*CURRENT_YEAR + 1) % 100;
        let filename = format!("sample_2024.06.{future_suffix:02}.mp4");
        // Should return None because new_year = 20{suffix} > CURRENT_YEAR
        assert_eq!(Date::reorder_filename_date(&filename, true, true, false), None);
    }

    #[test]
    fn swap_year_does_not_trigger_without_flag() {
        let filename = "photo_2023.12.05.jpg";
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);

        let filename = "clip_2005.06.20.mp4";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);

        // Without swap, correct format is simply skipped
        let filename = "2010.03.15.recording.mkv";
        assert_eq!(Date::reorder_filename_date(filename, false, false, false), None);
        assert_eq!(Date::reorder_filename_date(filename, true, false, false), None);
    }

    #[test]
    fn swap_year_with_long_names() {
        let filename = "My.Favorite.Show.2005.12.23.720p.x264.mp4";
        let correct = "My.Favorite.Show.2023.12.05.720p.x264.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );

        let filename = "Concert Recording Live 2003.08.21 Final Mix.mp4";
        let correct = "Concert Recording Live 2021.08.03 Final Mix.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, true, false),
            Some(correct.to_string())
        );
    }
}

#[cfg(test)]
mod mm_dd_yyyy_tests {
    use super::*;

    #[test]
    fn date_format_mm_dd_yyyy() {
        // MM.DD.YYYY format where day > 12 (unambiguous)
        let filename = "01.26.2019.2160p.x264.mp4";
        let correct = "2019.01.26.2160p.x264.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // MM.DD.YYYY with different resolution
        let filename = "video.03.15.2020.1080p.mp4";
        let correct = "video.2020.03.15.1080p.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // MM.DD.YYYY at the start of filename
        let filename = "12.25.2021.holiday.video.mp4";
        let correct = "2021.12.25.holiday.video.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // MM.DD.YYYY with 720p resolution
        let filename = "clip.06.30.2022.720p.x265.mkv";
        let correct = "clip.2022.06.30.720p.x265.mkv";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // MM.DD.YYYY where day is 13 (minimum unambiguous day)
        let filename = "test.01.13.2023.mp4";
        let correct = "test.2023.01.13.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // MM.DD.YYYY where day is 31
        let filename = "file.07.31.2019.480p.avi";
        let correct = "file.2019.07.31.480p.avi";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );
    }

    #[test]
    fn date_format_mm_dd_yyyy_with_various_resolutions() {
        // Test with 2160p (4K) resolution adjacent to year
        let filename = "01.26.2019.2160p.x264.mp4";
        let correct = "2019.01.26.2160p.x264.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // Test with 1440p resolution
        let filename = "02.14.2020.1440p.hevc.mp4";
        let correct = "2020.02.14.1440p.hevc.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // Test with 1080p resolution
        let filename = "11.22.2018.1080p.bluray.mkv";
        let correct = "2018.11.22.1080p.bluray.mkv";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );

        // Test with 360p resolution
        let filename = "04.28.2017.360p.web.mp4";
        let correct = "2017.04.28.360p.web.mp4";
        assert_eq!(
            Date::reorder_filename_date(filename, false, false, false),
            Some(correct.to_string())
        );
    }
}

#[cfg(test)]
mod directory_tests {
    use super::*;

    #[test]
    fn a_name_that_is_only_a_date_has_no_trailing_separator() {
        assert_eq!(
            Date::reorder_directory_date("01.01.2020"),
            Some("2020-01-01".to_string())
        );
        assert_eq!(
            Date::reorder_directory_date("2020.01.01"),
            Some("2020-01-01".to_string())
        );
        assert_eq!(
            Date::reorder_directory_date(" 01.01.2020 "),
            Some("2020-01-01".to_string())
        );
    }

    #[test]
    fn dd_mm_yyyy_format() {
        let dirname = "photos_31.12.2023";
        let correct = "2023-12-31_photos";
        assert_eq!(Date::reorder_directory_date(dirname), Some(correct.to_string()));

        let dirname = "31.12.2023 some files";
        let correct = "2023-12-31 some files";
        assert_eq!(Date::reorder_directory_date(dirname), Some(correct.to_string()));
    }

    #[test]
    fn yyyy_mm_dd_format() {
        let dirname = "archive_2023.01.02";
        let correct = "2023-01-02_archive";
        assert_eq!(Date::reorder_directory_date(dirname), Some(correct.to_string()));

        let dirname = "archive2003.01.02";
        let correct = "2003-01-02 archive";
        assert_eq!(Date::reorder_directory_date(dirname), Some(correct.to_string()));

        let dirname = "2021.11.22  archive";
        let correct = "2021-11-22 archive";
        assert_eq!(Date::reorder_directory_date(dirname), Some(correct.to_string()));

        let dirname = "2021.11.22-archive";
        let correct = "2021-11-22-archive";
        assert_eq!(Date::reorder_directory_date(dirname), Some(correct.to_string()));

        let dirname = "2021.11.22archive";
        let correct = "2021-11-22 archive";
        assert_eq!(Date::reorder_directory_date(dirname), Some(correct.to_string()));
    }

    #[test]
    fn single_digit_date() {
        let dirname = "event_2.7.2023";
        let correct = "2023-07-02_event";
        assert_eq!(Date::reorder_directory_date(dirname), Some(correct.to_string()));

        let dirname = "event 1.2.2015";
        let correct = "2015-02-01 event";
        assert_eq!(Date::reorder_directory_date(dirname), Some(correct.to_string()));

        let dirname = "2.2.2022event2";
        let correct = "2022-02-02 event2";
        assert_eq!(Date::reorder_directory_date(dirname), Some(correct.to_string()));
    }

    #[test]
    fn no_date() {
        let dirname = "general archive";
        assert_eq!(Date::reorder_directory_date(dirname), None);

        let dirname = "general archive 123456";
        assert_eq!(Date::reorder_directory_date(dirname), None);

        let dirname = "archive 2021";
        assert_eq!(Date::reorder_directory_date(dirname), None);

        let dirname = "2021";
        assert_eq!(Date::reorder_directory_date(dirname), None);
    }

    #[test]
    fn unrecognized_date_format() {
        let dirname = "backup_2023-12";
        assert_eq!(Date::reorder_directory_date(dirname), None);

        let dirname = "backup_20001031";
        assert_eq!(Date::reorder_directory_date(dirname), None);
    }

    #[test]
    fn correct_format_with_different_separators() {
        let dirname = "meeting 2023-02-03";
        assert_eq!(Date::reorder_directory_date(dirname), None);
        let dirname = "something2000-2000-09-09";
        assert_eq!(Date::reorder_directory_date(dirname), None);
        let dirname = "99 meeting 2019-11-17";
        assert_eq!(Date::reorder_directory_date(dirname), None);
    }

    #[test]
    fn replace_file_date_with_directory_date() {
        assert_eq!(
            Date::replace_file_date_with_directory_date("Name.2025.12.24"),
            "Name.2025-12-24"
        );

        assert_eq!(Date::replace_file_date_with_directory_date("2024.09.09"), "2024-09-09");
    }

    #[test]
    fn directory_date_options_support_swap_year_and_short_dates() {
        assert_eq!(
            Date::reorder_directory_date_with_options("archive_2005.12.23", false, true),
            Some("2023-12-05_archive".to_string())
        );
        assert_eq!(
            Date::reorder_directory_date_with_options("2005.12.23 photos", false, true),
            Some("2023-12-05 photos".to_string())
        );
        assert_eq!(
            Date::reorder_directory_date_with_options("2001.01.31", false, true),
            None
        );

        assert_eq!(
            Date::reorder_directory_date_with_options("photos_20.12.23", false, false),
            Some("2023-12-20_photos".to_string())
        );
        assert_eq!(
            Date::reorder_directory_date_with_options("12.06.11 trip", false, false),
            Some("2011-06-12 trip".to_string())
        );
        assert_eq!(
            Date::reorder_directory_date_with_options("12.06.11 trip", true, false),
            Some("2012-06-11 trip".to_string())
        );
        assert_eq!(
            Date::reorder_directory_date_with_options("photos_23.12.20", true, false),
            Some("2023-12-20_photos".to_string())
        );
        assert_eq!(
            Date::reorder_directory_date_with_options("00.12.25 holiday", true, false),
            Some("2000-12-25 holiday".to_string())
        );
        assert_eq!(
            Date::reorder_directory_date_with_options("99.06.15 archive", true, false),
            Some("1999-06-15 archive".to_string())
        );
        assert_eq!(
            Date::reorder_directory_date_with_options("Show 01.04.22nd Live", false, false),
            None
        );
    }
}

#[cfg(test)]
mod test_bugfix_regressions {
    use super::*;

    #[test]
    fn swap_year_matches_date_after_underscore() {
        assert_eq!(
            Date::reorder_filename_date("report_2023.12.05.txt", false, true, false),
            Some("report_2005.12.23.txt".to_string())
        );
    }

    #[test]
    fn invalid_date_does_not_consume_separator_before_valid_date() {
        assert_eq!(
            Date::reorder_filename_date("31.02.2024.25.06.2023.txt", false, false, false),
            Some("31.02.2024.2023.06.25.txt".to_string())
        );
        assert_eq!(
            Date::reorder_directory_date("2024.02.31.2023.06.05"),
            Some("2023-06-05.2024.02.31".to_string())
        );
    }

    #[test]
    fn parse_from_short_supports_1991_through_1999() {
        let date = Date::parse_from_short("99", "06", "15").expect("1999 should be valid");
        assert_eq!(date.year, 1999);
        assert_eq!(date.month, 6);
        assert_eq!(date.day, 15);
    }

    #[test]
    fn middle_directory_date_collapses_surrounding_separators() {
        assert_eq!(
            Date::reorder_directory_date("Trip 31.12.2023 Finland"),
            Some("2023-12-31 Trip Finland".to_string())
        );
        assert_eq!(
            Date::reorder_directory_date("Trip_31.12.2023_Finland"),
            Some("2023-12-31 Trip_Finland".to_string())
        );
        assert_eq!(
            Date::reorder_directory_date("Trip 31.12.2023."),
            Some("2023-12-31.Trip".to_string())
        );
    }

    #[test]
    fn convert_written_dates_validates_calendar_dates() {
        assert_eq!(
            Date::convert_written_dates("Event.Jan.15.2024.mp4"),
            "Event.2024.01.15.mp4"
        );
        assert_eq!(Date::convert_written_dates("15.September.2020.Trip"), "2020.09.15.Trip");
        assert_eq!(Date::convert_written_dates("2024.Feb.5.Log"), "2024.02.05.Log");
        assert_eq!(Date::convert_written_dates("Feb.31.2020.Fake"), "Feb.31.2020.Fake");
    }
}

#[cfg(test)]
mod test_written_date_conversion {
    use super::*;

    #[test]
    fn name_without_written_date_is_unchanged() {
        assert_eq!(
            Date::convert_written_dates("Some.File.2024.01.15.mp4"),
            "Some.File.2024.01.15.mp4"
        );
        assert_eq!(Date::convert_written_dates("Plain Name"), "Plain Name");
        assert_eq!(Date::convert_written_dates(""), "");
    }

    #[test]
    fn each_written_pattern_converts() {
        assert_eq!(Date::convert_written_dates("Show.Dec.25.2023"), "Show.2023.12.25");
        assert_eq!(Date::convert_written_dates("Show.25.December.2023"), "Show.2023.12.25");
        assert_eq!(Date::convert_written_dates("Show.2023.Dec.25"), "Show.2023.12.25");
    }

    #[test]
    fn several_patterns_in_one_name_all_convert() {
        assert_eq!(
            Date::convert_written_dates("A.Jan.2.2020.B.3.March.2021.C.2022.Apr.4"),
            "A.2020.01.02.B.2021.03.03.C.2022.04.04"
        );
    }

    #[test]
    fn invalid_written_date_next_to_valid_one_is_kept() {
        assert_eq!(
            Date::convert_written_dates("Feb.30.2020.and.Mar.1.2020"),
            "Feb.30.2020.and.2020.03.01"
        );
    }
}

#[cfg(test)]
mod date_struct_tests {
    use super::*;

    #[test]
    fn try_from_valid_date() {
        let date = Date::try_from(2024, 6, 15);
        assert!(date.is_some());
        let date = date.unwrap();
        assert_eq!(date.year, 2024);
        assert_eq!(date.month, 6);
        assert_eq!(date.day, 15);
    }

    #[test]
    fn try_from_invalid_year_too_old() {
        let date = Date::try_from(1980, 6, 15);
        assert!(date.is_none());
    }

    #[test]
    fn try_from_invalid_year_future() {
        let date = Date::try_from(2099, 6, 15);
        assert!(date.is_none());
    }

    #[test]
    fn try_from_invalid_month_zero() {
        let date = Date::try_from(2024, 0, 15);
        assert!(date.is_none());
    }

    #[test]
    fn try_from_invalid_month_thirteen() {
        let date = Date::try_from(2024, 13, 15);
        assert!(date.is_none());
    }

    #[test]
    fn try_from_invalid_day_zero() {
        let date = Date::try_from(2024, 6, 0);
        assert!(date.is_none());
    }

    #[test]
    fn try_from_invalid_day_32() {
        let date = Date::try_from(2024, 6, 32);
        assert!(date.is_none());
    }

    #[test]
    fn parse_from_short_valid() {
        let date = Date::parse_from_short("24", "06", "15");
        assert!(date.is_some());
        let date = date.unwrap();
        assert_eq!(date.year, 2024);
        assert_eq!(date.month, 6);
        assert_eq!(date.day, 15);
    }

    #[test]
    fn parse_from_short_invalid_year_length() {
        let date = Date::parse_from_short("2024", "06", "15");
        assert!(date.is_none());
    }

    #[test]
    fn parse_from_short_invalid_year_single_digit() {
        let date = Date::parse_from_short("4", "06", "15");
        assert!(date.is_none());
    }

    #[test]
    fn swap_year_valid() {
        // 2005.12.23 -> 2023.12.05
        let date = Date::try_from(2005, 12, 23).unwrap();
        let swapped = date.swap_year();
        assert!(swapped.is_some());
        let swapped = swapped.unwrap();
        assert_eq!(swapped.year, 2023);
        assert_eq!(swapped.month, 12);
        assert_eq!(swapped.day, 5);
    }

    #[test]
    fn swap_year_invalid_result() {
        // Would result in invalid year (future)
        let date = Date::try_from(2001, 6, 99).unwrap_or(Date {
            year: 2001,
            month: 6,
            day: 99,
        });
        let swapped = date.swap_year();
        assert!(swapped.is_none());
    }

    #[test]
    fn dash_format() {
        let date = Date::try_from(2024, 6, 5).unwrap();
        assert_eq!(date.dash_format(), "2024-06-05");
    }

    #[test]
    fn dash_format_pads_single_digits() {
        let date = Date::try_from(2024, 1, 3).unwrap();
        assert_eq!(date.dash_format(), "2024-01-03");
    }

    #[test]
    fn dot_format() {
        let date = Date::try_from(2024, 6, 5).unwrap();
        assert_eq!(date.dot_format(), "2024.06.05");
    }

    #[test]
    fn dot_format_pads_single_digits() {
        let date = Date::try_from(2024, 1, 3).unwrap();
        assert_eq!(date.dot_format(), "2024.01.03");
    }

    #[test]
    fn display_format() {
        let date = Date::try_from(2024, 6, 15).unwrap();
        let display = format!("{date}");
        assert_eq!(display, "2024.06.15");
    }

    #[test]
    fn boundary_year_1991() {
        let date = Date::try_from(1991, 1, 1);
        assert!(date.is_some());
    }

    #[test]
    fn boundary_year_1990() {
        // 1990 is NOT valid (year > 1990 required)
        let date = Date::try_from(1990, 1, 1);
        assert!(date.is_none());
    }

    #[test]
    fn boundary_month_12() {
        let date = Date::try_from(2024, 12, 15);
        assert!(date.is_some());
    }

    #[test]
    fn boundary_day_31() {
        let date = Date::try_from(2024, 1, 31);
        assert!(date.is_some());
    }
}

#[cfg(test)]
mod test_date_mutation_boundaries {
    use super::*;

    #[test]
    fn current_year_is_valid_and_next_year_is_rejected() {
        assert!(Date::try_from(*CURRENT_YEAR, 1, 1).is_some());
        assert!(Date::try_from(*CURRENT_YEAR + 1, 1, 1).is_none());
    }

    #[test]
    fn directory_remainder_preserves_mismatched_and_non_separator_flanks() {
        let mismatched = Date::format_directory_remainder("Trip-", "_Photos");
        assert_eq!(mismatched, " Trip- _Photos");

        let letters = Date::format_directory_remainder("foa", "abar");
        assert_eq!(letters, " foa abar");
    }

    #[test]
    fn parse_month_name_recognizes_all_twelve_months() {
        let months = [
            ("Jan", 1),
            ("February", 2),
            ("Mar", 3),
            ("April", 4),
            ("May", 5),
            ("Jun", 6),
            ("July", 7),
            ("Aug", 8),
            ("Sep", 9),
            ("Oct", 10),
            ("Nov", 11),
            ("December", 12),
        ];

        for (name, expected) in months {
            assert_eq!(parse_month_name(name), Some(expected), "month {name}");
        }
        assert_eq!(parse_month_name("nope"), None);
    }
}

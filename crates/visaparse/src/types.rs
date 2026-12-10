//! Domain types, integer-cent currency formatting, date filtering, and reconciliation warnings.

use std::cmp::Ordering;
use std::fmt;
use std::path::PathBuf;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use jiff::civil::Date;
use regex::Regex;
use serde::Serialize;
use serde::ser::{SerializeStruct, Serializer};

/// Fallback category label for merchants that do not match any configured rule.
pub const UNCATEGORIZED: &str = "Other";

/// Unified regex matching a trailing signed currency amount with optional space-grouped thousands.
///
/// Accepts ASCII `-`, Unicode minus `−` (`U+2212`), and `+`, decimal comma or dot,
/// and ASCII space, NBSP (`U+00A0`), NNBSP (`U+202F`), thin space (`U+2009`), or figure space (`U+2007`)
/// as thousands grouping separators.
static RE_TRAILING_SIGNED_AMOUNT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?s)(?:(?P<before>\S.*?)\s+)?(?P<sum>(?:[+\-\u{2212}][ \u{00a0}\u{202f}\u{2009}\u{2007}]?)?(?:\d{1,3}(?:[ \u{00a0}\u{202f}\u{2009}\u{2007}]\d{3})+|\d+)[,.]\d+)\s*$",
    )
    .expect("valid trailing signed amount pattern")
});

/// Year and month identifying a statement period or filter boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct StatementMonth {
    /// Four-digit calendar year.
    pub year: i32,
    /// Calendar month in the range `1..=12`.
    pub month: i32,
}

/// Metadata extracted from one Finvoice XML statement file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatementMetadata {
    /// Original filesystem path of the XML statement.
    pub source_path: PathBuf,
    /// Hex-encoded BLAKE3 digest of the raw XML bytes.
    pub content_hash: String,
    /// Raw file size in bytes.
    pub file_size: u64,
    /// File modification timestamp in whole seconds since the Unix epoch, if available.
    pub modified_time: Option<i64>,
    /// Subsecond nanoseconds of the modification timestamp.
    pub modified_time_ns: i64,
    /// Invoice number from `<InvoiceNumber>`, if present.
    pub invoice_number: Option<String>,
    /// Start date of the invoicing period, if present.
    #[serde(serialize_with = "serialize_optional_date")]
    pub period_start: Option<Date>,
    /// End date of the invoicing period, if present.
    #[serde(serialize_with = "serialize_optional_date")]
    pub period_end: Option<Date>,
    /// Resolved year and month used to assign purchase years.
    pub statement_month: StatementMonth,
    /// Declared transaction total from the XML statement in integer cents, if present.
    pub declared_total_cents: Option<i64>,
    /// Sum of parsed transaction amounts in integer cents.
    pub parsed_total_cents: i64,
    /// Card product name from `<ArticleName>`, if present.
    pub card_name: Option<String>,
}

/// One parsed Finvoice XML statement with its metadata and transactions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedStatement {
    /// Statement metadata and reconciliation totals.
    pub metadata: StatementMetadata,
    /// Transactions extracted from this statement.
    pub items: Vec<VisaItem>,
}

/// One credit card transaction stored with exact integer-cent precision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisaItem {
    /// Transaction calendar date.
    pub date: Date,
    /// Original cleaned merchant text from the statement before normalization.
    pub raw_name: String,
    /// Normalized uppercase merchant name.
    pub name: String,
    /// Signed transaction amount in integer cents (negative for refunds and credits).
    pub sum_cents: i64,
    /// Assigned spending category label.
    pub category: String,
}

/// Aggregated total and transaction count for one normalized merchant name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MerchantTotal {
    /// Normalized merchant name.
    pub name: String,
    /// Signed total spend in integer cents.
    pub sum_cents: i64,
    /// Number of transactions for this merchant.
    pub count: usize,
}

/// Filter criteria for selecting transactions by year, month range, category, or merchant text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DateFilter {
    /// Restrict results to these calendar years when non-empty.
    pub years: Vec<i32>,
    /// Inclusive lower bound month (`YYYY-MM`).
    pub from: Option<StatementMonth>,
    /// Inclusive upper bound month (`YYYY-MM`).
    pub to: Option<StatementMonth>,
    /// Restrict results to these categories (case-insensitive) when non-empty.
    pub categories: Vec<String>,
    /// Restrict results to items whose merchant name contains this substring (case-insensitive).
    pub merchant_query: Option<String>,
}

/// Reconciliation issue detected while parsing or inspecting statements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReconciliationWarning {
    /// Declared statement total does not match the sum of parsed transactions.
    TotalMismatch {
        /// Source XML path.
        source_path: String,
        /// Invoice number if present on the statement.
        invoice_number: Option<String>,
        /// Statement-declared total in integer cents.
        declared_cents: i64,
        /// Parsed transaction sum in integer cents.
        parsed_cents: i64,
        /// Difference (`parsed_cents - declared_cents`) in integer cents.
        difference_cents: i64,
    },
    /// Identical XML content was encountered at another path.
    DuplicateStatement {
        /// Duplicate XML path that was skipped.
        source_path: String,
        /// Existing statement path already stored for the same content hash.
        existing_path: String,
        /// Shared BLAKE3 content hash.
        content_hash: String,
    },
    /// One or more calendar months are missing between the earliest and latest statements.
    MissingMonths {
        /// Earliest covered statement month.
        from: StatementMonth,
        /// Latest covered statement month.
        to: StatementMonth,
        /// Missing calendar months in ascending chronological order.
        missing: Vec<StatementMonth>,
    },
}

impl StatementMonth {
    /// Create a validated `StatementMonth`.
    ///
    /// # Errors
    /// Returns an error if `month` is outside `1..=12`.
    pub fn new(year: i32, month: i32) -> Result<Self> {
        if !(1..=12).contains(&month) {
            bail!("Invalid month {month}: expected 1..=12");
        }
        Ok(Self { year, month })
    }

    /// Parse a `YYYY-MM` string into a `StatementMonth`.
    ///
    /// # Errors
    /// Returns an error if the format is not `YYYY-MM` or the values are out of range.
    pub fn parse_year_month(value: &str) -> Result<Self> {
        let trimmed = value.trim();
        let (year_str, month_str) = trimmed
            .split_once('-')
            .with_context(|| format!("Invalid year-month '{trimmed}': expected YYYY-MM"))?;
        if year_str.len() != 4 || month_str.len() != 2 {
            bail!("Invalid year-month '{trimmed}': expected YYYY-MM");
        }
        let year: i32 = year_str
            .parse()
            .with_context(|| format!("Invalid year in '{trimmed}'"))?;
        let month: i32 = month_str
            .parse()
            .with_context(|| format!("Invalid month in '{trimmed}'"))?;
        Self::new(year, month)
    }

    /// Return the following calendar month, advancing the year after December.
    #[must_use]
    pub const fn next_month(self) -> Self {
        if self.month >= 12 {
            Self {
                year: self.year + 1,
                month: 1,
            }
        } else {
            Self {
                year: self.year,
                month: self.month + 1,
            }
        }
    }

    /// Format as `"YYYY-MM"`.
    #[must_use]
    pub fn format_ym(self) -> String {
        format!("{:04}-{:02}", self.year, self.month)
    }
}

impl fmt::Display for StatementMonth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:04}-{:02}", self.year, self.month)
    }
}

impl VisaItem {
    /// Construct a `VisaItem` with explicit fields.
    #[must_use]
    pub const fn new(date: Date, raw_name: String, name: String, sum_cents: i64, category: String) -> Self {
        Self {
            date,
            raw_name,
            name,
            sum_cents,
            category,
        }
    }

    /// Transaction amount converted to euros for numeric spreadsheet cells and ratios.
    #[must_use]
    pub fn sum_euros(&self) -> f64 {
        cents_to_euros(self.sum_cents)
    }

    /// Transaction amount formatted with a Finnish decimal comma (`"123,45"`).
    #[must_use]
    pub fn finnish_sum(&self) -> String {
        format_cents_finnish(self.sum_cents)
    }

    /// Transaction amount formatted with an ASCII decimal dot (`"123.45"`).
    #[must_use]
    pub fn dot_sum(&self) -> String {
        format_cents_dot(self.sum_cents)
    }

    /// Transaction date formatted as `"yyyy.mm.dd"`.
    #[must_use]
    pub fn finnish_date(&self) -> String {
        self.date.strftime("%Y.%m.%d").to_string()
    }

    /// Transaction date formatted as ISO 8601 `"yyyy-mm-dd"`.
    #[must_use]
    pub fn iso_date(&self) -> String {
        self.date.strftime("%Y-%m-%d").to_string()
    }

    /// Return whether this item represents a refund or credit (negative amount).
    #[must_use]
    pub const fn is_refund(&self) -> bool {
        self.sum_cents < 0
    }
}

impl fmt::Display for VisaItem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}   {:>7}€   {}",
            self.finnish_date(),
            self.finnish_sum(),
            self.name
        )
    }
}

impl PartialOrd for VisaItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for VisaItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.date
            .cmp(&other.date)
            .then_with(|| self.name.cmp(&other.name))
            .then_with(|| self.sum_cents.cmp(&other.sum_cents))
            .then_with(|| self.raw_name.cmp(&other.raw_name))
            .then_with(|| self.category.cmp(&other.category))
    }
}

impl Serialize for VisaItem {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("VisaItem", 3)?;
        state.serialize_field("Date", &self.finnish_date())?;
        state.serialize_field("Name", &self.name)?;
        state.serialize_field("Sum", &self.finnish_sum())?;
        state.end()
    }
}

impl DateFilter {
    /// Return whether no filter constraints are active.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.years.is_empty()
            && self.from.is_none()
            && self.to.is_none()
            && self.categories.is_empty()
            && self
                .merchant_query
                .as_deref()
                .is_none_or(|query| query.trim().is_empty())
    }

    /// Check whether a `(year, month)` pair passes the year and month range bounds.
    #[must_use]
    pub fn matches_year_month(&self, year: i32, month: i32) -> bool {
        if !self.years.is_empty() && !self.years.contains(&year) {
            return false;
        }
        let current = StatementMonth { year, month };
        if let Some(from_month) = self.from
            && current < from_month
        {
            return false;
        }
        if let Some(to_month) = self.to
            && current > to_month
        {
            return false;
        }
        true
    }

    /// Check whether `item` matches all active date, category, and merchant filters.
    #[must_use]
    pub fn matches_item(&self, item: &VisaItem) -> bool {
        let year = i32::from(item.date.year());
        let month = i32::from(item.date.month());
        if !self.matches_year_month(year, month) {
            return false;
        }
        if !self.categories.is_empty()
            && !self
                .categories
                .iter()
                .any(|category| category.eq_ignore_ascii_case(&item.category))
        {
            return false;
        }
        if let Some(query) = self.merchant_query.as_deref() {
            let trimmed = query.trim();
            if !trimmed.is_empty() {
                let needle = trimmed.to_uppercase();
                let matches_name = item.name.to_uppercase().contains(&needle);
                let matches_raw = item.raw_name.to_uppercase().contains(&needle);
                if !matches_name && !matches_raw {
                    return false;
                }
            }
        }
        true
    }
}

/// Convert integer cents to euros as an `f64` for display ratios and spreadsheet cells.
#[must_use]
pub fn cents_to_euros(cents: i64) -> f64 {
    cents as f64 / 100.0
}

/// Split `input` into `(prefix, trailing_amount)` using the unified signed currency amount grammar.
///
/// Matches optional leading sign (`-`, `−`, or `+`), space-grouped thousands
/// (ASCII space, NBSP, NNBSP, thin space, or figure space), and comma or dot decimal fractions.
/// Returns `None` if `input` does not end with a decimal currency amount.
#[must_use]
pub fn extract_trailing_signed_amount(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim();
    let captures = RE_TRAILING_SIGNED_AMOUNT.captures(trimmed)?;
    let sum = captures.name("sum")?.as_str().trim();
    let before = captures.name("before").map_or("", |group| group.as_str().trim());
    Some((before, sum))
}

/// Parse a Finnish currency string into exact signed integer cents without floating-point drift.
///
/// Accepts space-grouped thousands (ASCII space, no-break space, narrow no-break space, thin space, figure space),
/// leading sign (`-`, `−`, or `+`), integer amounts without decimals,
/// and comma or dot decimal separators. Fractional digits beyond cents are rounded half away from zero.
///
/// # Errors
/// Returns an error if the string is empty, contains invalid characters, or overflows `i64`.
pub fn parse_sum_cents(value: &str) -> Result<i64> {
    let cleaned: String = value
        .trim()
        .chars()
        .filter(|character| !is_thousands_group_space(*character))
        .collect();
    if cleaned.is_empty() {
        bail!("Failed to parse empty sum value");
    }

    let (negative, unsigned) = cleaned
        .strip_prefix('-')
        .or_else(|| cleaned.strip_prefix('−'))
        .map_or_else(
            || {
                cleaned
                    .strip_prefix('+')
                    .map_or((false, cleaned.as_str()), |rest| (false, rest))
            },
            |rest| (true, rest),
        );

    if unsigned.is_empty() {
        bail!("Failed to parse sum value: {value}");
    }

    let separator_count = unsigned
        .chars()
        .filter(|character| *character == ',' || *character == '.')
        .count();
    if separator_count > 1 {
        bail!("Multiple decimal separators in sum value: {value}");
    }

    let (whole_part, fractional_part) = unsigned
        .split_once(',')
        .or_else(|| unsigned.split_once('.'))
        .unwrap_or((unsigned, ""));

    if whole_part.is_empty() && fractional_part.is_empty() {
        bail!("Missing digits in sum value: {value}");
    }
    if !whole_part.bytes().all(|byte| byte.is_ascii_digit())
        || !fractional_part.bytes().all(|byte| byte.is_ascii_digit())
    {
        bail!("Failed to parse sum as currency cents: {value}");
    }

    let whole_euros: i64 = if whole_part.is_empty() {
        0
    } else {
        whole_part
            .parse()
            .with_context(|| format!("Integer euro overflow in sum value: {value}"))?
    };

    let fractional_bytes = fractional_part.as_bytes();
    let tenths = i64::from(fractional_bytes.first().map_or(0, |byte| byte - b'0'));
    let hundredths = i64::from(fractional_bytes.get(1).map_or(0, |byte| byte - b'0'));
    let round_up = i64::from(fractional_bytes.get(2).is_some_and(|byte| *byte >= b'5'));

    let fractional_cents = tenths * 10 + hundredths + round_up;
    let magnitude = whole_euros
        .checked_mul(100)
        .and_then(|euros_in_cents| euros_in_cents.checked_add(fractional_cents))
        .with_context(|| format!("Currency cent overflow in sum value: {value}"))?;

    if negative {
        magnitude
            .checked_neg()
            .with_context(|| format!("Currency cent negation overflow in sum value: {value}"))
    } else {
        Ok(magnitude)
    }
}

/// Format signed integer cents with a Finnish decimal comma (`"123,45"` or `"-0,05"`).
#[must_use]
pub fn format_cents_finnish(cents: i64) -> String {
    format_cents_with_separator(cents, ',')
}

/// Format signed integer cents with an ASCII decimal dot (`"123.45"` or `"-0.05"`).
#[must_use]
pub fn format_cents_dot(cents: i64) -> String {
    format_cents_with_separator(cents, '.')
}

/// Format signed integer cents with space-grouped thousands, decimal comma, and euro sign (`"1 234,56€"`).
#[must_use]
pub fn format_cents_grouped_euro(cents: i64) -> String {
    let negative = cents < 0;
    let abs_cents = cents.unsigned_abs();
    let whole = abs_cents / 100;
    let frac = abs_cents % 100;
    let whole_digits = whole.to_string();
    let grouped = group_thousands(&whole_digits);
    if negative {
        format!("-{grouped},{frac:02}€")
    } else {
        format!("{grouped},{frac:02}€")
    }
}

/// Format signed integer cents with the requested decimal separator.
fn format_cents_with_separator(cents: i64, separator: char) -> String {
    let negative = cents < 0;
    let abs_cents = cents.unsigned_abs();
    let whole = abs_cents / 100;
    let frac = abs_cents % 100;
    if negative {
        format!("-{whole}{separator}{frac:02}")
    } else {
        format!("{whole}{separator}{frac:02}")
    }
}

/// Return whether `character` is a supported thousands-grouping whitespace character.
const fn is_thousands_group_space(character: char) -> bool {
    matches!(character, ' ' | '\u{00a0}' | '\u{202f}' | '\u{2009}' | '\u{2007}')
}

/// Insert ASCII spaces between groups of three digits from the right.
fn group_thousands(digits: &str) -> String {
    let len = digits.len();
    if len <= 3 {
        return digits.to_owned();
    }
    let mut result = String::with_capacity(len + len / 3);
    for (index, character) in digits.chars().enumerate() {
        let remaining = len - index;
        if index > 0 && remaining.is_multiple_of(3) {
            result.push(' ');
        }
        result.push(character);
    }
    result
}

/// Serialize an optional `jiff::civil::Date` as an ISO 8601 `"YYYY-MM-DD"` string or `null`.
#[expect(
    clippy::ref_option,
    clippy::trivially_copy_pass_by_ref,
    reason = "serde serialize_with passes fields by reference"
)]
fn serialize_optional_date<S>(date: &Option<Date>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match date {
        Some(value) => serializer.serialize_str(&value.strftime("%Y-%m-%d").to_string()),
        None => serializer.serialize_none(),
    }
}

#[cfg(test)]
mod test_parse_sum_cents {
    use super::*;

    #[test]
    fn parses_standard_and_grouped_values_exactly() {
        assert_eq!(parse_sum_cents("123,45").unwrap(), 12_345);
        assert_eq!(parse_sum_cents("  678,90  ").unwrap(), 67_890);
        assert_eq!(parse_sum_cents("1 488,90").unwrap(), 148_890);
        assert_eq!(parse_sum_cents("1\u{00a0}234,50").unwrap(), 123_450);
        assert_eq!(parse_sum_cents("1\u{202f}234\u{202f}567,89").unwrap(), 123_456_789);
        assert_eq!(parse_sum_cents("0,01").unwrap(), 1);
        assert_eq!(parse_sum_cents("0").unwrap(), 0);
        assert_eq!(parse_sum_cents("1234").unwrap(), 123_400);
        assert_eq!(parse_sum_cents("12,5").unwrap(), 1_250);
        assert_eq!(parse_sum_cents("-123,45").unwrap(), -12_345);
        assert_eq!(parse_sum_cents("-0,05").unwrap(), -5);
        assert_eq!(parse_sum_cents("\u{2212}25,50").unwrap(), -2_550);
        assert_eq!(parse_sum_cents("\u{2212}1 234,56").unwrap(), -123_456);
        assert_eq!(parse_sum_cents("\u{2212}1\u{00a0}234,56").unwrap(), -123_456);
        assert_eq!(parse_sum_cents("\u{2212}1\u{202f}234,56").unwrap(), -123_456);
        assert_eq!(parse_sum_cents("\u{2212}1\u{2009}234.56").unwrap(), -123_456);
        assert_eq!(parse_sum_cents("\u{2212}1\u{2007}234,56").unwrap(), -123_456);
        assert_eq!(parse_sum_cents("+1 234,56").unwrap(), 123_456);
        assert_eq!(parse_sum_cents("1,234567").unwrap(), 123);
        assert_eq!(parse_sum_cents("1,235").unwrap(), 124);
    }

    #[test]
    fn extracts_trailing_signed_amounts_without_absorbing_sign_or_thousands_group() {
        assert_eq!(
            extract_trailing_signed_amount("Hyvitys MERCHANT \u{2212}25,50"),
            Some(("Hyvitys MERCHANT", "\u{2212}25,50"))
        );
        assert_eq!(
            extract_trailing_signed_amount("Hyvitys MERCHANT \u{2212}1 234,56"),
            Some(("Hyvitys MERCHANT", "\u{2212}1 234,56"))
        );
        for space in [' ', '\u{00a0}', '\u{202f}', '\u{2009}', '\u{2007}'] {
            let line = format!("KAIKKI TAPAHTUMAT YHTEENSÄ  \u{2212}1{space}234,56");
            let (before, amount) = extract_trailing_signed_amount(&line).expect("should match summary total");
            assert_eq!(before, "KAIKKI TAPAHTUMAT YHTEENSÄ");
            assert_eq!(parse_sum_cents(amount).unwrap(), -123_456);
        }
        assert_eq!(
            extract_trailing_signed_amount("Hyvitys STORE \u{2212}1 234.56"),
            Some(("Hyvitys STORE", "\u{2212}1 234.56"))
        );
        assert_eq!(
            extract_trailing_signed_amount("Osto STORE +1 234,56"),
            Some(("Osto STORE", "+1 234,56"))
        );
        // A single space after a sign stays with the amount.
        // A double-space or control separator keeps trailing merchant hyphens in the prefix.
        assert_eq!(
            extract_trailing_signed_amount("Hyvitys SHOP  - 10,00"),
            Some(("Hyvitys SHOP", "- 10,00"))
        );
        assert_eq!(
            extract_trailing_signed_amount("Osto ACME -  11,00"),
            Some(("Osto ACME -", "11,00"))
        );
        assert_eq!(
            extract_trailing_signed_amount("Osto ACME -\u{c} 11,0"),
            Some(("Osto ACME -", "11,0"))
        );
    }

    #[test]
    fn rejects_invalid_values() {
        assert!(parse_sum_cents("").is_err());
        assert!(parse_sum_cents("invalid").is_err());
        assert!(parse_sum_cents("NaN").is_err());
        assert!(parse_sum_cents("inf").is_err());
        assert!(parse_sum_cents("1,2,3").is_err());
        assert!(parse_sum_cents("-").is_err());
    }

    #[test]
    fn formats_cents_accurately() {
        assert_eq!(format_cents_finnish(12_345), "123,45");
        assert_eq!(format_cents_finnish(10_000), "100,00");
        assert_eq!(format_cents_finnish(-5), "-0,05");
        assert_eq!(format_cents_dot(12_345), "123.45");
        assert_eq!(format_cents_dot(-5), "-0.05");
        assert_eq!(format_cents_grouped_euro(123_456), "1 234,56€");
        assert_eq!(format_cents_grouped_euro(-123_456), "-1 234,56€");
        assert_eq!(format_cents_grouped_euro(50), "0,50€");
    }
}

#[cfg(test)]
mod test_visa_item {
    use super::*;

    fn make_item(year: i16, month: i8, day: i8, name: &str, sum_cents: i64) -> VisaItem {
        VisaItem::new(
            Date::new(year, month, day).expect("valid date"),
            name.to_string(),
            name.to_string(),
            sum_cents,
            UNCATEGORIZED.to_string(),
        )
    }

    #[test]
    fn finnish_sum_and_date_format_correctly() {
        let item = make_item(2024, 6, 15, "TEST", 12_345);
        assert_eq!(item.finnish_sum(), "123,45");
        assert_eq!(item.dot_sum(), "123.45");
        assert_eq!(item.finnish_date(), "2024.06.15");
        assert_eq!(item.iso_date(), "2024-06-15");
        assert!(!item.is_refund());

        let refund = make_item(2024, 6, 15, "REFUND", -500);
        assert!(refund.is_refund());
        assert_eq!(refund.finnish_sum(), "-5,00");
    }

    #[test]
    fn display_and_serialization_match_expected_format() {
        let item = make_item(2024, 1, 5, "STORE NAME", 9_999);
        let display = format!("{item}");
        assert!(display.contains("2024.01.05"));
        assert!(display.contains("STORE NAME"));
        assert!(display.contains("99,99"));

        let json = serde_json::to_string(&item).expect("should serialize");
        assert!(json.contains("\"Date\":\"2024.01.05\""));
        assert!(json.contains("\"Name\":\"STORE NAME\""));
        assert!(json.contains("\"Sum\":\"99,99\""));
    }

    #[test]
    fn ordering_and_equality_compare_date_name_and_sum() {
        let item1 = make_item(2024, 1, 1, "AAA", 1_000);
        let item2 = make_item(2024, 1, 1, "BBB", 2_000);
        let item3 = make_item(2024, 1, 2, "AAA", 3_000);
        let item4 = make_item(2024, 1, 1, "AAA", 2_000);

        assert!(item1 < item2);
        assert!(item1 < item3);
        assert!(item2 < item3);
        assert!(item1 < item4);
        assert_eq!(item1.partial_cmp(&item2), Some(item1.cmp(&item2)));
        assert_eq!(item1, item1.clone());
        assert_ne!(item1, item4);
    }
}

#[cfg(test)]
mod test_statement_month_and_filter {
    use super::*;

    #[test]
    fn parses_and_advances_statement_months() {
        let dec = StatementMonth::parse_year_month("2024-12").unwrap();
        assert_eq!(dec, StatementMonth { year: 2024, month: 12 });
        assert_eq!(dec.next_month(), StatementMonth { year: 2025, month: 1 });
        assert_eq!(dec.format_ym(), "2024-12");

        assert!(StatementMonth::parse_year_month("2024-13").is_err());
        assert!(StatementMonth::parse_year_month("2024-1").is_err());
        assert!(StatementMonth::parse_year_month("bad").is_err());
    }

    #[test]
    fn date_filter_matches_year_range_category_and_merchant() {
        let item = VisaItem::new(
            Date::constant(2024, 6, 15),
            "K-MARKET KAMPPI".to_string(),
            "K-MARKET".to_string(),
            2_550,
            "Groceries".to_string(),
        );
        let filter = DateFilter {
            years: vec![2024],
            from: Some(StatementMonth { year: 2024, month: 5 }),
            to: Some(StatementMonth { year: 2024, month: 7 }),
            categories: vec!["groceries".to_string()],
            merchant_query: Some("kamppi".to_string()),
        };
        assert!(!filter.is_empty());
        assert!(filter.matches_item(&item));

        let wrong_year = DateFilter {
            years: vec![2025],
            ..filter.clone()
        };
        assert!(!wrong_year.matches_item(&item));

        let wrong_category = DateFilter {
            categories: vec!["Travel".to_string()],
            ..filter
        };
        assert!(!wrong_category.matches_item(&item));
    }
}

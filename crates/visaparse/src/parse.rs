//! Finvoice XML statement discovery, transaction line parsing, and reconciliation checks.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, anyhow};
use jiff::civil::Date;
use regex::Regex;
use walkdir::WalkDir;

use crate::rules::ProcessingRules;
use crate::types::{
    DateFilter, MerchantTotal, ParsedStatement, ReconciliationWarning, StatementMetadata, StatementMonth, VisaItem,
    extract_trailing_signed_amount, parse_sum_cents,
};
use crate::xml::{StatementDateAnchor, read_xml_file};

static RE_SEPARATORS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\r\n\t]+").expect("Failed to create regex pattern for separators"));

static RE_WHITESPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s{2,}").expect("Failed to create regex pattern for whitespace"));

/// Result of deduplicating parsed statements by their BLAKE3 `content_hash`.
#[derive(Debug, Clone, Default)]
pub struct DeduplicatedStatements {
    /// Unique statements kept in first-seen order.
    pub statements: Vec<ParsedStatement>,
    /// Duplicate statement diagnostics for skipped files whose `content_hash` matched an earlier file.
    pub duplicate_warnings: Vec<ReconciliationWarning>,
}

/// Filtered transactions and the unique statements that contributed to them.
#[derive(Debug, Clone, Default)]
pub struct FilteredStatementData {
    /// Matching transactions sorted chronologically.
    pub items: Vec<VisaItem>,
    /// Metadata for every unique statement that contributed at least one matched item
    /// (or all statements when the filter is empty).
    ///
    /// Each statement retains its full unfiltered `parsed_total_cents` and `declared_total_cents`
    /// so reconciliation checks the full statement rather than a filtered subtotal.
    pub statements: Vec<StatementMetadata>,
}

/// Intermediate parsed transaction before its calendar year is resolved.
#[derive(Debug)]
struct RawParsedItem {
    day: i32,
    month: i32,
    raw_name: String,
    name: String,
    sum_cents: i64,
    category: String,
}

impl RawParsedItem {
    /// Convert this raw parsed item into a `VisaItem` with the resolved calendar year.
    fn into_visa_item(self, year: i32) -> Result<VisaItem> {
        let date_str = format!("{:02}.{:02}.{year}", self.day, self.month);
        let date = Date::strptime("%d.%m.%Y", &date_str).with_context(|| {
            format!(
                "Invalid date '{date_str}' for item: {} ({} cents)",
                self.name, self.sum_cents
            )
        })?;
        Ok(VisaItem::new(
            date,
            self.raw_name,
            self.name,
            self.sum_cents,
            self.category,
        ))
    }
}

/// Resolve the display root and sorted list of XML files from a single file or directory path.
///
/// # Errors
/// Returns an error if `input` is a non-XML file or its parent directory cannot be determined.
pub fn discover_xml_files(input: &Path) -> Result<(PathBuf, Vec<PathBuf>)> {
    if input.is_file() {
        if is_xml_path(input) {
            let parent = input.parent().context("Failed to get parent directory")?.to_path_buf();
            Ok((parent, vec![input.to_path_buf()]))
        } else {
            Err(anyhow!("Input path is not an XML file: {}", input.display()))
        }
    } else {
        Ok((input.to_path_buf(), get_xml_files(input)))
    }
}

/// Collect all `.xml` files recursively under `root`, sorted case-insensitively by path.
#[must_use]
pub fn get_xml_files<P: AsRef<Path>>(root: P) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| !cli_tools_common::should_skip_entry(entry))
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .map(walkdir::DirEntry::into_path)
        .filter(|path| is_xml_path(path))
        .collect();

    files.sort_by(|left, right| {
        let left_lower = left.to_string_lossy().to_lowercase();
        let right_lower = right.to_string_lossy().to_lowercase();
        left_lower.cmp(&right_lower)
    });
    files
}

/// Parse one Finvoice XML file into its metadata and sorted transactions.
///
/// # Errors
/// Returns an error if the XML file cannot be read, decoded, or parsed into valid items.
pub fn parse_statement_file(file: &Path, rules: &ProcessingRules) -> Result<ParsedStatement> {
    let extracted = read_xml_file(file)?;
    let items = extract_items_with_anchor(&extracted.rows, extracted.date_anchor, rules)?;
    let parsed_total_cents: i64 = items.iter().map(|item| item.sum_cents).sum();
    let metadata = StatementMetadata {
        source_path: file.to_path_buf(),
        content_hash: extracted.content_hash,
        file_size: extracted.file_size,
        modified_time: extracted.modified_time,
        modified_time_ns: extracted.modified_time_ns,
        invoice_number: extracted.invoice_number,
        period_start: extracted.period_start,
        period_end: extracted.period_end,
        statement_month: extracted.statement_month,
        declared_total_cents: extracted.declared_total_cents,
        parsed_total_cents,
        card_name: extracted.card_name,
    };
    Ok(ParsedStatement { metadata, items })
}

/// Parse multiple Finvoice XML files in order, returning one `ParsedStatement` per file.
///
/// # Errors
/// Returns an error if any file fails to parse.
pub fn parse_statement_files(files: &[PathBuf], rules: &ProcessingRules) -> Result<Vec<ParsedStatement>> {
    files.iter().map(|file| parse_statement_file(file, rules)).collect()
}

/// Deduplicate parsed statements by `content_hash`, preserving first-seen order and duplicate diagnostics.
///
/// Legitimate repeated transactions within a single statement remain intact.
/// Only duplicate statement files sharing an identical `content_hash` are skipped.
#[must_use]
pub fn deduplicate_statements(parsed: Vec<ParsedStatement>) -> DeduplicatedStatements {
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut unique = Vec::with_capacity(parsed.len());
    let mut duplicate_warnings = Vec::new();

    for statement in parsed {
        let hash = statement.metadata.content_hash.clone();
        let source_path = statement.metadata.source_path.to_string_lossy().into_owned();
        if let Some(existing_path) = seen.get(&hash) {
            duplicate_warnings.push(ReconciliationWarning::DuplicateStatement {
                source_path,
                existing_path: existing_path.clone(),
                content_hash: hash,
            });
        } else {
            seen.insert(hash, source_path);
            unique.push(statement);
        }
    }

    DeduplicatedStatements {
        statements: unique,
        duplicate_warnings,
    }
}

/// Filter deduplicated statements, selecting every unique statement
/// that contributed at least one matching transaction (or all statements when `filter` is empty).
#[must_use]
pub fn filter_statements(statements: &[ParsedStatement], filter: &DateFilter) -> FilteredStatementData {
    let unfiltered = filter.is_empty();
    let mut items = Vec::new();
    let mut contributing = Vec::new();

    for statement in statements {
        let before_len = items.len();
        items.extend(statement.items.iter().filter(|item| filter.matches_item(item)).cloned());
        if unfiltered || items.len() > before_len {
            contributing.push(statement.metadata.clone());
        }
    }

    items.sort_unstable();
    contributing.sort_by(|left, right| {
        (left.statement_month.year, left.statement_month.month, &left.source_path).cmp(&(
            right.statement_month.year,
            right.statement_month.month,
            &right.source_path,
        ))
    });

    FilteredStatementData {
        items,
        statements: contributing,
    }
}

/// Convert raw statement transaction lines into `VisaItem` records using the statement month and rules.
///
/// # Errors
/// Returns an error if any line has an invalid date or currency sum.
pub fn extract_items(rows: &[String], statement: StatementMonth, rules: &ProcessingRules) -> Result<Vec<VisaItem>> {
    extract_items_with_anchor(rows, StatementDateAnchor::Closing(statement), rules)
}

/// Inspect parsed statement metadata for total mismatches and missing statement months.
#[must_use]
pub fn check_reconciliation(statements: &[StatementMetadata]) -> Vec<ReconciliationWarning> {
    let mut warnings = Vec::new();
    let mut covered_months = BTreeSet::new();

    for statement in statements {
        covered_months.insert(statement.statement_month);
        if let Some(declared_cents) = statement.declared_total_cents
            && declared_cents != statement.parsed_total_cents
        {
            warnings.push(ReconciliationWarning::TotalMismatch {
                source_path: statement.source_path.display().to_string(),
                invoice_number: statement.invoice_number.clone(),
                declared_cents,
                parsed_cents: statement.parsed_total_cents,
                difference_cents: statement.parsed_total_cents - declared_cents,
            });
        }
    }

    if let (Some(&earliest), Some(&latest)) = (covered_months.first(), covered_months.last())
        && earliest < latest
    {
        let mut missing = Vec::new();
        let mut cursor = earliest.next_month();
        while cursor < latest {
            if !covered_months.contains(&cursor) {
                missing.push(cursor);
            }
            cursor = cursor.next_month();
        }
        if !missing.is_empty() {
            warnings.push(ReconciliationWarning::MissingMonths {
                from: earliest,
                to: latest,
                missing,
            });
        }
    }

    warnings
}

/// Aggregate signed integer-cent totals and counts for each unique merchant,
/// sorted descending by total sum with deterministic name tie-breaking.
#[must_use]
pub fn calculate_totals_for_each_name(items: &[VisaItem]) -> Vec<MerchantTotal> {
    let mut totals: HashMap<&str, (i64, usize)> = HashMap::new();
    for item in items {
        let entry = totals.entry(item.name.as_str()).or_insert((0, 0));
        entry.0 += item.sum_cents;
        entry.1 += 1;
    }
    let mut totals_vec: Vec<MerchantTotal> = totals
        .into_iter()
        .map(|(name, (sum_cents, count))| MerchantTotal {
            name: name.to_owned(),
            sum_cents,
            count,
        })
        .collect();
    totals_vec.sort_by(|left, right| {
        right
            .sum_cents
            .cmp(&left.sum_cents)
            .then_with(|| left.name.cmp(&right.name))
    });
    totals_vec
}

/// Yield items whose normalized name does not start with any configured non-DJ prefix.
pub fn dj_items<'a>(items: &'a [VisaItem], filter_prefixes: &'a [String]) -> impl Iterator<Item = &'a VisaItem> {
    items.iter().filter(|item| {
        !filter_prefixes
            .iter()
            .any(|prefix| item.name.starts_with(prefix.as_str()))
    })
}

/// Check whether `path` has an `.xml` extension, ignoring ASCII case.
fn is_xml_path(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| extension.eq_ignore_ascii_case("xml"))
}

/// Extract normalized [`VisaItem`] entries from specification rows using `anchor` for year assignment.
fn extract_items_with_anchor(
    rows: &[String],
    anchor: StatementDateAnchor,
    rules: &ProcessingRules,
) -> Result<Vec<VisaItem>> {
    let mut parsed_items: Vec<RawParsedItem> = Vec::with_capacity(rows.len());
    // The first row for each merchant holds its normalized name and category for the rest of this statement.
    let mut merchant_rows: HashMap<String, usize> = HashMap::new();
    for line in rows {
        let (date_text, raw_name, sum_text) = split_item_text_checked(line)?;
        let (day_text, month_text) = date_text
            .split_once('.')
            .with_context(|| format!("Failed to separate day and month: {date_text}"))?;
        let month: i32 = month_text.replace('.', "").parse()?;
        let day: i32 = day_text.parse()?;
        let first_row = merchant_rows.get(&raw_name).and_then(|&index| parsed_items.get(index));
        let (name, category) = first_row.map_or_else(
            || {
                let name = rules.normalization.normalize(&raw_name);
                let category = rules.categories.classify(&name);
                merchant_rows.insert(raw_name.clone(), parsed_items.len());
                (name, category)
            },
            |first| (first.name.clone(), first.category.clone()),
        );
        let sum_cents = parse_sum_cents(&sum_text).with_context(|| format!("Failed format sum: {sum_text}"))?;
        parsed_items.push(RawParsedItem {
            day,
            month,
            raw_name,
            name,
            sum_cents,
            category,
        });
    }

    let mut result: Vec<VisaItem> = Vec::with_capacity(parsed_items.len());
    for item in parsed_items {
        let item_year = match anchor {
            StatementDateAnchor::Closing(statement) => {
                if item.month > statement.month {
                    statement.year - 1
                } else {
                    statement.year
                }
            }
            StatementDateAnchor::PeriodStart(start) => {
                let month_delta = item.month - start.month;
                if month_delta > 6 {
                    start.year - 1
                } else if month_delta < -6 {
                    start.year + 1
                } else {
                    start.year
                }
            }
        };
        result.push(item.into_visa_item(item_year)?);
    }

    Ok(result)
}

/// Remove line breaks, tabs, and repeated spaces.
fn clean_whitespaces(text: &str) -> String {
    RE_WHITESPACE
        .replace_all(RE_SEPARATORS.replace_all(text, " ").as_ref(), " ")
        .to_string()
}

/// Separate the date, merchant text, and trailing amount, rejecting ambiguous single-space thousands fallbacks.
fn split_item_text_checked(input: &str) -> Result<(String, String, String)> {
    let mut parts = input.splitn(2, char::is_whitespace);
    let first_part = parts.next().unwrap_or("").trim();
    let remainder = parts.next().unwrap_or("");
    let (second_part, third_part) = split_from_last_whitespaces_checked(remainder)?;

    Ok((
        clean_whitespaces(first_part),
        clean_whitespaces(second_part),
        clean_whitespaces(third_part),
    ))
}

/// Separate the date, merchant text, and trailing amount before normalizing whitespace within each column.
#[cfg(test)]
fn split_item_text(input: &str) -> (String, String, String) {
    split_item_text_checked(input).expect("valid test item row")
}

/// Split into `(before, after)` by matching a trailing Finvoice decimal sum first,
/// then falling back to the last double space or an unambiguous single whitespace split.
fn split_from_last_whitespaces_checked(input: &str) -> Result<(&str, &str)> {
    let trimmed = input.trim();
    if let Some((before, sum)) = extract_trailing_signed_amount(trimmed) {
        return Ok((before, sum));
    }
    if let Some((before, after)) = trimmed.rsplit_once("  ") {
        Ok((before.trim(), after.trim()))
    } else if let Some((before, after)) = trimmed.rsplit_once(char::is_whitespace) {
        let before_trimmed = before.trim();
        let after_trimmed = after.trim();
        if looks_like_split_thousands_group(before_trimmed, after_trimmed) {
            anyhow::bail!("Ambiguous grouped currency amount in transaction row: {trimmed}");
        }
        Ok((before_trimmed, after_trimmed))
    } else {
        Ok(("", trimmed))
    }
}

/// Return whether splitting `before` and `after` at a single whitespace separates a signed
/// or 1-to-3-digit thousands group prefix from a 3-digit trailing group.
fn looks_like_split_thousands_group(before: &str, after: &str) -> bool {
    let after_digits = after.len() == 3 && after.bytes().all(|byte| byte.is_ascii_digit());
    if !after_digits {
        return false;
    }
    let Some(last_token) = before.split_whitespace().next_back() else {
        return false;
    };
    let unsigned = last_token.strip_prefix(['+', '-', '\u{2212}']).unwrap_or(last_token);
    (1..=3).contains(&unsigned.len()) && unsigned.bytes().all(|byte| byte.is_ascii_digit())
}

/// Split into `(before, after)` for fallback unit tests.
#[cfg(test)]
fn split_from_last_whitespaces(input: &str) -> (&str, &str) {
    split_from_last_whitespaces_checked(input).expect("unambiguous split")
}

#[cfg(test)]
mod test_item_parse {
    use super::*;

    #[test]
    fn splits_standard_and_space_grouped_thousand_sums() {
        let input = "25.05. Osto PAYPAL *THOMANN 35314369001                                 1 488,90";
        let (date, name, sum) = split_item_text(input);
        assert_eq!(date, "25.05.");
        assert_eq!(name, "Osto PAYPAL *THOMANN 35314369001");
        assert_eq!(sum, "1 488,90");

        let (date, name, sum) = split_item_text("25.05. Osto VERY LONG MERCHANT NAME HELSINKI 1 488,90");
        assert_eq!(date, "25.05.");
        assert_eq!(name, "Osto VERY LONG MERCHANT NAME HELSINKI");
        assert_eq!(sum, "1 488,90");

        let (_, refund_name, refund_sum) = split_item_text("25.05. Hyvitys MERCHANT HELSINKI -1 488,90");
        assert_eq!(refund_name, "Hyvitys MERCHANT HELSINKI");
        assert_eq!(refund_sum, "-1 488,90");

        let (_, large_name, large_sum) = split_item_text("25.05. Osto MERCHANT HELSINKI 1 234 567,89");
        assert_eq!(large_name, "Osto MERCHANT HELSINKI");
        assert_eq!(large_sum, "1 234 567,89");
    }

    #[test]
    fn clean_whitespaces_collapses_tabs_newlines_and_spaces() {
        assert_eq!(clean_whitespaces("hello\r\n\t   world"), "hello world");
        assert_eq!(clean_whitespaces("hello world"), "hello world");
        assert_eq!(clean_whitespaces(""), "");
    }

    #[test]
    fn split_from_last_whitespaces_handles_fallbacks() {
        assert_eq!(split_from_last_whitespaces("hello world  123"), ("hello world", "123"));
        assert_eq!(split_from_last_whitespaces("hello world"), ("hello", "world"));
        assert_eq!(split_from_last_whitespaces("one  two  three"), ("one  two", "three"));
        assert_eq!(split_from_last_whitespaces(""), ("", ""));
    }
}

#[cfg(test)]
mod test_extract_items_and_totals {
    use super::*;

    #[test]
    fn extracts_items_with_year_transition_and_categories() {
        let lines = vec![
            "15.12. Osto K-MARKET KAMPPI HELSINKI                                        25,50".to_string(),
            "28.12. Osto WOLT HELSINKI                                                   18,90".to_string(),
            "02.01. Osto SPOTIFY AB STOCKHOLM                                             9,99".to_string(),
        ];
        let rules = ProcessingRules::default();
        let items = extract_items(&lines, StatementMonth { year: 2025, month: 1 }, &rules).unwrap();

        assert_eq!(items.len(), 3);
        assert_eq!(items[0].date, Date::constant(2024, 12, 15));
        assert_eq!(items[0].name, "K-MARKET");
        assert_eq!(items[0].raw_name, "Osto K-MARKET KAMPPI HELSINKI");
        assert_eq!(items[0].sum_cents, 2_550);
        assert_eq!(items[0].category, "Groceries");

        assert_eq!(items[1].date, Date::constant(2024, 12, 28));
        assert_eq!(items[1].name, "WOLT");
        assert_eq!(items[1].category, "Dining & Delivery");

        assert_eq!(items[2].date, Date::constant(2025, 1, 2));
        assert_eq!(items[2].sum_cents, 999);
        assert_eq!(items[2].category, "Subscriptions & Digital");
    }

    #[test]
    fn repeated_merchants_match_individually_parsed_rows_under_each_ruleset() {
        let rows = [
            "28.12. Osto Åland Bageri  14,25",
            "02.01. Osto K-MARKET CITY  1,15",
            "03.01. Osto Åland Bageri  -2,50",
            "03.01. Osto Åland Bageri  -2,50",
            "04.01. Osto K-MARKET OTHER  8,00",
        ]
        .map(str::to_owned);
        let statement = StatementMonth { year: 2025, month: 1 };
        let custom = ProcessingRules {
            normalization: crate::NormalizationRules::with_extensions(&[], &[("Åland".into(), "Bakery".into())], &[]),
            ..ProcessingRules::default()
        };
        for rules in [ProcessingRules::default(), custom] {
            let expected: Vec<_> = rows
                .iter()
                .flat_map(|row| extract_items(std::slice::from_ref(row), statement, &rules).unwrap())
                .collect();
            assert_eq!(extract_items(&rows, statement, &rules).unwrap(), expected);
        }
    }

    #[test]
    fn exact_summation_avoids_f64_cent_drift() {
        let items: Vec<VisaItem> = (0..1000)
            .map(|index| {
                VisaItem::new(
                    Date::constant(2024, 1, 1),
                    "SHOP".to_string(),
                    "SHOP".to_string(),
                    if index % 2 == 0 { 10 } else { 20 },
                    "Other".to_string(),
                )
            })
            .collect();
        let totals = calculate_totals_for_each_name(&items);
        assert_eq!(totals.len(), 1);
        assert_eq!(totals[0].sum_cents, 15_000);
        assert_eq!(totals[0].count, 1000);
    }

    #[test]
    fn rejects_invalid_dates_and_sums() {
        let rules = ProcessingRules::default();
        assert!(
            extract_items(
                &["invalid date format  10,00".to_string()],
                StatementMonth { year: 2024, month: 12 },
                &rules
            )
            .is_err()
        );
        assert!(
            extract_items(
                &["05.02. Osto STORE  not_a_number".to_string()],
                StatementMonth { year: 2024, month: 12 },
                &rules
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod test_reconciliation_and_parsing {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    fn fixture_directory() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures")
    }

    #[test]
    fn parses_sample_and_year_transition_fixtures_without_total_mismatch() {
        let rules = ProcessingRules::default();
        let sample = parse_statement_file(&fixture_directory().join("visa_sample.xml"), &rules).unwrap();
        assert_eq!(sample.items.len(), 8);
        assert_eq!(sample.metadata.parsed_total_cents, 26_183);
        assert_eq!(sample.metadata.declared_total_cents, Some(26_183));
        assert_eq!(
            check_reconciliation(&[sample.metadata]),
            [] as [ReconciliationWarning; 0]
        );

        let transition = parse_statement_file(&fixture_directory().join("visa_year_transition.xml"), &rules).unwrap();
        assert_eq!(transition.items.len(), 6);
        assert_eq!(transition.metadata.parsed_total_cents, 22_384);
        assert_eq!(
            check_reconciliation(&[transition.metadata]),
            [] as [ReconciliationWarning; 0]
        );
    }

    #[test]
    fn reconciliation_flags_declared_vs_parsed_total_mismatch_and_missing_months() {
        let tree = TempTree::new();
        let mismatch_path = tree.file_with(
            "mismatch.xml",
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<Finvoice>\n",
                "  <InvoiceDetails>\n",
                "    <InvoiceNumber>INV-42</InvoiceNumber>\n",
                "    <InvoicingPeriodEndDate Format=\"CCYYMMDD\">20240229</InvoicingPeriodEndDate>\n",
                "    <InvoiceTotalVatIncludedAmount AmountCurrencyIdentifier=\"EUR\">100,00</InvoiceTotalVatIncludedAmount>\n",
                "  </InvoiceDetails>\n",
                "  <SpecificationDetails>\n",
                "    <SpecificationFreeText>05.02. Osto CAFE  25,50</SpecificationFreeText>\n",
                "  </SpecificationDetails>\n",
                "</Finvoice>\n",
            ),
        );
        let may_path = tree.file_with(
            "may.xml",
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<Finvoice>\n",
                "  <InvoiceDetails>\n",
                "    <InvoicingPeriodEndDate Format=\"CCYYMMDD\">20240531</InvoicingPeriodEndDate>\n",
                "    <InvoiceTotalVatIncludedAmount AmountCurrencyIdentifier=\"EUR\">10,00</InvoiceTotalVatIncludedAmount>\n",
                "  </InvoiceDetails>\n",
                "  <SpecificationDetails>\n",
                "    <SpecificationFreeText>10.05. Osto CAFE  10,00</SpecificationFreeText>\n",
                "  </SpecificationDetails>\n",
                "</Finvoice>\n",
            ),
        );

        let rules = ProcessingRules::default();
        let statements = parse_statement_files(&[mismatch_path, may_path], &rules).unwrap();
        let metadata: Vec<_> = statements.into_iter().map(|statement| statement.metadata).collect();
        let warnings = check_reconciliation(&metadata);

        assert!(warnings.iter().any(|warning| matches!(
            warning,
            ReconciliationWarning::TotalMismatch {
                declared_cents: 10_000,
                parsed_cents: 2_550,
                difference_cents: -7_450,
                ..
            }
        )));
        assert!(warnings.iter().any(|warning| matches!(
            warning,
            ReconciliationWarning::MissingMonths { missing, .. }
                if missing == &[
                    StatementMonth { year: 2024, month: 3 },
                    StatementMonth { year: 2024, month: 4 },
                ]
        )));
    }

    #[test]
    fn reads_multiline_latin9_and_narrow_no_break_spaces() {
        let tree = TempTree::new();
        let xml = r"<?xml version='1.0'
    encoding = 'ISO-8859-15'?>
<Finvoice>
  <StartDate Format = 'CCYYMMDD'>
    20240101
  </StartDate>
  <SpecificationFreeText type='purchase'>
    31.12. Osto Käfé &amp; <![CDATA[€uro]]><!-- merchant suffix --> &#xD6;y  1&#160;488,90
  </SpecificationFreeText>
</Finvoice>";
        let (bytes, _, had_errors) = encoding_rs::ISO_8859_15.encode(xml);
        assert!(!had_errors);
        let path = tree.file_with("statements/latin9.xml", bytes);

        let statement = parse_statement_file(&path, &ProcessingRules::default()).unwrap();
        assert_eq!(statement.items.len(), 1);
        assert_eq!(statement.items[0].date, Date::constant(2023, 12, 31));
        assert_eq!(statement.items[0].name, "KÄFÉ & €URO ÖY");
        assert_eq!(statement.items[0].sum_cents, 148_890);

        let nnbsp_path = tree.file_with(
            "nnbsp.xml",
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<Finvoice>\n",
                "  <InvoiceDetails><InvoiceDate Format=\"CCYYMMDD\">20260301</InvoiceDate></InvoiceDetails>\n",
                "  <SpecificationDetails>\n",
                "    <SpecificationFreeText>05.02. Osto CAFE  1&#x202F;234,56</SpecificationFreeText>\n",
                "    <SpecificationFreeText>06.02. Hyvitys REFUND  -1&#x202F;234&#x202F;567,89</SpecificationFreeText>\n",
                "  </SpecificationDetails>\n",
                "</Finvoice>\n",
            ),
        );
        let nnbsp_stmt = parse_statement_file(&nnbsp_path, &ProcessingRules::default()).unwrap();
        assert_eq!(nnbsp_stmt.items[0].sum_cents, 123_456);
        assert_eq!(nnbsp_stmt.items[1].sum_cents, -123_456_789);
    }

    #[test]
    fn discovers_xml_files_and_rejects_non_xml_file() {
        let (root, files) = discover_xml_files(&fixture_directory()).unwrap();
        assert_eq!(root, fixture_directory());
        assert!(files.len() >= 2);

        let single = fixture_directory().join("visa_sample.xml");
        let (single_root, single_files) = discover_xml_files(&single).unwrap();
        assert_eq!(single_root, fixture_directory());
        assert_eq!(single_files.len(), 1);

        let non_xml = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert!(discover_xml_files(&non_xml).is_err());
    }

    #[test]
    fn dj_items_filters_matching_prefixes_only_at_start() {
        let items = [
            VisaItem::new(
                Date::constant(2024, 3, 1),
                "WOLT HELSINKI".to_string(),
                "WOLT HELSINKI".to_string(),
                1_000,
                "Dining & Delivery".to_string(),
            ),
            VisaItem::new(
                Date::constant(2024, 3, 2),
                "BEATPORT".to_string(),
                "BEATPORT".to_string(),
                2_000,
                "Music & DJ".to_string(),
            ),
            VisaItem::new(
                Date::constant(2024, 3, 3),
                "PAYPAL WOLT".to_string(),
                "PAYPAL WOLT".to_string(),
                1_500,
                "Other".to_string(),
            ),
        ];
        let prefixes = vec!["WOLT".to_string()];
        let names: Vec<&str> = dj_items(&items, &prefixes).map(|item| item.name.as_str()).collect();
        assert_eq!(names, vec!["BEATPORT", "PAYPAL WOLT"]);
    }

    #[test]
    fn deduplicates_identical_statement_files_while_preserving_repeated_items_within_one_statement() {
        let tree = TempTree::new();
        let sample_bytes = std::fs::read(fixture_directory().join("visa_sample.xml")).unwrap();
        let copy_one = tree.file_with("a/sample.xml", &sample_bytes);
        let copy_two = tree.file_with("b/sample_copy.xml", &sample_bytes);

        let repeated_within_one = tree.file_with(
            "c/repeated_rows.xml",
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<Finvoice>\n",
                "  <InvoiceDetails>\n",
                "    <InvoicingPeriodEndDate Format=\"CCYYMMDD\">20240331</InvoicingPeriodEndDate>\n",
                "    <InvoiceTotalVatIncludedAmount AmountCurrencyIdentifier=\"EUR\">10,00</InvoiceTotalVatIncludedAmount>\n",
                "  </InvoiceDetails>\n",
                "  <SpecificationDetails>\n",
                "    <SpecificationFreeText>05.03. Osto COFFEE SHOP  5,00</SpecificationFreeText>\n",
                "    <SpecificationFreeText>05.03. Osto COFFEE SHOP  5,00</SpecificationFreeText>\n",
                "  </SpecificationDetails>\n",
                "</Finvoice>\n",
            ),
        );

        let rules = ProcessingRules::default();
        let parsed = parse_statement_files(&[copy_one, copy_two, repeated_within_one], &rules).unwrap();
        let dedup = deduplicate_statements(parsed);

        assert_eq!(dedup.statements.len(), 2);
        assert_eq!(dedup.duplicate_warnings.len(), 1);
        assert!(matches!(
            dedup.duplicate_warnings[0],
            ReconciliationWarning::DuplicateStatement { .. }
        ));
        assert_eq!(dedup.statements[0].items.len(), 8);
        assert_eq!(dedup.statements[0].metadata.parsed_total_cents, 26_183);
        // Legitimate duplicate rows within one statement are both preserved.
        assert_eq!(dedup.statements[1].items.len(), 2);
        assert_eq!(dedup.statements[1].metadata.parsed_total_cents, 1_000);
    }

    #[test]
    fn parses_unicode_minus_grouped_rows_and_reconciles_negative_summary_totals() {
        let tree = TempTree::new();
        let rules = ProcessingRules::default();

        for (label, space) in [
            ("ascii", " "),
            ("nbsp", "\u{00a0}"),
            ("nnbsp", "\u{202f}"),
            ("thin", "\u{2009}"),
            ("figure", "\u{2007}"),
        ] {
            let xml = format!(
                concat!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                    "<Finvoice>\n",
                    "  <InvoiceDetails>\n",
                    "    <InvoicingPeriodEndDate Format=\"CCYYMMDD\">20240229</InvoicingPeriodEndDate>\n",
                    "  </InvoiceDetails>\n",
                    "  <SpecificationDetails>\n",
                    "    <SpecificationFreeText>05.02. Hyvitys FINNAIR REFUND  \u{2212}25,50</SpecificationFreeText>\n",
                    "    <SpecificationFreeText>06.02. Hyvitys HOTEL REFUND \u{2212}1{space}234,56</SpecificationFreeText>\n",
                    "    <SpecificationFreeText>07.02. Hyvitys DOT REFUND \u{2212}1{space}000.00</SpecificationFreeText>\n",
                    "    <SpecificationFreeText>KAIKKI TAPAHTUMAT YHTEENSÄ  \u{2212}2{space}260,06</SpecificationFreeText>\n",
                    "  </SpecificationDetails>\n",
                    "</Finvoice>\n",
                ),
                space = space,
            );
            let path = tree.file_with(&format!("refunds_{label}.xml"), xml);
            let statement = parse_statement_file(&path, &rules).unwrap();

            assert_eq!(statement.items.len(), 3, "variant {label}");
            assert_eq!(statement.items[0].raw_name, "Hyvitys FINNAIR REFUND", "variant {label}");
            assert_eq!(statement.items[0].name, "FINNAIR", "variant {label}");
            assert_eq!(statement.items[0].sum_cents, -2_550, "variant {label}");
            assert_eq!(statement.items[1].raw_name, "Hyvitys HOTEL REFUND", "variant {label}");
            assert_eq!(statement.items[1].name, "HYVITYS HOTEL REFUND", "variant {label}");
            assert_eq!(statement.items[1].sum_cents, -123_456, "variant {label}");
            assert_eq!(statement.items[2].raw_name, "Hyvitys DOT REFUND", "variant {label}");
            assert_eq!(statement.items[2].name, "HYVITYS DOT REFUND", "variant {label}");
            assert_eq!(statement.items[2].sum_cents, -100_000, "variant {label}");

            assert_eq!(statement.metadata.parsed_total_cents, -226_006, "variant {label}");
            assert_eq!(
                statement.metadata.declared_total_cents,
                Some(-226_006),
                "variant {label}"
            );
            assert_eq!(
                check_reconciliation(&[statement.metadata]),
                Vec::new(),
                "variant {label}"
            );

            // Persisting to redb keeps the exact negative amounts.
            let mut db = crate::database::VisaDatabase::open_in_memory().unwrap();
            db.sync_files(&[path], &rules, false).unwrap();
            let stored = db.query_items(&crate::types::DateFilter::default(), &rules).unwrap();
            assert_eq!(stored.iter().map(|item| item.sum_cents).sum::<i64>(), -226_006);
        }
    }

    #[test]
    fn parses_multiline_grouped_refunds_and_rejects_ambiguous_grouping() {
        let tree = TempTree::new();
        let rules = ProcessingRules::default();
        let xml = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<Finvoice>\n",
            "  <InvoiceDetails>\n",
            "    <InvoicingPeriodEndDate Format=\"CCYYMMDD\">20240229</InvoicingPeriodEndDate>\n",
            "  </InvoiceDetails>\n",
            "  <SpecificationDetails>\n",
            "    <SpecificationFreeText>05.02. Hyvitys SHOP\nHELSINKI -1 234,56</SpecificationFreeText>\n",
            "    <SpecificationFreeText>06.02. Hyvitys NORDIC\nTURKU \u{2212}2\u{202f}000,00</SpecificationFreeText>\n",
            "    <SpecificationFreeText>07.02. Osto CAFE\nESPOO 45,00</SpecificationFreeText>\n",
            "    <SpecificationFreeText>08.02. Osto INTEGER 120</SpecificationFreeText>\n",
            "    <SpecificationFreeText>KAIKKI TAPAHTUMAT YHTEENSÄ\n-3 069,56</SpecificationFreeText>\n",
            "  </SpecificationDetails>\n",
            "</Finvoice>\n",
        );
        let xml_path = tree.file_with("multiline.xml", xml);
        let statement = parse_statement_file(&xml_path, &rules).unwrap();

        assert_eq!(statement.items.len(), 4);
        assert_eq!(statement.items[0].raw_name, "Hyvitys SHOP HELSINKI");
        assert_eq!(statement.items[0].sum_cents, -123_456);
        assert_eq!(statement.items[1].raw_name, "Hyvitys NORDIC TURKU");
        assert_eq!(statement.items[1].sum_cents, -200_000);
        assert_eq!(statement.items[2].raw_name, "Osto CAFE ESPOO");
        assert_eq!(statement.items[2].sum_cents, 4_500);
        assert_eq!(statement.items[3].raw_name, "Osto INTEGER");
        assert_eq!(statement.items[3].sum_cents, 12_000);
        assert_eq!(statement.metadata.declared_total_cents, Some(-306_956));
        assert_eq!(statement.metadata.parsed_total_cents, -306_956);

        // Verify persistence and CSV export keep exact signed amounts.
        let mut db = crate::database::VisaDatabase::open_in_memory().unwrap();
        db.sync_files(std::slice::from_ref(&xml_path), &rules, false).unwrap();
        let stored = db.query_items(&crate::types::DateFilter::default(), &rules).unwrap();
        assert_eq!(stored[0].sum_cents, -123_456);

        let csv_path = tree.join("export.csv");
        crate::export::write_to_csv(&stored, &csv_path).unwrap();
        let csv = std::fs::read_to_string(&csv_path).unwrap();
        assert!(csv.contains("-1234,56") || csv.contains("-1234.56"), "{csv}");

        // Forced reparse recovers cached records from the original XML file.
        let summary = db.sync_files(&[xml_path], &rules, true).unwrap();
        assert_eq!(summary.updated, 1);

        // Ambiguous single-space thousands grouping without a decimal fraction must fail instead of dropping the sign.
        let ambiguous = extract_items(
            &["05.02. Hyvitys SHOP -1 234".to_string()],
            StatementMonth { year: 2024, month: 2 },
            &rules,
        );
        assert!(
            ambiguous.is_err(),
            "ambiguous grouped integer fallback must be rejected"
        );
    }

    #[test]
    fn separated_sign_belongs_to_amount_and_reconciles_with_db_and_stats() {
        let tree = TempTree::new();
        let rules = ProcessingRules::default();
        let xml = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<Finvoice>\n",
            "  <InvoiceDetails>\n",
            "    <InvoicingPeriodEndDate Format=\"CCYYMMDD\">20240531</InvoicingPeriodEndDate>\n",
            "  </InvoiceDetails>\n",
            "  <SpecificationDetails>\n",
            "    <SpecificationFreeText>05.05. Hyvitys SHOP  - 10,00</SpecificationFreeText>\n",
            "    <SpecificationFreeText>06.05. Hyvitys NORDIC  \u{2212} 1 234,50</SpecificationFreeText>\n",
            "    <SpecificationFreeText>07.05. Osto ACME - FINLAND  25,00</SpecificationFreeText>\n",
            "    <SpecificationFreeText>08.05. Osto K-MARKET  15,00</SpecificationFreeText>\n",
            "    <SpecificationFreeText>KAIKKI TAPAHTUMAT YHTEENSÄ  - 1 204,50</SpecificationFreeText>\n",
            "  </SpecificationDetails>\n",
            "</Finvoice>\n",
        );
        let xml_path = tree.file_with("separated_sign.xml", xml);
        let statement = parse_statement_file(&xml_path, &rules).unwrap();

        assert_eq!(statement.items.len(), 4);
        assert_eq!(statement.items[0].sum_cents, -1_000);
        assert_eq!(statement.items[0].raw_name, "Hyvitys SHOP");
        assert_eq!(statement.items[0].name, "HYVITYS SHOP");
        assert_eq!(statement.items[1].sum_cents, -123_450);
        assert_eq!(statement.items[1].raw_name, "Hyvitys NORDIC");
        assert_eq!(statement.items[1].name, "HYVITYS NORDIC");
        assert_eq!(statement.items[2].sum_cents, 2_500);
        assert_eq!(statement.items[2].raw_name, "Osto ACME - FINLAND");
        assert_eq!(statement.items[3].sum_cents, 1_500);
        assert_eq!(statement.items[3].raw_name, "Osto K-MARKET");
        assert_eq!(statement.metadata.declared_total_cents, Some(-120_450));
        assert_eq!(statement.metadata.parsed_total_cents, -120_450);

        let raw_stats =
            crate::stats::compute_statistics(&statement.items, std::slice::from_ref(&statement.metadata), &rules, &[]);
        assert_eq!(raw_stats.summary.refund_count, 2);
        assert_eq!(raw_stats.summary.purchase_count, 2);
        assert_eq!(raw_stats.reconciliation.warnings, Vec::new());

        // Import/query parity in redb.
        let mut db = crate::database::VisaDatabase::open_in_memory().unwrap();
        db.sync_files(&[xml_path], &rules, false).unwrap();
        let queried = db.query_filtered(&crate::types::DateFilter::default(), &rules).unwrap();
        let db_stats = crate::stats::compute_statistics(&queried.items, &queried.statements, &rules, &[]);
        assert_eq!(db_stats.summary.refund_count, raw_stats.summary.refund_count);
        assert_eq!(db_stats.summary.net_total_cents, raw_stats.summary.net_total_cents);
        assert_eq!(db_stats.reconciliation.warnings, Vec::new());
    }

    #[test]
    fn derives_historical_years_from_period_bounds_and_refreshes_on_reparse() {
        let tree = TempTree::new();
        let rules = ProcessingRules::default();

        // 1. Only InvoicingPeriodStartDate in 2023: 12.01. must resolve to 2023-01-12, not the current year.
        let start_only_xml = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<Finvoice>\n",
            "  <InvoiceDetails>\n",
            "    <InvoicingPeriodStartDate Format=\"CCYYMMDD\">20230101</InvoicingPeriodStartDate>\n",
            "  </InvoiceDetails>\n",
            "  <SpecificationDetails>\n",
            "    <SpecificationFreeText>12.01. Osto BAKERY  10,00</SpecificationFreeText>\n",
            "  </SpecificationDetails>\n",
            "</Finvoice>\n",
        );
        let start_only_path = tree.file_with("start_only.xml", start_only_xml);
        let start_only = parse_statement_file(&start_only_path, &rules).unwrap();
        assert_eq!(
            start_only.metadata.statement_month,
            StatementMonth { year: 2023, month: 1 }
        );
        assert_eq!(start_only.items[0].date, jiff::civil::date(2023, 1, 12));

        // 2. EndDate-only statement resolves to that end date's year and month.
        let end_only_xml = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<Finvoice>\n",
            "  <InvoiceDetails>\n",
            "    <EndDate Format=\"CCYYMMDD\">20220331</EndDate>\n",
            "  </InvoiceDetails>\n",
            "  <SpecificationDetails>\n",
            "    <SpecificationFreeText>15.03. Osto CAFE  8,50</SpecificationFreeText>\n",
            "  </SpecificationDetails>\n",
            "</Finvoice>\n",
        );
        let end_only_path = tree.file_with("end_only.xml", end_only_xml);
        let end_only = parse_statement_file(&end_only_path, &rules).unwrap();
        assert_eq!(
            end_only.metadata.statement_month,
            StatementMonth { year: 2022, month: 3 }
        );
        assert_eq!(end_only.items[0].date, jiff::civil::date(2022, 3, 15));

        // 3. Explicit InvoiceDate takes precedence over InvoicingPeriodStartDate when no period end date exists.
        let invoice_precedence_xml = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<Finvoice>\n",
            "  <InvoiceDetails>\n",
            "    <InvoicingPeriodStartDate Format=\"CCYYMMDD\">20231215</InvoicingPeriodStartDate>\n",
            "    <InvoiceDate Format=\"CCYYMMDD\">20240115</InvoiceDate>\n",
            "  </InvoiceDetails>\n",
            "  <SpecificationDetails>\n",
            "    <SpecificationFreeText>20.12. Osto WINTER  20,00</SpecificationFreeText>\n",
            "    <SpecificationFreeText>05.01. Osto NEWYEAR  30,00</SpecificationFreeText>\n",
            "  </SpecificationDetails>\n",
            "</Finvoice>\n",
        );
        let invoice_prec_path = tree.file_with("invoice_prec.xml", invoice_precedence_xml);
        let invoice_prec = parse_statement_file(&invoice_prec_path, &rules).unwrap();
        assert_eq!(
            invoice_prec.metadata.statement_month,
            StatementMonth { year: 2024, month: 1 }
        );
        assert_eq!(invoice_prec.items[0].date, jiff::civil::date(2023, 12, 20));
        assert_eq!(invoice_prec.items[1].date, jiff::civil::date(2024, 1, 5));

        // 4. Start-only December-January statement assigns January rows to the following year.
        let start_only_dec_xml = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<Finvoice>\n",
            "  <InvoiceDetails>\n",
            "    <InvoicingPeriodStartDate Format=\"CCYYMMDD\">20231215</InvoicingPeriodStartDate>\n",
            "  </InvoiceDetails>\n",
            "  <SpecificationDetails>\n",
            "    <SpecificationFreeText>20.12. Osto DECEMBER  11,00</SpecificationFreeText>\n",
            "    <SpecificationFreeText>05.01. Osto JANUARY  12,00</SpecificationFreeText>\n",
            "  </SpecificationDetails>\n",
            "</Finvoice>\n",
        );
        let start_only_dec_path = tree.file_with("start_only_dec.xml", start_only_dec_xml);
        let start_only_dec = parse_statement_file(&start_only_dec_path, &rules).unwrap();
        assert_eq!(start_only_dec.items[0].date, jiff::civil::date(2023, 12, 20));
        assert_eq!(start_only_dec.items[1].date, jiff::civil::date(2024, 1, 5));

        // 5. Reparse updates available XML while preserving deduplication and untouched historical rows.
        let copy_path = tree.file_with("start_only_copy.xml", start_only_xml);
        let mut db = crate::database::VisaDatabase::open_in_memory().unwrap();
        let initial = db
            .sync_files(&[start_only_path.clone(), end_only_path], &rules, false)
            .unwrap();
        assert_eq!(initial.added, 2);
        let refreshed = db.sync_files(&[start_only_path, copy_path], &rules, true).unwrap();
        assert_eq!(refreshed.updated, 1);
        assert_eq!(refreshed.duplicates, 1);
        let all_stored = db.query_items(&crate::types::DateFilter::default(), &rules).unwrap();
        assert_eq!(all_stored.len(), 2);
        assert!(
            all_stored
                .iter()
                .any(|item| item.date == jiff::civil::date(2022, 3, 15))
        );
        assert!(
            all_stored
                .iter()
                .any(|item| item.date == jiff::civil::date(2023, 1, 12))
        );
    }
}

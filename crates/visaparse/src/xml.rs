//! Finvoice XML decoding and extraction of statement metadata and transaction text.

use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use encoding_rs::Encoding;
use jiff::ZonedDateTime;
use jiff::civil::Date;
use regex::Regex as StrRegex;
use regex::bytes::Regex;
use roxmltree::{Document, Node, ParsingOptions};

use crate::types::{StatementMonth, extract_trailing_signed_amount, parse_sum_cents};

static RE_XML_ENCODING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^<\?xml[ \t\r\n]+[^?]*[ \t\r\n]encoding[ \t\r\n]*=[ \t\r\n]*["']([A-Za-z0-9._-]+)["']"#)
        .expect("valid XML encoding declaration pattern")
});

static RE_ITEM_DATE: LazyLock<StrRegex> =
    LazyLock::new(|| StrRegex::new(r"^[0-9]{2}\.[0-9]{2}\.").expect("Failed to create regex pattern for item date"));

/// Raw decoded content extracted from one Finvoice XML statement file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedStatementXml {
    /// Raw transaction lines extracted from `<SpecificationFreeText>`.
    pub rows: Vec<String>,
    /// Resolved statement year and month for assigning transaction years.
    pub statement_month: StatementMonth,
    /// Anchor distinguishing a closing date from a start-only period boundary when resolving item years.
    pub(crate) date_anchor: StatementDateAnchor,
    /// Hex-encoded BLAKE3 digest of the raw XML file bytes.
    pub content_hash: String,
    /// File size in bytes.
    pub file_size: u64,
    /// File modification timestamp in whole seconds since the Unix epoch, if available.
    pub modified_time: Option<i64>,
    /// Subsecond nanoseconds of the modification timestamp.
    pub modified_time_ns: i64,
    /// Invoice number from `<InvoiceNumber>`, if present.
    pub invoice_number: Option<String>,
    /// Start date of the invoicing period, if present.
    pub period_start: Option<Date>,
    /// End date of the invoicing period, if present.
    pub period_end: Option<Date>,
    /// Declared transaction total in integer cents, if present in the statement.
    pub declared_total_cents: Option<i64>,
    /// Card product name from `<ArticleName>`, if present.
    pub card_name: Option<String>,
}

/// How transaction month-to-year transitions are anchored for one statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatementDateAnchor {
    /// Period end or invoice date: months after this month belong to the previous calendar year.
    Closing(StatementMonth),
    /// Start-only period date: months before this month belong to the following calendar year.
    PeriodStart(StatementMonth),
}

impl StatementDateAnchor {
    /// Return the resolved statement year and month carried by this anchor.
    pub(crate) const fn statement_month(self) -> StatementMonth {
        match self {
            Self::Closing(month) | Self::PeriodStart(month) => month,
        }
    }
}

/// Read transaction lines and statement metadata from a Finvoice XML file.
///
/// The invoicing period end takes precedence over the invoice date and start date,
/// with December of the current year as a fallback.
///
/// # Errors
/// Returns an error if the file cannot be read, decoded, or parsed as XML.
pub fn read_xml_file(file: &Path) -> Result<ExtractedStatementXml> {
    let bytes = std::fs::read(file).with_context(|| format!("Failed to read XML file: {}", file.display()))?;
    let file_size = bytes.len() as u64;
    let content_hash = blake3::hash(&bytes).to_hex().to_string();
    let (modified_time, modified_time_ns) = file_modified_timestamp(file);

    let xml = decode_xml(&bytes).with_context(|| format!("Failed to decode XML file: {}", file.display()))?;
    // Accept Finvoice DTD declarations without resolving any external entities.
    let document = Document::parse_with_options(
        &xml,
        ParsingOptions {
            allow_dtd: true,
            ..ParsingOptions::default()
        },
    )
    .with_context(|| format!("Failed to parse XML file: {}", file.display()))?;

    let mut rows = Vec::new();
    let mut start_date = None;
    let mut end_date = None;
    let mut period_start_date = None;
    let mut period_end_date = None;
    let mut invoice_date = None;
    let mut invoice_number = None;
    let mut card_name = None;
    let mut invoice_total_cents = None;
    let mut spec_transactions_total_cents = None;
    let mut spec_all_transactions_total_cents = None;

    for element in document.descendants().filter(Node::is_element) {
        match element.tag_name().name() {
            "StartDate" => start_date = parse_finvoice_date(element).or(start_date),
            "EndDate" => end_date = parse_finvoice_date(element).or(end_date),
            "InvoicingPeriodStartDate" => period_start_date = parse_finvoice_date(element).or(period_start_date),
            "InvoicingPeriodEndDate" => period_end_date = parse_finvoice_date(element).or(period_end_date),
            "InvoiceDate" => invoice_date = parse_finvoice_date(element).or(invoice_date),
            "InvoiceNumber" => {
                let text = element_text(element);
                let trimmed = text.trim();
                if !trimmed.is_empty() && invoice_number.is_none() {
                    invoice_number = Some(trimmed.to_owned());
                }
            }
            "ArticleName" => {
                let text = element_text(element);
                let trimmed = text.trim();
                if !trimmed.is_empty() && card_name.is_none() {
                    card_name = Some(trimmed.to_owned());
                }
            }
            "InvoiceTotalVatIncludedAmount" => {
                let text = element_text(element);
                if let Ok(cents) = parse_sum_cents(text.trim()) {
                    invoice_total_cents = Some(cents);
                }
            }
            "SpecificationFreeText" => {
                let text = element_text(element);
                let row = text.trim();
                if RE_ITEM_DATE.is_match(row) {
                    rows.push(row.to_owned());
                } else {
                    let upper = row.to_uppercase();
                    if upper.starts_with("KAIKKI TAPAHTUMAT YHTEENS") {
                        spec_all_transactions_total_cents =
                            extract_trailing_total_cents(row).or(spec_all_transactions_total_cents);
                    } else if upper.starts_with("TAPAHTUMAT YHTEENS")
                        || upper.starts_with("LASKUTUSKAUDEN TAPAHTUMAT YHTEENS")
                    {
                        spec_transactions_total_cents =
                            extract_trailing_total_cents(row).or(spec_transactions_total_cents);
                    }
                }
            }
            _ => {}
        }
    }

    let resolved_period_start = period_start_date.or(start_date);
    let resolved_period_end = period_end_date.or(end_date);
    let date_anchor = resolve_date_anchor(resolved_period_end, invoice_date, resolved_period_start);
    let statement_month = date_anchor.statement_month();
    let declared_total_cents = spec_all_transactions_total_cents
        .or(spec_transactions_total_cents)
        .or(invoice_total_cents);

    Ok(ExtractedStatementXml {
        rows,
        statement_month,
        date_anchor,
        content_hash,
        file_size,
        modified_time,
        modified_time_ns,
        invoice_number,
        period_start: resolved_period_start,
        period_end: resolved_period_end,
        declared_total_cents,
        card_name,
    })
}

/// Decode XML bytes using their BOM or XML encoding declaration, falling back to UTF-8 then ISO-8859-15.
fn decode_xml(bytes: &[u8]) -> Result<Cow<'_, str>> {
    let (encoding, content) = if let Some((encoding, mark_len)) = Encoding::for_bom(bytes) {
        (encoding, bytes.get(mark_len..).context("Invalid XML byte order mark")?)
    } else if bytes.starts_with(b"<\0?\0") {
        (encoding_rs::UTF_16LE, bytes)
    } else if bytes.starts_with(b"\0<\0?") {
        (encoding_rs::UTF_16BE, bytes)
    } else if let Some(label) = RE_XML_ENCODING.captures(bytes).and_then(|captures| captures.get(1)) {
        let encoding = Encoding::for_label_no_replacement(label.as_bytes()).with_context(|| {
            format!(
                "Unsupported XML encoding: {}",
                String::from_utf8_lossy(label.as_bytes())
            )
        })?;
        (encoding, bytes)
    } else if let Ok(text) = std::str::from_utf8(bytes) {
        return Ok(Cow::Borrowed(text));
    } else {
        (encoding_rs::ISO_8859_15, bytes)
    };
    encoding
        .decode_without_bom_handling_and_without_replacement(content)
        .with_context(|| format!("Invalid {} text", encoding.name()))
}

/// Collect decoded text and CDATA without collapsing column separator padding.
fn element_text(element: Node<'_, '_>) -> String {
    element
        .children()
        .filter(Node::is_text)
        .filter_map(|child| child.text())
        .collect()
}

/// Parse a `CCYYMMDD` Finvoice date element into a calendar `Date`.
fn parse_finvoice_date(element: Node<'_, '_>) -> Option<Date> {
    if element.attribute("Format") != Some("CCYYMMDD") {
        return None;
    }
    Date::strptime("%Y%m%d", element_text(element).trim()).ok()
}

/// Convert a `Date` into its corresponding `StatementMonth`.
fn date_to_statement_month(date: Date) -> StatementMonth {
    StatementMonth {
        year: i32::from(date.year()),
        month: i32::from(date.month()),
    }
}

/// Resolve the transaction year anchor from period bounds and invoice date.
fn resolve_date_anchor(
    period_end: Option<Date>,
    invoice_date: Option<Date>,
    period_start: Option<Date>,
) -> StatementDateAnchor {
    period_end.or(invoice_date).map_or_else(
        || {
            period_start.map_or_else(
                || StatementDateAnchor::Closing(default_statement_month()),
                |start| StatementDateAnchor::PeriodStart(date_to_statement_month(start)),
            )
        },
        |closing| StatementDateAnchor::Closing(date_to_statement_month(closing)),
    )
}

/// Default to December of the current year when a statement carries no date elements.
fn default_statement_month() -> StatementMonth {
    StatementMonth {
        year: i32::from(ZonedDateTime::now().year()),
        month: 12,
    }
}

/// Extract a trailing Finnish currency sum in cents from a specification summary line.
fn extract_trailing_total_cents(line: &str) -> Option<i64> {
    let (_before, amount) = extract_trailing_signed_amount(line)?;
    parse_sum_cents(amount).ok()
}

/// Read the filesystem modification timestamp as `(seconds, nanoseconds)` since the Unix epoch.
#[expect(
    clippy::cast_possible_wrap,
    reason = "Unix timestamps in seconds and nanoseconds fit comfortably in i64"
)]
fn file_modified_timestamp(path: &Path) -> (Option<i64>, i64) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return (None, 0);
    };
    let Ok(modified) = metadata.modified() else {
        return (None, 0);
    };
    modified.duration_since(UNIX_EPOCH).map_or((None, 0), |duration| {
        (Some(duration.as_secs() as i64), i64::from(duration.subsec_nanos()))
    })
}

#[cfg(test)]
mod test_read_xml_statement_dates {
    use super::*;

    #[test]
    fn accepts_dtd_and_prefers_period_end_then_invoice_date_over_start_date() {
        let directory = tempfile::TempDir::new().unwrap();

        let with_dtd_and_invoice = directory.path().join("invoice.xml");
        std::fs::write(
            &with_dtd_and_invoice,
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<!DOCTYPE Finvoice>\n",
                "<Finvoice>\n",
                "  <InvoiceDetails>\n",
                "    <StartDate Format=\"CCYYMMDD\">20240101</StartDate>\n",
                "    <InvoiceDate Format=\"CCYYMMDD\">20240215</InvoiceDate>\n",
                "  </InvoiceDetails>\n",
                "</Finvoice>\n",
            ),
        )
        .unwrap();
        let invoice_xml = read_xml_file(&with_dtd_and_invoice).unwrap();
        assert_eq!(invoice_xml.statement_month, StatementMonth { year: 2024, month: 2 });

        let with_period_end = directory.path().join("period_end.xml");
        std::fs::write(
            &with_period_end,
            concat!(
                "<Finvoice>\n",
                "  <InvoiceDetails>\n",
                "    <StartDate Format=\"CCYYMMDD\">20240101</StartDate>\n",
                "    <InvoiceDate Format=\"CCYYMMDD\">20240215</InvoiceDate>\n",
                "    <InvoicingPeriodEndDate Format=\"CCYYMMDD\">20240331</InvoicingPeriodEndDate>\n",
                "  </InvoiceDetails>\n",
                "</Finvoice>\n",
            ),
        )
        .unwrap();
        let period_xml = read_xml_file(&with_period_end).unwrap();
        assert_eq!(period_xml.statement_month, StatementMonth { year: 2024, month: 3 });
    }

    #[test]
    fn extracts_metadata_and_declared_total_from_sample_fixture() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/visa_sample.xml");
        let extracted = read_xml_file(&path).unwrap();

        assert_eq!(extracted.statement_month, StatementMonth { year: 2024, month: 3 });
        assert_eq!(extracted.rows.len(), 8);
        assert_eq!(extracted.invoice_number.as_deref(), Some("12345678901"));
        assert_eq!(extracted.period_start, Some(Date::constant(2024, 2, 1)));
        assert_eq!(extracted.period_end, Some(Date::constant(2024, 3, 1)));
        assert_eq!(extracted.declared_total_cents, Some(26_183));
        assert_eq!(extracted.card_name.as_deref(), Some("Visa Gold"));
        assert_eq!(extracted.content_hash.len(), 64);
    }

    #[test]
    fn reads_year_transition_xml_fixture() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/visa_year_transition.xml");
        let extracted = read_xml_file(&path).unwrap();

        assert_eq!(extracted.statement_month, StatementMonth { year: 2025, month: 1 });
        assert_eq!(extracted.rows.len(), 6);
        assert_eq!(extracted.declared_total_cents, Some(22_384));
        assert!(extracted.rows.iter().any(|line| line.contains("15.12.")));
        assert!(extracted.rows.iter().any(|line| line.contains("02.01.")));
    }

    #[test]
    fn handles_nonexistent_file() {
        let path = Path::new("tests/fixtures/nonexistent.xml");
        assert!(read_xml_file(path).is_err());
    }
}

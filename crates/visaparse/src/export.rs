//! CSV and Excel report writers for parsed credit card statements.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rust_xlsxwriter::{Format, FormatAlign, FormatBorder, Workbook};

use crate::parse::dj_items;
use crate::types::{MerchantTotal, VisaItem, cents_to_euros};

/// Resolve CSV and Excel report destinations from an output directory or requested filename.
#[must_use]
pub fn report_paths(output: &Path) -> (PathBuf, PathBuf) {
    let extension = output.extension().unwrap_or_default();
    if extension.eq_ignore_ascii_case("csv") {
        (output.to_path_buf(), output.with_extension("xlsx"))
    } else if extension.eq_ignore_ascii_case("xlsx") {
        (output.with_extension("csv"), output.to_path_buf())
    } else {
        (output.join("VISA.csv"), output.join("VISA.xlsx"))
    }
}

/// Write parsed items to a CSV file atomically using `Date,Name,Sum` columns.
///
/// # Errors
/// Returns an error if formatting or writing the CSV file fails.
pub fn write_to_csv(items: &[VisaItem], output_file: &Path) -> Result<()> {
    let mut content = String::from("Date,Name,Sum\n");
    for item in items {
        let name = escape_csv_field(&item.name);
        writeln!(content, "{},{name},{}", item.finnish_date(), item.dot_sum())?;
    }
    cli_tools_common::write_atomically(output_file, content)
        .with_context(|| format!("Failed to write CSV file: {}", output_file.display()))?;
    Ok(())
}

/// Write parsed items and totals to an Excel workbook atomically.
///
/// # Errors
/// Returns an error if `items` is empty or if creating or writing the workbook fails.
pub fn write_to_excel(
    items: &[VisaItem],
    totals: &[MerchantTotal],
    filter_prefixes: &[String],
    output_file: &Path,
) -> Result<()> {
    let first_item = items.first().context("Cannot write Excel workbook without items")?;
    let mut workbook = Workbook::new();
    let header_format = Format::new()
        .set_bold()
        .set_border(FormatBorder::Thin)
        .set_background_color("C6E0B4");
    let sum_format = Format::new().set_align(FormatAlign::Right).set_num_format("0.00");

    let sheet = workbook.add_worksheet().set_name("VISA")?;
    sheet.serialize_headers_with_format::<VisaItem>(0, 0, first_item, &header_format)?;
    for (row, item) in (1_u32..).zip(items) {
        sheet.write_string(row, 0, item.finnish_date())?;
        sheet.write_string(row, 1, &item.name)?;
        sheet.write_number_with_format(row, 2, item.sum_euros(), &sum_format)?;
    }
    sheet.autofit();

    let dj_sheet = workbook.add_worksheet().set_name("DJ")?;
    dj_sheet.serialize_headers_with_format::<VisaItem>(0, 0, first_item, &header_format)?;
    for (row, item) in (1_u32..).zip(dj_items(items, filter_prefixes)) {
        dj_sheet.write_string(row, 0, item.finnish_date())?;
        dj_sheet.write_string(row, 1, &item.name)?;
        dj_sheet.write_number_with_format(row, 2, item.sum_euros(), &sum_format)?;
    }
    dj_sheet.autofit();

    let totals_sheet = workbook.add_worksheet().set_name("TOTALS")?;
    totals_sheet.write_string_with_format(0, 0, "Name", &header_format)?;
    totals_sheet.write_string_with_format(0, 1, "Total sum", &header_format)?;
    for (totals_row, total) in (1_u32..).zip(totals) {
        totals_sheet.write_string(totals_row, 0, &total.name)?;
        totals_sheet.write_number_with_format(totals_row, 1, cents_to_euros(total.sum_cents), &sum_format)?;
    }
    totals_sheet.autofit();

    let buffer = workbook.save_to_buffer()?;
    cli_tools_common::write_atomically(output_file, &buffer)
        .with_context(|| format!("Failed to write workbook: {}", output_file.display()))?;
    Ok(())
}

/// Format one CSV field according to RFC 4180, quoting when it contains `,`, `"`, `\r`, or `\n`.
fn escape_csv_field(field: &str) -> Cow<'_, str> {
    if field.contains([',', '"', '\n', '\r']) {
        Cow::Owned(format!("\"{}\"", field.replace('"', "\"\"")))
    } else {
        Cow::Borrowed(field)
    }
}

#[cfg(test)]
mod test_write_to_csv {
    use jiff::civil::Date;

    use super::*;

    fn sample_items() -> Vec<VisaItem> {
        vec![
            VisaItem::new(
                Date::constant(2024, 1, 5),
                "K-MARKET".to_string(),
                "K-MARKET".to_string(),
                2_550,
                "Groceries".to_string(),
            ),
            VisaItem::new(
                Date::constant(2024, 2, 17),
                "WOLT".to_string(),
                "WOLT".to_string(),
                1_890,
                "Dining & Delivery".to_string(),
            ),
        ]
    }

    #[test]
    fn writes_header_rows_and_escapes_quotes() {
        let directory = tempfile::TempDir::new().unwrap();
        let output = directory.path().join("VISA.csv");
        write_to_csv(&sample_items(), &output).unwrap();
        assert_eq!(
            std::fs::read_to_string(&output).unwrap(),
            "Date,Name,Sum\n2024.01.05,K-MARKET,25.50\n2024.02.17,WOLT,18.90\n"
        );

        let quoted_item = VisaItem::new(
            Date::constant(2024, 2, 5),
            "CAFE, \"HELSINKI\"".to_string(),
            "CAFE, \"HELSINKI\"".to_string(),
            1_250,
            "Dining & Delivery".to_string(),
        );
        let quoted_output = directory.path().join("quoted.csv");
        write_to_csv(&[quoted_item], &quoted_output).unwrap();
        assert_eq!(
            std::fs::read_to_string(&quoted_output).unwrap(),
            "Date,Name,Sum\n2024.02.05,\"CAFE, \"\"HELSINKI\"\"\",12.50\n"
        );
    }

    #[test]
    fn writes_only_header_for_empty_items() {
        let directory = tempfile::TempDir::new().unwrap();
        let output = directory.path().join("VISA.csv");
        write_to_csv(&[], &output).unwrap();
        assert_eq!(std::fs::read_to_string(&output).unwrap(), "Date,Name,Sum\n");
    }
}

#[cfg(test)]
mod test_write_to_excel {
    use jiff::civil::Date;

    use super::*;
    use crate::parse::calculate_totals_for_each_name;

    fn sample_items() -> Vec<VisaItem> {
        vec![
            VisaItem::new(
                Date::constant(2024, 1, 5),
                "K-MARKET".to_string(),
                "K-MARKET".to_string(),
                2_550,
                "Groceries".to_string(),
            ),
            VisaItem::new(
                Date::constant(2024, 2, 17),
                "WOLT".to_string(),
                "WOLT".to_string(),
                1_890,
                "Dining & Delivery".to_string(),
            ),
        ]
    }

    #[test]
    fn writes_workbook_and_rejects_empty_items() {
        let directory = tempfile::TempDir::new().unwrap();
        let items = sample_items();
        let totals = calculate_totals_for_each_name(&items);
        let output = directory.path().join("VISA.xlsx");

        write_to_excel(&items, &totals, &[], &output).unwrap();
        assert!(std::fs::metadata(&output).unwrap().len() > 1000);

        let error = write_to_excel(&[], &[], &[], &directory.path().join("empty.xlsx")).unwrap_err();
        assert!(error.to_string().contains("without items"));
    }
}

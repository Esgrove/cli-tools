//! CSV and Excel report writers for parsed credit card statements.
//!
//! Writes backwards-compatible `Date,Name,Sum` CSV files and multi-sheet Excel workbooks
//! (`VISA`, `DJ`, `TOTALS`, `MONTHLY`, and `CATEGORIES`) with embedded native charts.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rust_xlsxwriter::{Chart, ChartType, Format, FormatAlign, FormatBorder, Workbook};

use crate::parse::dj_items;
use crate::stats::VisaStatistics;
use crate::types::{VisaItem, cents_to_euros};

/// First characters of a cell that make a spreadsheet read it as a formula.
const FORMULA_PREFIXES: [char; 6] = ['=', '+', '-', '@', '\t', '\r'];

/// Resolved output file paths for CSV, Excel, and HTML reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportPaths {
    /// CSV output path.
    pub csv: PathBuf,
    /// Excel `.xlsx` output path.
    pub excel: PathBuf,
    /// Interactive HTML report output path.
    pub html: PathBuf,
}

/// Resolve CSV, Excel, and HTML output destinations from a directory or a named report file.
#[must_use]
pub fn resolve_report_paths(output: &Path) -> ReportPaths {
    let extension = output.extension().unwrap_or_default();
    if extension.eq_ignore_ascii_case("csv") {
        ReportPaths {
            csv: output.to_path_buf(),
            excel: output.with_extension("xlsx"),
            html: output.with_extension("html"),
        }
    } else if extension.eq_ignore_ascii_case("xlsx") {
        ReportPaths {
            csv: output.with_extension("csv"),
            excel: output.to_path_buf(),
            html: output.with_extension("html"),
        }
    } else if extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm") {
        ReportPaths {
            csv: output.with_extension("csv"),
            excel: output.with_extension("xlsx"),
            html: output.to_path_buf(),
        }
    } else {
        ReportPaths {
            csv: output.join("VISA.csv"),
            excel: output.join("VISA.xlsx"),
            html: output.join("VISA.html"),
        }
    }
}

/// Resolve CSV and Excel report destinations from an output directory or requested filename.
#[must_use]
pub fn report_paths(output: &Path) -> (PathBuf, PathBuf) {
    let resolved = resolve_report_paths(output);
    (resolved.csv, resolved.excel)
}

/// Write parsed items to a CSV file atomically using `Date,Name,Sum` columns.
///
/// # Errors
/// Returns an error if formatting or writing the CSV file fails.
pub fn write_to_csv(items: &[VisaItem], output_file: &Path) -> Result<()> {
    ensure_parent_directory(output_file)?;
    let mut content = String::from("Date,Name,Sum\n");
    for item in items {
        let name = escape_csv_field(&item.name);
        writeln!(content, "{},{name},{}", item.finnish_date(), item.dot_sum())?;
    }
    cli_tools_common::write_atomically(output_file, content)
        .with_context(|| format!("Failed to write CSV file: {}", output_file.display()))?;
    Ok(())
}

/// Write a multi-sheet Excel workbook (`VISA`, `DJ`, `TOTALS`, `MONTHLY`, `CATEGORIES`)
/// with native column and bar charts atomically.
///
/// # Errors
/// Returns an error if `items` is empty or if creating or writing the workbook fails.
pub fn write_to_excel(
    items: &[VisaItem],
    stats: &VisaStatistics,
    filter_prefixes: &[String],
    output_file: &Path,
) -> Result<()> {
    if items.is_empty() {
        anyhow::bail!("Cannot write Excel workbook without items");
    }
    ensure_parent_directory(output_file)?;

    let mut workbook = Workbook::new();
    let header_format = Format::new()
        .set_bold()
        .set_border(FormatBorder::Thin)
        .set_background_color("C6E0B4");
    let sum_format = Format::new().set_align(FormatAlign::Right).set_num_format("0.00");
    let count_format = Format::new().set_align(FormatAlign::Right).set_num_format("0");
    let percent_format = Format::new().set_align(FormatAlign::Right).set_num_format("0.0%");

    write_items_sheet(&mut workbook, "VISA", items.iter(), &header_format, &sum_format)?;
    write_items_sheet(
        &mut workbook,
        "DJ",
        dj_items(items, filter_prefixes),
        &header_format,
        &sum_format,
    )?;
    write_totals_sheet(
        &mut workbook,
        stats,
        &header_format,
        &sum_format,
        &count_format,
        &percent_format,
    )?;
    write_monthly_sheet(&mut workbook, stats, &header_format, &sum_format, &count_format)?;
    write_categories_sheet(
        &mut workbook,
        stats,
        &header_format,
        &sum_format,
        &count_format,
        &percent_format,
    )?;

    let buffer = workbook.save_to_buffer()?;
    cli_tools_common::write_atomically(output_file, &buffer)
        .with_context(|| format!("Failed to write workbook: {}", output_file.display()))?;
    Ok(())
}

/// Create missing parent directories for `output_file` before writing.
pub(crate) fn ensure_parent_directory(output_file: &Path) -> Result<()> {
    if let Some(parent) = output_file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create output directory: {}", parent.display()))?;
    }
    Ok(())
}

/// Write a transaction list worksheet (`Date`, `Name`, `Category`, `Sum`).
fn write_items_sheet<'a>(
    workbook: &mut Workbook,
    sheet_name: &str,
    items: impl Iterator<Item = &'a VisaItem>,
    header_format: &Format,
    sum_format: &Format,
) -> Result<()> {
    let sheet = workbook.add_worksheet().set_name(sheet_name)?;
    sheet.set_freeze_panes(1, 0)?;
    sheet.write_string_with_format(0, 0, "Date", header_format)?;
    sheet.write_string_with_format(0, 1, "Name", header_format)?;
    sheet.write_string_with_format(0, 2, "Category", header_format)?;
    sheet.write_string_with_format(0, 3, "Sum", header_format)?;

    for (row, item) in (1_u32..).zip(items) {
        sheet.write_string(row, 0, item.finnish_date())?;
        sheet.write_string(row, 1, &item.name)?;
        sheet.write_string(row, 2, &item.category)?;
        sheet.write_number_with_format(row, 3, item.sum_euros(), sum_format)?;
    }
    sheet.autofit();
    Ok(())
}

/// Write the `TOTALS` worksheet with merchant counts, averages, shares, and net totals.
fn write_totals_sheet(
    workbook: &mut Workbook,
    stats: &VisaStatistics,
    header_format: &Format,
    sum_format: &Format,
    count_format: &Format,
    percent_format: &Format,
) -> Result<()> {
    let sheet = workbook.add_worksheet().set_name("TOTALS")?;
    sheet.set_freeze_panes(1, 0)?;
    sheet.write_string_with_format(0, 0, "Name", header_format)?;
    sheet.write_string_with_format(0, 1, "Category", header_format)?;
    sheet.write_string_with_format(0, 2, "Count", header_format)?;
    sheet.write_string_with_format(0, 3, "Average", header_format)?;
    sheet.write_string_with_format(0, 4, "Share %", header_format)?;
    sheet.write_string_with_format(0, 5, "Total sum", header_format)?;

    for (row, merchant) in (1_u32..).zip(&stats.merchants_by_spend) {
        sheet.write_string(row, 0, &merchant.name)?;
        sheet.write_string(row, 1, &merchant.category)?;
        sheet.write_number_with_format(row, 2, merchant.count as f64, count_format)?;
        sheet.write_number_with_format(row, 3, cents_to_euros(merchant.average_cents), sum_format)?;
        sheet.write_number_with_format(row, 4, merchant.share_percent / 100.0, percent_format)?;
        sheet.write_number_with_format(row, 5, cents_to_euros(merchant.net_cents), sum_format)?;
    }
    sheet.autofit();
    Ok(())
}

/// Write the `MONTHLY` worksheet and embed a column chart of monthly net spending.
fn write_monthly_sheet(
    workbook: &mut Workbook,
    stats: &VisaStatistics,
    header_format: &Format,
    sum_format: &Format,
    count_format: &Format,
) -> Result<()> {
    let sheet = workbook.add_worksheet().set_name("MONTHLY")?;
    sheet.set_freeze_panes(1, 0)?;
    sheet.write_string_with_format(0, 0, "Month", header_format)?;
    sheet.write_string_with_format(0, 1, "Count", header_format)?;
    sheet.write_string_with_format(0, 2, "Purchases", header_format)?;
    sheet.write_string_with_format(0, 3, "Refunds", header_format)?;
    sheet.write_string_with_format(0, 4, "Net Total", header_format)?;

    for (row, month) in (1_u32..).zip(&stats.monthly) {
        sheet.write_string(row, 0, &month.label)?;
        sheet.write_number_with_format(row, 1, month.count as f64, count_format)?;
        sheet.write_number_with_format(row, 2, cents_to_euros(month.gross_cents), sum_format)?;
        sheet.write_number_with_format(row, 3, cents_to_euros(month.refunds_cents), sum_format)?;
        sheet.write_number_with_format(row, 4, cents_to_euros(month.net_cents), sum_format)?;
    }
    sheet.autofit();

    if !stats.monthly.is_empty() {
        let last_row = stats.monthly.len() as u32;
        let mut chart = Chart::new(ChartType::Column);
        chart
            .add_series()
            .set_name("Net Spend (EUR)")
            .set_categories(("MONTHLY", 1, 0, last_row, 0))
            .set_values(("MONTHLY", 1, 4, last_row, 4));
        chart.title().set_name("Monthly Net Spending");
        chart.y_axis().set_name("EUR");
        chart.legend().set_hidden();
        chart.set_width(720).set_height(380);
        sheet.insert_chart(1, 6, &chart)?;
    }
    Ok(())
}

/// Write the `CATEGORIES` worksheet and embed a horizontal bar chart of category totals.
fn write_categories_sheet(
    workbook: &mut Workbook,
    stats: &VisaStatistics,
    header_format: &Format,
    sum_format: &Format,
    count_format: &Format,
    percent_format: &Format,
) -> Result<()> {
    let sheet = workbook.add_worksheet().set_name("CATEGORIES")?;
    sheet.set_freeze_panes(1, 0)?;
    sheet.write_string_with_format(0, 0, "Category", header_format)?;
    sheet.write_string_with_format(0, 1, "Count", header_format)?;
    sheet.write_string_with_format(0, 2, "Share %", header_format)?;
    sheet.write_string_with_format(0, 3, "Total sum", header_format)?;

    for (row, category) in (1_u32..).zip(&stats.categories) {
        sheet.write_string(row, 0, &category.name)?;
        sheet.write_number_with_format(row, 1, category.count as f64, count_format)?;
        sheet.write_number_with_format(row, 2, category.share_percent / 100.0, percent_format)?;
        sheet.write_number_with_format(row, 3, cents_to_euros(category.net_cents), sum_format)?;
    }
    sheet.autofit();

    if !stats.categories.is_empty() {
        let last_row = stats.categories.len() as u32;
        let mut chart = Chart::new(ChartType::Bar);
        chart
            .add_series()
            .set_name("Category Total (EUR)")
            .set_categories(("CATEGORIES", 1, 0, last_row, 0))
            .set_values(("CATEGORIES", 1, 3, last_row, 3));
        chart.title().set_name("Spending by Category");
        chart.x_axis().set_name("EUR");
        chart.legend().set_hidden();
        chart.set_width(680).set_height(360);
        sheet.insert_chart(1, 5, &chart)?;
    }
    Ok(())
}

/// Format one CSV text field according to RFC 4180, quoting when it contains `,`, `"`, `\r`, or `\n`.
///
/// Text that a spreadsheet would run as a formula gets a leading apostrophe, which keeps the cell as text.
/// Numbers and dates must not go through this function, since a negative amount would become text.
fn escape_csv_field(field: &str) -> Cow<'_, str> {
    let text = if field.starts_with(FORMULA_PREFIXES) {
        Cow::Owned(format!("'{field}"))
    } else {
        Cow::Borrowed(field)
    };
    if text.contains([',', '"', '\n', '\r']) {
        Cow::Owned(format!("\"{}\"", text.replace('"', "\"\"")))
    } else {
        text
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
    fn a_name_that_a_spreadsheet_would_run_as_a_formula_stays_text() {
        let directory = tempfile::TempDir::new().unwrap();
        let output = directory.path().join("VISA.csv");
        let names = ["=1+1", "+358 SHOP", "-DISCOUNT", "@HOME, ESPOO", "\tTAB", "A=B"];
        let items: Vec<VisaItem> = names
            .iter()
            .map(|name| {
                VisaItem::new(
                    Date::constant(2024, 1, 5),
                    (*name).to_string(),
                    (*name).to_string(),
                    -500,
                    "Other".to_string(),
                )
            })
            .collect();

        write_to_csv(&items, &output).unwrap();

        let content = std::fs::read_to_string(&output).unwrap();
        let rows: Vec<&str> = content.lines().skip(1).collect();
        assert_eq!(
            rows,
            [
                "2024.01.05,'=1+1,-5.00",
                "2024.01.05,'+358 SHOP,-5.00",
                "2024.01.05,'-DISCOUNT,-5.00",
                "2024.01.05,\"'@HOME, ESPOO\",-5.00",
                "2024.01.05,'\tTAB,-5.00",
                "2024.01.05,A=B,-5.00",
            ]
        );
    }

    #[test]
    fn writes_only_header_for_empty_items() {
        let directory = tempfile::TempDir::new().unwrap();
        let output = directory.path().join("VISA.csv");
        write_to_csv(&[], &output).unwrap();
        assert_eq!(std::fs::read_to_string(&output).unwrap(), "Date,Name,Sum\n");
    }

    #[test]
    fn resolves_report_paths_for_directory_and_named_files() {
        let dir_paths = resolve_report_paths(Path::new("/tmp/reports"));
        assert_eq!(dir_paths.csv, PathBuf::from("/tmp/reports/VISA.csv"));
        assert_eq!(dir_paths.excel, PathBuf::from("/tmp/reports/VISA.xlsx"));
        assert_eq!(dir_paths.html, PathBuf::from("/tmp/reports/VISA.html"));

        let html_paths = resolve_report_paths(Path::new("/tmp/reports/2025.html"));
        assert_eq!(html_paths.html, PathBuf::from("/tmp/reports/2025.html"));
        assert_eq!(html_paths.excel, PathBuf::from("/tmp/reports/2025.xlsx"));
        assert_eq!(html_paths.csv, PathBuf::from("/tmp/reports/2025.csv"));
    }
}

#[cfg(test)]
mod test_write_to_excel {
    use jiff::civil::Date;

    use super::*;
    use crate::rules::ProcessingRules;
    use crate::stats::compute_statistics;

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
    fn writes_five_sheets_with_charts_and_numeric_formats() {
        let directory = tempfile::TempDir::new().unwrap();
        let items = sample_items();
        let rules = ProcessingRules::default();
        let stats = compute_statistics(&items, &[], &rules, &[]);
        let output = directory.path().join("VISA.xlsx");

        write_to_excel(&items, &stats, &[], &output).unwrap();
        assert!(std::fs::metadata(&output).unwrap().len() > 4000);

        let empty_stats = compute_statistics(&[], &[], &rules, &[]);
        let error = write_to_excel(&[], &empty_stats, &[], &directory.path().join("empty.xlsx")).unwrap_err();
        assert!(error.to_string().contains("without items"));

        if !cli_tools_common::command_exists("unzip") {
            return;
        }
        let read_entry = |entry: &str| {
            let result = std::process::Command::new("unzip")
                .args(["-p"])
                .arg(&output)
                .arg(entry)
                .output()
                .expect("run unzip");
            assert!(result.status.success(), "unzip failed for {entry}");
            String::from_utf8_lossy(&result.stdout).into_owned()
        };

        let workbook_xml = read_entry("xl/workbook.xml");
        for sheet in ["VISA", "DJ", "TOTALS", "MONTHLY", "CATEGORIES"] {
            assert!(
                workbook_xml.contains(&format!("name=\"{sheet}\"")),
                "missing sheet {sheet} in workbook.xml"
            );
        }

        let styles = read_entry("xl/styles.xml");
        assert!(styles.contains("formatCode=\"0.00\"") || styles.contains("numFmtId=\"2\""));
        assert!(!styles.contains("formatCode=\"0,00\""));

        let chart1 = read_entry("xl/charts/chart1.xml");
        assert!(chart1.contains("Monthly Net Spending"));
        let chart2 = read_entry("xl/charts/chart2.xml");
        assert!(chart2.contains("Spending by Category"));
    }
}

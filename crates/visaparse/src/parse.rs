//! Finvoice XML parsing for visaparse.
//!
//! Reads credit card statement files, extracts the transactions,
//! filters out unwanted merchants, and writes the collected data.

mod xml;

use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, anyhow};
use colored::Colorize;
use jiff::civil::Date;
use regex::Regex;
use rust_xlsxwriter::{Format, FormatAlign, FormatBorder, Workbook};
use serde::ser::{Serialize, SerializeStruct, Serializer};
use walkdir::WalkDir;

use crate::config::Config;
use xml::{StatementMonth, read_xml_file};

static RE_BRACKETS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\[\({\]}\)]+").expect("Failed to create regex pattern for brackets"));

static RE_SEPARATORS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\r\n\t]+").expect("Failed to create regex pattern for separators"));

static RE_WHITESPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s{2,}").expect("Failed to create regex pattern for whitespace"));

static RE_ITEM_DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{2}\.[0-9]{2}\.").expect("Failed to create regex pattern for item date"));

static RE_TRAILING_SUM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?P<before>\S.*?)\s+)??(?P<sum>-?(?:\d{1,3}(?:[ \u{00a0}\u{202f}]\d{3})+|\d+),\d+)$")
        .expect("Failed to create regex pattern for trailing sum")
});

// Replace a pattern with replacement
static REPLACE_PAIRS: [(&str, &str); 11] = [
    ("4029357733", ""),
    (" - ", " "),
    (" . ", " "),
    (", ", " "),
    (" 35314369001", ""),
    (" 402-935-7733", ""),
    (" DRI ", " "),
    (" LEVISTRAUSS ", " LEVIS "),
    (".COMFI", ".COM"),
    ("CHATGPT SUBSCRIPTION HTTPSOPENAI.C", "CHATGPT SUBSCRIPTION OPENAI.COM"),
    ("VFI ", ""),
];

// If the name starts with this string, set name to replacement.
static REPLACE_START_PAIRS: [(&str, &str); 4] = [("CHF ", ""), ("CHF", ""), ("WWW.", ""), ("MOB.PAY", "MOBILEPAY")];

// Replace whole string with replacement if it contains a pattern.
static REPLACE_CONTAINS: [(&str, &str); 7] = [
    ("EPASSI", "EPASSI"),
    ("FINNAIR", "FINNAIR"),
    ("IDA RADIO RY", "IDA RADIO RY"),
    ("ITUNES.COM", "APPLE ITUNES"),
    ("K-CITYMARKET", "K-MARKET"),
    ("VERKKOKAUPPA.COM", "VERKKOKAUPPA.COM"),
    ("WOLT", "WOLT"),
];

// If the name starts with this string, set name to just the string.
static REPLACE_START: [&str; 11] = [
    "ALEPA",
    "BEAMHILL",
    "HERTZ",
    "K-MARKET",
    "PAYPAL BANDCAMP",
    "PAYPAL BEATPORT",
    "PAYPAL DJCITY",
    "PAYPAL DROPBOX",
    "PAYPAL MISTERB",
    "PAYPAL PATREON",
    "STOCKMANN",
];

// Non-DJ items left out of the DJ sheet unless the user config sets its own list.
pub static DEFAULT_FILTER_PREFIXES: [&str; 82] = [
    "1BAR",
    "45 SPECIAL",
    "ALEPA",
    "ALKO",
    "ALLAS SEA POOL",
    "AVECRA",
    "BAMILAMI",
    "BAR ",
    "BASTARD BURGERS",
    "CHATGPT SUBSCRIPTION",
    "CLAS OHLSON",
    "CLASSIC TROIJA",
    "COCKTAIL TRADING COMPA",
    "CRAFT BEER HELSINKI",
    "DICK JOHNSON",
    "DIF DONER",
    "EPASSI",
    "EVENTUAL",
    "F1.COM",
    "FAZER RAVINTOLAT",
    "FINNAIR",
    "FINNKINO",
    "FISKARS FINLAND",
    "FLOW FESTIVAL ",
    "HANKI BAARI",
    "HENRY'S PUB",
    "HESBURGER",
    "HOTEL ",
    "IPA GROUP",
    "K-MARKET",
    "K-RAUTA",
    "KAIKU HELSINKI",
    "KAMPIN ",
    "KELTAINEN RUUSU",
    "KULTTUURITALO",
    "KULUTTAJA.FI",
    "KUUDESLINJA",
    "LA TORREFAZIONE",
    "LAMINA SKATE SH",
    "LEVIN ALPPITALOT",
    "LOPEZ KALLIO",
    "LUNDIA",
    "MAKIA CLOTHING",
    "MCD ",
    "MCDONALD",
    "MESTARITALLI",
    "MOBILEPAY HELSINGIN SEUDUN",
    "MONOMESTA",
    "MUJI",
    "PAYPAL BJORNBORG",
    "PAYPAL EPIC GAMES",
    "PAYPAL LEVISTRAUSS",
    "PAYPAL MCOMPANY",
    "PAYPAL MISTERB",
    "PAYPAL NIKE",
    "PAYPAL STEAM GAMES",
    "PISTE SKI LODGE",
    "PISTEVUOKRAAMO RUKATUNTURI",
    "PIZZALA",
    "RAGS FASHION",
    "RAVINTOLA",
    "RAVINTOTALOT OY",
    "RIIPINEN RESTAURANTS",
    "RIIPISEN RIISTA",
    "RIVIERA",
    "RUKAHUOLTO",
    "RUKAN CAMP",
    "RUKASTORE",
    "S-MARKET",
    "SEISKATUUMA",
    "SMARTUM",
    "SOOSIKAUPPA",
    "SOUP&MORE",
    "SP TOPPED",
    "STADIUM",
    "STOCKMANN",
    "TEERENPELI",
    "THE SOCIAL BURGER JOINT",
    "TIKETTI.FI",
    "TORTILLA HOUSE",
    "TUNTUR.MAX OY SKI BISTRO",
    "WOLT",
];

/// Intermediate parsed data before creating a `VisaItem`.
/// Used during the parsing phase to handle year transitions.
#[derive(Debug)]
struct RawParsedItem {
    day: i32,
    month: i32,
    name: String,
    sum: f64,
}

/// Represents one credit card purchase.
#[derive(Debug, Clone)]
struct VisaItem {
    date: Date,
    name: String,
    sum: f64,
}

impl RawParsedItem {
    /// Convert this raw parsed item into a `VisaItem` with the given year.
    fn into_visa_item(self, year: i32) -> Result<VisaItem> {
        let date_str = format!("{:02}.{:02}.{year}", self.day, self.month);
        let date = Date::strptime("%d.%m.%Y", &date_str)
            .with_context(|| format!("Invalid date '{date_str}' for item: {} ({:.2}€)", self.name, self.sum))?;
        Ok(VisaItem {
            date,
            name: self.name,
            sum: self.sum,
        })
    }
}

impl VisaItem {
    /// Float value formatted with a comma as the decimal separator.
    pub fn finnish_sum(&self) -> String {
        format!("{:.2}", self.sum).replace('.', ",")
    }

    /// Date in format "yyyy.mm.dd"
    pub fn finnish_date(&self) -> String {
        self.date.strftime("%Y.%m.%d").to_string()
    }
}

impl fmt::Display for VisaItem {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "{}   {:>7}€   {}",
            self.finnish_date(),
            self.finnish_sum(),
            self.name
        )
    }
}

impl PartialEq for VisaItem {
    fn eq(&self, other: &Self) -> bool {
        self.date == other.date && self.name == other.name && self.sum.total_cmp(&other.sum) == Ordering::Equal
    }
}

impl Eq for VisaItem {}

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
            .then_with(|| self.sum.total_cmp(&other.sum))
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

/// Parse data from files and write formatted items to CSV and Excel.
pub fn visa_parse(config: &Config) -> Result<()> {
    let (root, files) = get_xml_file_list(&config.input_path)?;
    if files.is_empty() {
        anyhow::bail!("No XML files to parse".red());
    }

    let num_files = files.len();
    let items = parse_files(&root, files, config.verbose)?;
    let totals = calculate_totals_for_each_name(&items);
    print_statistics(&items, &totals, num_files, config.verbose, config.number);

    if !config.print {
        let (csv_path, workbook_path) = report_paths(&config.output_path);
        write_to_csv(&items, &csv_path)?;
        if items.is_empty() {
            match std::fs::remove_file(&workbook_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("Failed to remove stale workbook: {}", workbook_path.display()));
                }
            }
        } else {
            write_to_excel(&items, &totals, &config.filter_prefixes, &workbook_path)?;
        }
    }

    Ok(())
}

/// Resolve both report destinations from a directory or a requested report filename.
fn report_paths(output: &Path) -> (PathBuf, PathBuf) {
    let extension = output.extension().unwrap_or_default();
    if extension.eq_ignore_ascii_case("csv") {
        (output.to_path_buf(), output.with_extension("xlsx"))
    } else if extension.eq_ignore_ascii_case("xlsx") {
        (output.with_extension("csv"), output.to_path_buf())
    } else {
        (output.join("VISA.csv"), output.join("VISA.xlsx"))
    }
}

/// Check whether `path` has an `.xml` extension, ignoring ASCII case.
fn is_xml_path(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| extension.eq_ignore_ascii_case("xml"))
}

/// Return file root and list of files from the input path that can be either a directory or single file.
fn get_xml_file_list(input: &PathBuf) -> Result<(PathBuf, Vec<PathBuf>)> {
    if input.is_file() {
        println!("{}", format!("Parsing file: {}", input.display()).bold().magenta());
        if is_xml_path(input) {
            let parent = input.parent().context("Failed to get parent directory")?.to_path_buf();
            Ok((parent, vec![input.clone()]))
        } else {
            Err(anyhow!("Input path is not an XML file: {}", input.display()))
        }
    } else {
        println!(
            "{}",
            format!("Parsing files from: {}", input.display()).bold().magenta()
        );
        Ok((input.clone(), get_xml_files(input)))
    }
}

/// Collect all XML files recursively from the given root path.
fn get_xml_files<P: AsRef<Path>>(root: P) -> Vec<PathBuf> {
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

/// Parse raw XML files.
fn parse_files(root: &Path, files: Vec<PathBuf>, verbose: bool) -> Result<Vec<VisaItem>> {
    let mut result: Vec<VisaItem> = Vec::new();
    let num_files = files.len();
    let digits = num_files.checked_ilog10().map_or(1, |magnitude| magnitude as usize + 1);

    for (number, file) in files.into_iter().enumerate() {
        print!(
            "{}",
            format!(
                "{:>0width$}: {}",
                number + 1,
                cli_tools_common::get_relative_path_or_filename(&file, root),
                width = digits
            )
            .bold()
        );
        let (rows, statement) = read_xml_file(&file)?;
        let items = extract_items(&rows, statement)?;
        if items.is_empty() {
            println!(" ({})", "0".yellow());
        } else {
            println!(" ({})", format!("{}", items.len()).cyan());
            if verbose {
                for item in &items {
                    println!("  {item}");
                }
            }
            result.extend(items);
        }
    }

    result.sort_unstable();
    println!(
        "Found {} items from {}",
        result.len(),
        if num_files > 1 {
            format!("{num_files} files")
        } else {
            "1 file".to_string()
        }
    );

    Ok(result)
}

/// Convert text lines to visa items.
fn extract_items(rows: &[String], statement: StatementMonth) -> Result<Vec<VisaItem>> {
    let mut parsed_items: Vec<RawParsedItem> = Vec::new();
    for line in rows {
        let (date, name, sum) = split_item_text(line);
        let (day, month) = date
            .split_once('.')
            .with_context(|| format!("Failed to separate day and month: {date}"))?;
        let month: i32 = month.replace('.', "").parse()?;
        let day: i32 = day.parse()?;
        let name = format_name(&name);
        let sum = format_sum(&sum).with_context(|| format!("Failed format sum: {sum}"))?;
        parsed_items.push(RawParsedItem { day, month, name, sum });
    }

    let mut result: Vec<VisaItem> = Vec::new();
    for item in parsed_items {
        let item_year = if item.month > statement.month {
            statement.year - 1
        } else {
            statement.year
        };

        result.push(item.into_visa_item(item_year)?);
    }

    Ok(result)
}

/// Calculate the total sum for each unique name and return sorted in descending order.
fn calculate_totals_for_each_name(items: &[VisaItem]) -> Vec<(String, f64)> {
    let mut totals: HashMap<String, f64> = HashMap::new();
    for item in items {
        *totals.entry(item.name.clone()).or_insert(0.0) += item.sum;
    }
    let mut totals_vec: Vec<(String, f64)> = totals.into_iter().collect();
    // Sort the vector in descending order based on the sum, with deterministic name tie-breaker.
    totals_vec.sort_by(|left, right| right.1.total_cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    totals_vec
}

/// Remove extra whitespaces and separators.
fn clean_whitespaces(text: &str) -> String {
    RE_WHITESPACE
        .replace_all(RE_SEPARATORS.replace_all(text, " ").as_ref(), " ")
        .to_string()
}

/// Format item names to consistent style.
fn format_name(text: &str) -> String {
    let trimmed = text.trim();
    let without_osto = trimmed
        .strip_prefix("Osto ")
        .or_else(|| trimmed.strip_prefix("OSTO "))
        .unwrap_or(trimmed);
    let mut name = without_osto.replace("TC*", "").replace(['*', '/', '_'], " ");

    name = RE_BRACKETS.replace_all(&name, "").to_string();
    name = RE_WHITESPACE.replace_all(&name, " ").trim().to_string();
    name = name.to_uppercase();

    for (pattern, replacement) in &REPLACE_CONTAINS {
        if name.contains(pattern) {
            name = (*replacement).to_string();
        }
    }

    for (pattern, replacement) in &REPLACE_PAIRS {
        name = name.replace(pattern, replacement);
    }

    for (pattern, replacement) in &REPLACE_START_PAIRS {
        if name.starts_with(pattern) {
            name = name.replacen(pattern, replacement, 1);
        }
    }

    for prefix in &REPLACE_START {
        if name.starts_with(prefix) {
            name = (*prefix).to_string();
        }
    }

    name = RE_WHITESPACE.replace_all(&name, " ").trim().to_string();
    name
}

/// Convert Finnish currency value strings using a comma as the decimal separator to a finite float.
fn format_sum(value: &str) -> Result<f64> {
    let parsed = value
        .trim()
        .replace(',', ".")
        .replace([' ', '\u{00a0}', '\u{202f}'], "")
        .parse::<f64>()
        .with_context(|| format!("Failed to parse sum as float: {value}"))?;
    if !parsed.is_finite() {
        anyhow::bail!("Non-finite sum value: {value}");
    }
    Ok(parsed)
}

/// Print item totals and some statistics.
fn print_statistics(items: &[VisaItem], totals: &[(String, f64)], num_files: usize, verbose: bool, num_totals: usize) {
    let total_sum: f64 = items.iter().map(|item| item.sum).sum();
    let count = items.len();
    let average = if count > 0 { total_sum / count as f64 } else { 0.0 };

    println!("Average items per file: {:.1}", count as f64 / num_files as f64);
    println!("Total sum: {total_sum:.2}€");
    println!("Average sum: {average:.2}€");
    println!("Unique names: {}", totals.len());

    if verbose {
        let top_totals = totals.get(..num_totals).unwrap_or(totals);
        let max_name_length = top_totals
            .iter()
            .map(|(name, _)| name.chars().count())
            .max()
            .unwrap_or(20)
            + 1;

        println!("\n{}", format!("Top {num_totals} totals:").bold());
        for (name, sum) in top_totals {
            println!("{name:max_name_length$}    {sum:>7.2}€");
        }
    }
    println!();
}

/// Separate the date, merchant, and amount before normalizing whitespace within each column.
fn split_item_text(input: &str) -> (String, String, String) {
    let mut parts = input.splitn(2, char::is_whitespace);
    let first_part = parts.next().unwrap_or("").trim();
    let remainder = parts.next().unwrap_or("");
    let (second_part, third_part) = split_from_last_whitespaces(remainder);

    (
        clean_whitespaces(first_part),
        clean_whitespaces(second_part),
        clean_whitespaces(third_part),
    )
}

/// Split into `(before, after)` by matching a trailing Finvoice decimal sum first,
/// then falling back to the last double space or last whitespace.
fn split_from_last_whitespaces(s: &str) -> (&str, &str) {
    let trimmed = s.trim();
    if let Some(captures) = RE_TRAILING_SUM.captures(trimmed)
        && let Some(sum) = captures.name("sum")
    {
        let before = captures.name("before").map_or("", |group| group.as_str().trim());
        return (before, sum.as_str().trim());
    }
    if let Some((before, after)) = trimmed.rsplit_once("  ") {
        (before.trim(), after.trim())
    } else if let Some((before, after)) = trimmed.rsplit_once(char::is_whitespace) {
        (before.trim(), after.trim())
    } else {
        ("", trimmed)
    }
}

/// Format one CSV field according to RFC 4180, quoting when it contains `,`, `"`, `\r`, or `\n`.
fn escape_csv_field(field: &str) -> std::borrow::Cow<'_, str> {
    if field.contains([',', '"', '\n', '\r']) {
        std::borrow::Cow::Owned(format!("\"{}\"", field.replace('"', "\"\"")))
    } else {
        std::borrow::Cow::Borrowed(field)
    }
}

/// Save parsed data to a CSV file atomically.
fn write_to_csv(items: &[VisaItem], output_file: &Path) -> Result<()> {
    println!(
        "{}",
        format!("Writing data to CSV:   {}", output_file.display()).green()
    );
    let mut content = String::from("Date,Name,Sum\n");
    for item in items {
        let name = escape_csv_field(&item.name);
        writeln!(content, "{},{name},{:.2}", item.finnish_date(), item.sum)?;
    }
    cli_tools_common::write_atomically(output_file, content)
        .with_context(|| format!("Failed to write CSV file: {}", output_file.display()))?;
    Ok(())
}

/// Save parsed data to an Excel file atomically.
fn write_to_excel(
    items: &[VisaItem],
    totals: &[(String, f64)],
    filter_prefixes: &[String],
    output_file: &Path,
) -> Result<()> {
    println!(
        "{}",
        format!("Writing data to Excel: {}", output_file.display()).green()
    );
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
        sheet.write_string(row, 1, item.name.clone())?;
        sheet.write_number_with_format(row, 2, item.sum, &sum_format)?;
    }
    sheet.autofit();

    let dj_sheet = workbook.add_worksheet().set_name("DJ")?;
    dj_sheet.serialize_headers_with_format::<VisaItem>(0, 0, first_item, &header_format)?;
    for (row, item) in (1_u32..).zip(dj_items(items, filter_prefixes)) {
        dj_sheet.write_string(row, 0, item.finnish_date())?;
        dj_sheet.write_string(row, 1, item.name.clone())?;
        dj_sheet.write_number_with_format(row, 2, item.sum, &sum_format)?;
    }
    dj_sheet.autofit();

    let totals_sheet = workbook.add_worksheet().set_name("TOTALS")?;
    totals_sheet.write_string_with_format(0, 0, "Name", &header_format)?;
    totals_sheet.write_string_with_format(0, 1, "Total sum", &header_format)?;
    for (totals_row, (name, sum)) in (1_u32..).zip(totals) {
        totals_sheet.write_string(totals_row, 0, name)?;
        totals_sheet.write_number_with_format(totals_row, 1, *sum, &sum_format)?;
    }
    totals_sheet.autofit();

    let buffer = workbook.save_to_buffer()?;
    cli_tools_common::write_atomically(output_file, &buffer)
        .with_context(|| format!("Failed to write workbook: {}", output_file.display()))?;
    Ok(())
}

/// Items whose name does not start with any of the filter prefixes.
fn dj_items<'a>(items: &'a [VisaItem], filter_prefixes: &'a [String]) -> impl Iterator<Item = &'a VisaItem> {
    items.iter().filter(|item| {
        !filter_prefixes
            .iter()
            .any(|prefix| item.name.starts_with(prefix.as_str()))
    })
}

#[cfg(test)]
mod test_format_sum {
    use super::*;

    use cli_tools_common::assert_f64_eq;

    #[test]
    fn test_normal_value() {
        assert_f64_eq(format_sum("123,45").unwrap(), 123.45);
    }

    #[test]
    fn test_value_with_whitespace() {
        assert_f64_eq(format_sum("  678,90  ").unwrap(), 678.90);
    }

    #[test]
    fn test_invalid_format() {
        assert!(format_sum("invalid").is_err());
        assert!(format_sum("NaN").is_err());
        assert!(format_sum("inf").is_err());
        assert_f64_eq(format_sum("1\u{00a0}234,50").unwrap(), 1234.50);
    }

    #[test]
    fn test_large_number() {
        assert_f64_eq(format_sum("1234567,89").unwrap(), 1_234_567.89);
    }

    #[test]
    fn test_small_number() {
        assert_f64_eq(format_sum("0,01").unwrap(), 0.01);
    }

    #[test]
    fn test_number_with_many_decimal_places() {
        assert_f64_eq(format_sum("1,234567").unwrap(), 1.234_567);
    }

    #[test]
    fn test_negative_number() {
        assert_f64_eq(format_sum("-123,45").unwrap(), -123.45);
    }

    #[test]
    fn test_zero_value() {
        assert_f64_eq(format_sum("0").unwrap(), 0.0);
    }

    #[test]
    fn test_number_without_decimal() {
        assert_f64_eq(format_sum("1234").unwrap(), 1234.0);
    }

    #[test]
    fn test_number_with_thousand_space() {
        assert_f64_eq(format_sum("1 488,90").unwrap(), 1488.90);
    }
}

#[cfg(test)]
mod test_item_parse {
    use super::*;

    #[test]
    fn test_split_item_text() {
        let input = "25.05. Osto PAYPAL *THOMANN 35314369001                                 1 488,90";
        let (one, two, three) = split_item_text(input);
        assert_eq!(one, "25.05.");
        assert_eq!(two, "Osto PAYPAL *THOMANN 35314369001");
        assert_eq!(three, "1 488,90");

        let input = "14.06. Osto PAYPAL *BANDCAMP 4029357733                                     6,20";
        let (one, two, three) = split_item_text(input);
        assert_eq!(one, "14.06.");
        assert_eq!(two, "Osto PAYPAL *BANDCAMP 4029357733");
        assert_eq!(three, "6,20");

        let input = "30.05. Osto PAYPAL *NIKE COM 35314369001                                  443,44";
        let (one, two, three) = split_item_text(input);
        assert_eq!(one, "30.05.");
        assert_eq!(two, "Osto PAYPAL *NIKE COM 35314369001");
        assert_eq!(three, "443,44");
    }
}

#[cfg(test)]
mod test_clean_whitespaces {
    use super::*;

    #[test]
    fn removes_multiple_spaces() {
        assert_eq!(clean_whitespaces("hello    world"), "hello world");
    }

    #[test]
    fn removes_tabs_and_newlines() {
        assert_eq!(clean_whitespaces("hello\t\nworld"), "hello world");
    }

    #[test]
    fn handles_mixed_whitespace() {
        assert_eq!(clean_whitespaces("hello\r\n\t   world"), "hello world");
    }

    #[test]
    fn preserves_single_spaces() {
        assert_eq!(clean_whitespaces("hello world"), "hello world");
    }

    #[test]
    fn handles_empty_string() {
        assert_eq!(clean_whitespaces(""), "");
    }
}

#[cfg(test)]
mod test_format_name {
    use super::*;

    #[test]
    fn removes_osto_prefix() {
        let result = format_name("Osto STORE NAME");
        assert!(!result.contains("OSTO"));
        assert!(result.contains("STORE NAME"));
    }

    #[test]
    fn removes_tc_prefix() {
        let result = format_name("TC*STORE NAME");
        assert!(!result.contains("TC*"));
    }

    #[test]
    fn converts_to_uppercase() {
        let result = format_name("store name");
        assert_eq!(result, "STORE NAME");
    }

    #[test]
    fn replaces_special_characters_with_spaces() {
        let result = format_name("store*name/test_here");
        assert!(!result.contains('*'));
        assert!(!result.contains('/'));
        assert!(!result.contains('_'));
    }

    #[test]
    fn removes_brackets() {
        let result = format_name("STORE (NAME) [TEST]");
        assert!(!result.contains('('));
        assert!(!result.contains(')'));
        assert!(!result.contains('['));
        assert!(!result.contains(']'));
    }

    #[test]
    fn replaces_known_patterns() {
        let result = format_name("K-CITYMARKET STORE");
        assert_eq!(result, "K-MARKET");
    }

    #[test]
    fn handles_wolt() {
        let result = format_name("WOLT DELIVERY SERVICE");
        assert_eq!(result, "WOLT");
    }

    #[test]
    fn handles_itunes() {
        let result = format_name("ITUNES.COM/BILL");
        assert_eq!(result, "APPLE ITUNES");
    }

    #[test]
    fn removes_www_prefix() {
        let result = format_name("WWW.EXAMPLE.COM");
        assert!(!result.starts_with("WWW."));
    }

    #[test]
    fn handles_mobilepay() {
        let result = format_name("MOB.PAY TRANSACTION");
        assert!(result.starts_with("MOBILEPAY"));
    }
}

#[cfg(test)]
mod test_split_from_last_whitespaces {
    use super::*;

    #[test]
    fn splits_on_double_space() {
        let (before, after) = split_from_last_whitespaces("hello world  123");
        assert_eq!(before, "hello world");
        assert_eq!(after, "123");
    }

    #[test]
    fn handles_no_double_space() {
        let (before, after) = split_from_last_whitespaces("hello world");
        assert_eq!(before, "hello");
        assert_eq!(after, "world");
    }

    #[test]
    fn handles_multiple_double_spaces() {
        let (before, after) = split_from_last_whitespaces("one  two  three");
        assert_eq!(before, "one  two");
        assert_eq!(after, "three");
    }

    #[test]
    fn handles_empty_string() {
        let (before, after) = split_from_last_whitespaces("");
        assert_eq!(before, "");
        assert_eq!(after, "");
    }

    #[test]
    fn trims_whitespace_from_parts() {
        // Split at the final pair of spaces and trim whitespace from both parts.
        let (before, after) = split_from_last_whitespaces("hello  world");
        assert_eq!(before, "hello");
        assert_eq!(after, "world");
    }

    #[test]
    fn handles_trailing_double_space() {
        let (before, after) = split_from_last_whitespaces("hello  world  ");
        assert_eq!(before, "hello");
        assert_eq!(after, "world");
    }
}

#[cfg(test)]
mod test_visa_item {
    use super::*;

    #[test]
    fn finnish_sum_formats_correctly() {
        let item = VisaItem {
            date: Date::new(2024, 6, 15).expect("valid date"),
            name: "TEST".to_string(),
            sum: 123.45,
        };
        assert_eq!(item.finnish_sum(), "123,45");
    }

    #[test]
    fn finnish_sum_handles_whole_numbers() {
        let item = VisaItem {
            date: Date::new(2024, 6, 15).expect("valid date"),
            name: "TEST".to_string(),
            sum: 100.0,
        };
        assert_eq!(item.finnish_sum(), "100,00");
    }

    #[test]
    fn finnish_date_formats_correctly() {
        let item = VisaItem {
            date: Date::new(2024, 6, 15).expect("valid date"),
            name: "TEST".to_string(),
            sum: 10.0,
        };
        assert_eq!(item.finnish_date(), "2024.06.15");
    }

    #[test]
    fn display_formats_correctly() {
        let item = VisaItem {
            date: Date::new(2024, 1, 5).expect("valid date"),
            name: "STORE NAME".to_string(),
            sum: 99.99,
        };
        let display = format!("{item}");
        assert!(display.contains("2024.01.05"));
        assert!(display.contains("STORE NAME"));
        assert!(display.contains("99,99"));
    }

    #[test]
    fn ordering_by_date_then_name() {
        let item1 = VisaItem {
            date: Date::new(2024, 1, 1).expect("valid date"),
            name: "AAA".to_string(),
            sum: 10.0,
        };
        let item2 = VisaItem {
            date: Date::new(2024, 1, 1).expect("valid date"),
            name: "BBB".to_string(),
            sum: 20.0,
        };
        let item3 = VisaItem {
            date: Date::new(2024, 1, 2).expect("valid date"),
            name: "AAA".to_string(),
            sum: 30.0,
        };

        // Same date, different names: ordered by name
        assert!(item1 < item2);
        // Different dates: ordered by date first
        assert!(item1 < item3);
        assert!(item2 < item3);
    }

    #[test]
    fn partial_ord_matches_ord() {
        let item1 = VisaItem {
            date: Date::new(2024, 1, 1).expect("valid date"),
            name: "AAA".to_string(),
            sum: 10.0,
        };
        let item2 = VisaItem {
            date: Date::new(2024, 1, 2).expect("valid date"),
            name: "BBB".to_string(),
            sum: 20.0,
        };

        assert_eq!(item1.partial_cmp(&item2), Some(item1.cmp(&item2)));
    }
}

#[cfg(test)]
mod test_read_xml_file {
    use super::*;
    use std::path::Path;

    #[test]
    fn reads_sample_xml_file() {
        let path = Path::new("tests/fixtures/visa_sample.xml");
        let (lines, statement) = read_xml_file(path).unwrap();

        assert_eq!(statement, StatementMonth { year: 2024, month: 3 });
        assert_eq!(lines.len(), 8);

        // Check that lines contain expected transaction patterns
        assert!(lines[0].contains("05.02."));
        assert!(lines[0].contains("K-MARKET"));
        assert!(lines[0].contains("25,50"));
    }

    #[test]
    fn reads_year_transition_xml_file() {
        let path = Path::new("tests/fixtures/visa_year_transition.xml");
        let (lines, statement) = read_xml_file(path).unwrap();

        // The statement month comes from the invoicing period end date 20250101
        assert_eq!(statement, StatementMonth { year: 2025, month: 1 });
        assert_eq!(lines.len(), 6);

        // Check December and January transactions are present
        assert!(lines.iter().any(|line| line.contains("15.12.")));
        assert!(lines.iter().any(|line| line.contains("02.01.")));
    }

    #[test]
    fn handles_nonexistent_file() {
        let path = Path::new("tests/fixtures/nonexistent.xml");
        assert!(read_xml_file(path).is_err());
    }
}

#[cfg(test)]
mod test_extract_items {
    use super::*;

    #[test]
    fn extracts_items_from_raw_lines() {
        let lines = vec![
            "05.02. Osto K-MARKET KAMPPI HELSINKI                                        25,50".to_string(),
            "08.02. Osto ALEPA MANNERHEIMINTIE HELSINKI                                  12,95".to_string(),
        ];
        let statement = StatementMonth { year: 2024, month: 12 };

        let items = extract_items(&lines, statement).expect("should parse items");

        assert_eq!(items.len(), 2);
        assert_eq!(items[0].date, Date::new(2024, 2, 5).expect("valid date"));
        assert_eq!(items[0].name, "K-MARKET");
        assert!((items[0].sum - 25.50).abs() < 0.01);

        assert_eq!(items[1].date, Date::new(2024, 2, 8).expect("valid date"));
        assert_eq!(items[1].name, "ALEPA");
        assert!((items[1].sum - 12.95).abs() < 0.01);
    }

    #[test]
    fn handles_year_transition_december_to_january() {
        let lines = vec![
            "15.12. Osto K-MARKET KAMPPI HELSINKI                                        25,50".to_string(),
            "28.12. Osto WOLT HELSINKI                                                   18,90".to_string(),
            "02.01. Osto SPOTIFY AB STOCKHOLM                                             9,99".to_string(),
            "15.01. Osto ALEPA HELSINKI                                                  12,00".to_string(),
        ];
        // The statement period ends in January 2025
        let statement = StatementMonth { year: 2025, month: 1 };

        let items = extract_items(&lines, statement).expect("should parse items");

        assert_eq!(items.len(), 4);

        // December items should be assigned to previous year (2024)
        assert_eq!(items[0].date, Date::new(2024, 12, 15).expect("valid date"));
        assert_eq!(items[1].date, Date::new(2024, 12, 28).expect("valid date"));

        // January items should be assigned to the current year (2025)
        assert_eq!(items[2].date, Date::new(2025, 1, 2).expect("valid date"));
        assert_eq!(items[3].date, Date::new(2025, 1, 15).expect("valid date"));
    }

    #[test]
    fn no_year_transition_when_all_same_year() {
        let lines = vec![
            "05.02. Osto K-MARKET HELSINKI                                               25,50".to_string(),
            "15.02. Osto ALEPA HELSINKI                                                  12,95".to_string(),
            "28.02. Osto WOLT HELSINKI                                                   18,90".to_string(),
        ];
        let statement = StatementMonth { year: 2024, month: 12 };

        let items = extract_items(&lines, statement).expect("should parse items");

        assert_eq!(items.len(), 3);
        // All items should be in 2024
        for item in &items {
            assert_eq!(item.date.year(), 2024);
        }
    }

    #[test]
    fn handles_empty_lines() {
        let lines: Vec<String> = vec![];
        let statement = StatementMonth { year: 2024, month: 12 };

        let items = extract_items(&lines, statement).expect("should handle empty");

        assert_eq!(items, [] as [VisaItem; 0]);
    }
}

#[cfg(test)]
mod test_calculate_totals {
    use super::*;

    #[test]
    fn groups_by_name_and_sums() {
        let items = vec![
            VisaItem {
                date: Date::new(2024, 1, 1).expect("valid date"),
                name: "STORE A".to_string(),
                sum: 10.0,
            },
            VisaItem {
                date: Date::new(2024, 1, 2).expect("valid date"),
                name: "STORE A".to_string(),
                sum: 20.0,
            },
            VisaItem {
                date: Date::new(2024, 1, 3).expect("valid date"),
                name: "STORE B".to_string(),
                sum: 15.0,
            },
        ];

        let totals = calculate_totals_for_each_name(&items);

        assert_eq!(totals.len(), 2);
        // Should be sorted by sum descending
        assert_eq!(totals[0].0, "STORE A");
        assert!((totals[0].1 - 30.0).abs() < 0.01);
        assert_eq!(totals[1].0, "STORE B");
        assert!((totals[1].1 - 15.0).abs() < 0.01);
    }

    #[test]
    fn sorts_by_sum_descending() {
        let items = vec![
            VisaItem {
                date: Date::new(2024, 1, 1).expect("valid date"),
                name: "SMALL".to_string(),
                sum: 10.0,
            },
            VisaItem {
                date: Date::new(2024, 1, 2).expect("valid date"),
                name: "LARGE".to_string(),
                sum: 100.0,
            },
            VisaItem {
                date: Date::new(2024, 1, 3).expect("valid date"),
                name: "MEDIUM".to_string(),
                sum: 50.0,
            },
        ];

        let totals = calculate_totals_for_each_name(&items);

        assert_eq!(totals[0].0, "LARGE");
        assert_eq!(totals[1].0, "MEDIUM");
        assert_eq!(totals[2].0, "SMALL");
    }

    #[test]
    fn handles_empty_input() {
        let items: Vec<VisaItem> = vec![];
        let totals = calculate_totals_for_each_name(&items);
        assert_eq!(totals, [] as [(String, f64); 0]);
    }

    #[test]
    fn handles_single_item() {
        let items = vec![VisaItem {
            date: Date::new(2024, 1, 1).expect("valid date"),
            name: "ONLY".to_string(),
            sum: 42.0,
        }];

        let totals = calculate_totals_for_each_name(&items);

        assert_eq!(totals.len(), 1);
        assert_eq!(totals[0].0, "ONLY");
        assert!((totals[0].1 - 42.0).abs() < 0.01);
    }
}

#[cfg(test)]
mod test_integration_xml_parsing {
    use super::*;
    use std::path::Path;

    #[test]
    fn parses_sample_xml_end_to_end() {
        let path = Path::new("tests/fixtures/visa_sample.xml");
        let (lines, statement) = read_xml_file(path).unwrap();
        let items = extract_items(&lines, statement).expect("should parse items");

        assert_eq!(items.len(), 8);

        // Check specific items
        let k_market_items: Vec<_> = items.iter().filter(|item| item.name == "K-MARKET").collect();
        assert_eq!(k_market_items.len(), 1);
        assert!((k_market_items[0].sum - 25.50).abs() < 0.01);

        let wolt_items: Vec<_> = items.iter().filter(|item| item.name == "WOLT").collect();
        assert_eq!(wolt_items.len(), 1);
        assert!((wolt_items[0].sum - 18.90).abs() < 0.01);

        // Check name transformations
        assert_eq!(items.iter().filter(|item| item.name == "VERKKOKAUPPA.COM").count(), 1);

        assert_eq!(items.iter().filter(|item| item.name == "APPLE ITUNES").count(), 1);

        assert_eq!(items.iter().filter(|item| item.name == "PAYPAL BANDCAMP").count(), 1);
    }

    #[test]
    fn parses_year_transition_xml_end_to_end() {
        let path = Path::new("tests/fixtures/visa_year_transition.xml");
        let (lines, statement) = read_xml_file(path).unwrap();
        let items = extract_items(&lines, statement).expect("should parse items");

        assert_eq!(items.len(), 6);

        // Check that December items got previous year
        let december_items: Vec<_> = items.iter().filter(|item| item.date.month() == 12).collect();
        assert_eq!(december_items.len(), 3);
        for item in december_items {
            assert_eq!(item.date.year(), 2024);
        }

        // Check that January items got current year
        let january_items: Vec<_> = items.iter().filter(|item| item.date.month() == 1).collect();
        assert_eq!(january_items.len(), 3);
        for item in january_items {
            assert_eq!(item.date.year(), 2025);
        }
    }

    #[test]
    fn december_purchases_in_a_january_statement_belong_to_the_previous_year() {
        let fixture = std::fs::read_to_string("tests/fixtures/visa_year_transition.xml").expect("fixture");
        let without_january = fixture
            .lines()
            .filter(|line| {
                !line.contains("<SpecificationFreeText>0") && !line.contains("<SpecificationFreeText>15.01.")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("december_only.xml");
        std::fs::write(&path, without_january).expect("write");

        let (lines, statement) = read_xml_file(&path).unwrap();
        let items = extract_items(&lines, statement).expect("should parse items");

        assert_eq!(items.len(), 3);
        for item in &items {
            assert_eq!((item.date.year(), item.date.month()), (2024, 12), "{item}");
        }
    }

    #[test]
    fn calculates_correct_totals_from_sample() {
        let path = Path::new("tests/fixtures/visa_sample.xml");
        let (lines, statement) = read_xml_file(path).unwrap();
        let items = extract_items(&lines, statement).expect("should parse items");
        let totals = calculate_totals_for_each_name(&items);

        // Total sum should match the expected value
        let total_sum: f64 = items.iter().map(|item| item.sum).sum();
        assert!((total_sum - 261.83).abs() < 0.01);

        // Check that totals are sorted descending by sum
        for window in totals.windows(2) {
            assert!(window[0].1 >= window[1].1);
        }
    }
}

#[cfg(test)]
mod test_get_xml_files {
    use super::*;
    use std::path::Path;

    #[test]
    fn finds_xml_files_in_fixtures_directory() {
        let files = get_xml_files(Path::new("tests/fixtures"));

        assert!(files.len() >= 2);
        assert!(
            files
                .iter()
                .all(|path| path.extension().is_some_and(|ext| ext == "xml"))
        );
    }

    #[test]
    fn returns_empty_for_nonexistent_directory() {
        let files = get_xml_files(Path::new("tests/nonexistent"));

        assert_eq!(files, [] as [PathBuf; 0]);
    }

    #[test]
    fn returns_sorted_files() {
        let files = get_xml_files(Path::new("tests/fixtures"));

        let file_names: Vec<_> = files
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().to_lowercase())
            .collect();

        let mut sorted = file_names.clone();
        sorted.sort();
        assert_eq!(file_names, sorted);
    }
}

#[cfg(test)]
mod test_get_xml_file_list {
    use super::*;

    #[test]
    fn handles_single_xml_file() {
        let path = PathBuf::from("tests/fixtures/visa_sample.xml");
        let result = get_xml_file_list(&path);

        assert!(result.is_ok());
        let (root, files) = result.unwrap();
        assert_eq!(files.len(), 1);
        assert!(root.ends_with("fixtures"));
    }

    #[test]
    fn handles_directory() {
        let path = PathBuf::from("tests/fixtures");
        let result = get_xml_file_list(&path);

        assert!(result.is_ok());
        let (root, files) = result.unwrap();
        assert!(files.len() >= 2);
        assert_eq!(root, path);
    }

    #[test]
    fn rejects_non_xml_file() {
        let path = PathBuf::from("Cargo.toml");
        let result = get_xml_file_list(&path);

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not an XML file"));
    }
}

#[cfg(test)]
mod test_format_name_comprehensive {
    use super::*;

    #[test]
    fn removes_osto_prefix_with_space() {
        assert_eq!(format_name("Osto K-MARKET HELSINKI"), "K-MARKET");
    }

    #[test]
    fn removes_tc_star_prefix() {
        assert_eq!(format_name("TC*VERKKOKAUPPA.COM"), "VERKKOKAUPPA.COM");
    }

    #[test]
    fn replaces_star_with_space() {
        assert_eq!(format_name("PAYPAL*BANDCAMP"), "PAYPAL BANDCAMP");
    }

    #[test]
    fn replaces_slash_with_space() {
        assert_eq!(format_name("APPLE/ITUNES"), "APPLE ITUNES");
    }

    #[test]
    fn replaces_underscore_with_space() {
        assert_eq!(format_name("SOME_STORE_NAME"), "SOME STORE NAME");
    }

    #[test]
    fn removes_square_brackets() {
        assert_eq!(format_name("STORE [CODE]"), "STORE CODE");
    }

    #[test]
    fn removes_parentheses() {
        assert_eq!(format_name("STORE (LOCATION)"), "STORE LOCATION");
    }

    #[test]
    fn removes_curly_braces() {
        assert_eq!(format_name("STORE {INFO}"), "STORE INFO");
    }

    #[test]
    fn converts_to_uppercase() {
        assert_eq!(format_name("lowercase store"), "LOWERCASE STORE");
    }

    #[test]
    fn trims_whitespace() {
        assert_eq!(format_name("  STORE NAME  "), "STORE NAME");
    }

    #[test]
    fn collapses_multiple_spaces() {
        assert_eq!(format_name("STORE    NAME"), "STORE NAME");
    }

    #[test]
    fn replaces_known_pattern_4029357733() {
        assert_eq!(format_name("PAYPAL 4029357733"), "PAYPAL");
    }

    #[test]
    fn replaces_known_pattern_35314369001() {
        assert_eq!(format_name("STEAM 35314369001"), "STEAM");
    }

    #[test]
    fn replaces_dri_pattern() {
        // " DRI " is replaced with a single space so adjacent words stay separated.
        assert_eq!(format_name("STORE DRI NAME"), "STORE NAME");
    }

    #[test]
    fn replaces_vfi_pattern() {
        assert_eq!(format_name("VFI STORE NAME"), "STORE NAME");
    }

    #[test]
    fn replaces_contains_epassi() {
        assert_eq!(format_name("PTL*EPASSI ESPOO"), "EPASSI");
    }

    #[test]
    fn replaces_contains_finnair() {
        assert_eq!(format_name("FINNAIR PLUS SHOP"), "FINNAIR");
    }

    #[test]
    fn replaces_contains_itunes() {
        assert_eq!(format_name("APPLE.COM/BILL ITUNES.COM"), "APPLE ITUNES");
    }

    #[test]
    fn replaces_contains_k_citymarket() {
        assert_eq!(format_name("K-CITYMARKET KAMPPI"), "K-MARKET");
    }

    #[test]
    fn replaces_contains_verkkokauppa() {
        assert_eq!(format_name("TC*VERKKOKAUPPA.COM OY"), "VERKKOKAUPPA.COM");
    }

    #[test]
    fn replaces_contains_wolt() {
        assert_eq!(format_name("WOLT OY FINLAND"), "WOLT");
    }

    #[test]
    fn replaces_start_www() {
        assert_eq!(format_name("WWW.EXAMPLE.COM"), "EXAMPLE.COM");
    }

    #[test]
    fn replaces_start_mobpay() {
        assert_eq!(format_name("MOB.PAY STORE"), "MOBILEPAY STORE");
    }

    #[test]
    fn replaces_start_chf_space() {
        assert_eq!(format_name("CHF STORE"), "STORE");
    }

    #[test]
    fn replaces_start_alepa() {
        assert_eq!(format_name("ALEPA KAMPPI HELSINKI"), "ALEPA");
    }

    #[test]
    fn replaces_start_stockmann() {
        assert_eq!(format_name("STOCKMANN HELSINKI CENTER"), "STOCKMANN");
    }

    #[test]
    fn replaces_start_paypal_bandcamp() {
        assert_eq!(format_name("PAYPAL BANDCAMP SAN FRANCISCO"), "PAYPAL BANDCAMP");
    }

    #[test]
    fn replaces_start_paypal_beatport() {
        assert_eq!(format_name("PAYPAL BEATPORT BERLIN"), "PAYPAL BEATPORT");
    }

    #[test]
    fn replaces_start_paypal_djcity() {
        assert_eq!(format_name("PAYPAL DJCITY USA"), "PAYPAL DJCITY");
    }

    #[test]
    fn replaces_start_paypal_dropbox() {
        assert_eq!(format_name("PAYPAL DROPBOX PREMIUM"), "PAYPAL DROPBOX");
    }

    #[test]
    fn replaces_start_paypal_patreon() {
        assert_eq!(format_name("PAYPAL PATREON MEMBERSH"), "PAYPAL PATREON");
    }

    #[test]
    fn replaces_start_hertz() {
        assert_eq!(format_name("HERTZ RENTAL CAR HELSINKI"), "HERTZ");
    }

    #[test]
    fn replaces_start_beamhill() {
        assert_eq!(format_name("BEAMHILL OY HELSINKI"), "BEAMHILL");
    }

    #[test]
    fn replaces_start_k_market() {
        assert_eq!(format_name("K-MARKET KAMPPI HELSINKI"), "K-MARKET");
    }

    #[test]
    fn replaces_chatgpt_subscription() {
        assert_eq!(
            format_name("CHATGPT SUBSCRIPTION HTTPSOPENAI.C"),
            "CHATGPT SUBSCRIPTION OPENAI.COM"
        );
    }

    #[test]
    fn replaces_levistrauss() {
        assert_eq!(format_name("STORE LEVISTRAUSS JEANS"), "STORE LEVIS JEANS");
    }

    #[test]
    fn replaces_dotcomfi() {
        assert_eq!(format_name("STORE.COMFI"), "STORE.COM");
    }
}

#[cfg(test)]
mod test_split_item_text {
    use super::*;

    #[test]
    fn splits_standard_format() {
        let (date, name, sum) = split_item_text("05.02. Osto K-MARKET HELSINKI  25,50");
        assert_eq!(date, "05.02.");
        assert_eq!(name, "Osto K-MARKET HELSINKI");
        assert_eq!(sum, "25,50");
    }

    #[test]
    fn handles_large_sum() {
        let (date, name, sum) = split_item_text("30.12. Osto LUNDIA OY HELSINKI  1 735,50");
        assert_eq!(date, "30.12.");
        assert!(name.contains("LUNDIA"));
        assert_eq!(sum, "1 735,50");
    }

    #[test]
    fn handles_single_digit_day() {
        let (date, name, sum) = split_item_text("05.02. Osto STORE  9,99");
        assert_eq!(date, "05.02.");
        assert!(name.contains("STORE"));
        assert_eq!(sum, "9,99");
    }

    #[test]
    fn handles_empty_string() {
        let (date, name, sum) = split_item_text("");
        assert_eq!(date, "");
        assert_eq!(name, "");
        assert_eq!(sum, "");
    }

    #[test]
    fn handles_no_double_space() {
        let (date, name, sum) = split_item_text("05.02. NoDoubleSpace");
        assert_eq!(date, "05.02.");
        // Without double space, the whole remainder goes to name
        assert!(name.is_empty() || sum.is_empty() || name.contains("NoDoubleSpace") || sum.contains("NoDoubleSpace"));
    }
}

#[cfg(test)]
mod test_visa_item_serialize {
    use super::*;

    #[test]
    fn serializes_to_correct_json() {
        let item = VisaItem {
            date: Date::new(2024, 6, 15).expect("valid date"),
            name: "TEST STORE".to_string(),
            sum: 123.45,
        };

        let json = serde_json::to_string(&item).expect("should serialize");
        assert!(json.contains("Date"));
        assert!(json.contains("Name"));
        assert!(json.contains("Sum"));
        assert!(json.contains("2024.06.15"));
        assert!(json.contains("TEST STORE"));
        assert!(json.contains("123,45"));
    }
}

#[cfg(test)]
mod test_visa_item_ordering_comprehensive {
    use super::*;

    #[test]
    fn orders_by_date_first() {
        let item1 = VisaItem {
            date: Date::new(2024, 1, 1).expect("valid date"),
            name: "ZZZ".to_string(),
            sum: 999.99,
        };
        let item2 = VisaItem {
            date: Date::new(2024, 1, 2).expect("valid date"),
            name: "AAA".to_string(),
            sum: 1.00,
        };

        assert!(item1 < item2);
    }

    #[test]
    fn orders_by_name_when_date_equal() {
        let item1 = VisaItem {
            date: Date::new(2024, 1, 1).expect("valid date"),
            name: "AAA".to_string(),
            sum: 999.99,
        };
        let item2 = VisaItem {
            date: Date::new(2024, 1, 1).expect("valid date"),
            name: "ZZZ".to_string(),
            sum: 1.00,
        };

        assert!(item1 < item2);
    }

    #[test]
    fn orders_by_sum_when_date_and_name_equal() {
        let item1 = VisaItem {
            date: Date::new(2024, 1, 1).expect("valid date"),
            name: "SAME".to_string(),
            sum: 10.00,
        };
        let item2 = VisaItem {
            date: Date::new(2024, 1, 1).expect("valid date"),
            name: "SAME".to_string(),
            sum: 20.00,
        };

        assert!(item1 < item2);
    }

    #[test]
    fn equal_items_are_equal() {
        let item1 = VisaItem {
            date: Date::new(2024, 1, 1).expect("valid date"),
            name: "SAME".to_string(),
            sum: 10.00,
        };
        let item2 = VisaItem {
            date: Date::new(2024, 1, 1).expect("valid date"),
            name: "SAME".to_string(),
            sum: 10.00,
        };

        assert_eq!(item1.cmp(&item2), Ordering::Equal);
    }
}

#[cfg(test)]
mod test_extract_items_edge_cases {
    use super::*;

    #[test]
    fn handles_single_digit_day_and_month() {
        let lines = vec!["05.02. Osto STORE  10,00".to_string()];
        let statement = StatementMonth { year: 2024, month: 12 };

        let items = extract_items(&lines, statement).expect("should parse");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].date.day(), 5);
        assert_eq!(items[0].date.month(), 2);
    }

    #[test]
    fn handles_double_digit_day_and_month() {
        let lines = vec!["15.12. Osto STORE  10,00".to_string()];
        let statement = StatementMonth { year: 2024, month: 12 };

        let items = extract_items(&lines, statement).expect("should parse");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].date.day(), 15);
        assert_eq!(items[0].date.month(), 12);
    }

    #[test]
    fn returns_error_for_invalid_date_format() {
        let lines = vec!["invalid date format  10,00".to_string()];
        let statement = StatementMonth { year: 2024, month: 12 };

        let result = extract_items(&lines, statement);
        assert!(result.is_err());
    }

    #[test]
    fn returns_error_for_invalid_sum() {
        let lines = vec!["05.02. Osto STORE  not_a_number".to_string()];
        let statement = StatementMonth { year: 2024, month: 12 };

        let result = extract_items(&lines, statement);
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod test_clean_whitespaces_comprehensive {
    use super::*;

    #[test]
    fn replaces_tabs() {
        assert_eq!(clean_whitespaces("hello\tworld"), "hello world");
    }

    #[test]
    fn replaces_newlines() {
        assert_eq!(clean_whitespaces("hello\nworld"), "hello world");
    }

    #[test]
    fn replaces_carriage_returns() {
        assert_eq!(clean_whitespaces("hello\rworld"), "hello world");
    }

    #[test]
    fn collapses_multiple_whitespaces() {
        assert_eq!(clean_whitespaces("hello     world"), "hello world");
    }

    #[test]
    fn handles_mixed_whitespace() {
        assert_eq!(clean_whitespaces("hello\t\n\r  world"), "hello world");
    }

    #[test]
    fn preserves_single_spaces() {
        assert_eq!(clean_whitespaces("hello world"), "hello world");
    }
}

#[cfg(test)]
mod test_filter_prefixes {
    use super::*;

    fn item(name: &str) -> VisaItem {
        VisaItem {
            date: Date::new(2024, 3, 1).expect("valid date"),
            name: name.to_string(),
            sum: 10.0,
        }
    }

    #[test]
    fn filter_prefixes_contains_common_items() {
        assert!(DEFAULT_FILTER_PREFIXES.contains(&"WOLT"));
        assert!(DEFAULT_FILTER_PREFIXES.contains(&"ALEPA"));
        assert!(DEFAULT_FILTER_PREFIXES.contains(&"K-MARKET"));
        assert!(DEFAULT_FILTER_PREFIXES.contains(&"STOCKMANN"));
        assert!(DEFAULT_FILTER_PREFIXES.contains(&"EPASSI"));
    }

    #[test]
    fn filter_prefixes_is_not_empty() {
        assert_ne!(DEFAULT_FILTER_PREFIXES.as_slice(), [] as [&str; 0]);
        assert!(DEFAULT_FILTER_PREFIXES.len() > 50);
    }

    #[test]
    fn dj_items_leaves_out_names_starting_with_a_prefix() {
        let items = [item("WOLT HELSINKI"), item("BEATPORT"), item("K-MARKET KALLIO")];
        let prefixes = ["WOLT".to_string(), "K-MARKET".to_string()];

        let names: Vec<&str> = dj_items(&items, &prefixes).map(|item| item.name.as_str()).collect();

        assert_eq!(names, vec!["BEATPORT"]);
    }

    #[test]
    fn dj_items_keeps_everything_without_prefixes() {
        let items = [item("WOLT"), item("BEATPORT")];

        assert_eq!(dj_items(&items, &[]).count(), 2);
    }

    #[test]
    fn dj_items_matches_only_at_the_start_of_the_name() {
        let items = [item("PAYPAL WOLT")];

        assert_eq!(dj_items(&items, &["WOLT".to_string()]).count(), 1);
    }
}

#[cfg(test)]
mod test_regex_patterns {
    use super::*;

    #[test]
    fn re_brackets_matches_square_brackets() {
        assert!(RE_BRACKETS.is_match("[test]"));
    }

    #[test]
    fn re_brackets_matches_parentheses() {
        assert!(RE_BRACKETS.is_match("(test)"));
    }

    #[test]
    fn re_brackets_matches_curly_braces() {
        assert!(RE_BRACKETS.is_match("{test}"));
    }

    #[test]
    fn re_separators_matches_newline() {
        assert!(RE_SEPARATORS.is_match("\n"));
    }

    #[test]
    fn re_separators_matches_tab() {
        assert!(RE_SEPARATORS.is_match("\t"));
    }

    #[test]
    fn re_separators_matches_carriage_return() {
        assert!(RE_SEPARATORS.is_match("\r"));
    }

    #[test]
    fn re_whitespace_matches_multiple_spaces() {
        assert!(RE_WHITESPACE.is_match("  "));
        assert!(RE_WHITESPACE.is_match("   "));
    }

    #[test]
    fn re_whitespace_does_not_match_single_space() {
        assert!(!RE_WHITESPACE.is_match(" "));
    }

    #[test]
    fn re_item_date_matches_date_format() {
        assert!(RE_ITEM_DATE.is_match("05.02.Some text"));
        assert!(RE_ITEM_DATE.is_match("15.12.Another text"));
    }

    #[test]
    fn re_item_date_does_not_match_without_date() {
        assert!(!RE_ITEM_DATE.is_match("Some text without date"));
    }
}

#[cfg(test)]
mod test_replace_pairs {
    use super::*;

    #[test]
    fn replace_pairs_has_expected_entries() {
        assert!(REPLACE_PAIRS.iter().any(|(pattern, _)| *pattern == "4029357733"));
        assert!(REPLACE_PAIRS.iter().any(|(pattern, _)| *pattern == " - "));
        assert!(REPLACE_PAIRS.iter().any(|(pattern, _)| *pattern == " DRI "));
        assert!(REPLACE_PAIRS.iter().any(|(pattern, _)| *pattern == "VFI "));
    }

    #[test]
    fn replace_start_pairs_has_expected_entries() {
        assert!(REPLACE_START_PAIRS.iter().any(|(pattern, _)| *pattern == "WWW."));
        assert!(REPLACE_START_PAIRS.iter().any(|(pattern, _)| *pattern == "MOB.PAY"));
    }

    #[test]
    fn replace_contains_has_expected_entries() {
        assert!(REPLACE_CONTAINS.iter().any(|(pattern, _)| *pattern == "EPASSI"));
        assert!(REPLACE_CONTAINS.iter().any(|(pattern, _)| *pattern == "WOLT"));
        assert!(REPLACE_CONTAINS.iter().any(|(pattern, _)| *pattern == "ITUNES.COM"));
    }

    #[test]
    fn replace_start_has_expected_entries() {
        assert!(REPLACE_START.contains(&"ALEPA"));
        assert!(REPLACE_START.contains(&"K-MARKET"));
        assert!(REPLACE_START.contains(&"STOCKMANN"));
        assert!(REPLACE_START.contains(&"PAYPAL BANDCAMP"));
    }
}

#[cfg(test)]
mod test_parse_files {
    use super::*;
    use cli_tools_common::test_support::TempTree;

    #[test]
    fn parses_the_same_items_when_fixture_is_on_one_line() {
        let tree = TempTree::new();
        let fixture = fixture_directory().join("visa_year_transition.xml");
        let compact = std::fs::read_to_string(&fixture)
            .unwrap()
            .lines()
            .map(str::trim)
            .collect::<String>();
        let compact_path = tree.file_with("statements/compact.xml", compact);

        let expected = parse_files(&fixture_directory(), vec![fixture], false).unwrap();
        assert_eq!(expected.len(), 6);
        assert_eq!(parse_files(tree.path(), vec![compact_path], false).unwrap(), expected);
    }

    #[test]
    fn reads_multiline_latin9_fields_without_losing_the_amount_separator() {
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

        let items = parse_files(tree.path(), vec![path], false).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].date, Date::constant(2023, 12, 31));
        assert_eq!(items[0].name, "KÄFÉ & €URO ÖY");
        assert_eq!(items[0].finnish_sum(), "1488,90");
    }

    #[test]
    fn reads_undeclared_utf8_without_double_decoding_entities() {
        let tree = TempTree::new();
        let path = tree.file_with(
            "utf8.xml",
            "<Finvoice>\n  <SpecificationFreeText>05.02. Osto Käfé &amp;amp; Co  2,50</SpecificationFreeText>\n</Finvoice>",
        );

        let items = parse_files(tree.path(), vec![path], false).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "KÄFÉ &AMP; CO");
    }

    /// Absolute path to the fixture directory, so a test does not depend on the working directory.
    fn fixture_directory() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures")
    }

    #[test]
    fn collects_and_sorts_the_items_of_every_file() {
        let root = fixture_directory();
        let files = vec![root.join("visa_year_transition.xml"), root.join("visa_sample.xml")];

        let items = parse_files(&root, files, false).expect("the fixtures should parse");

        assert!(
            items.len() > 8,
            "both fixtures should contribute items: {}",
            items.len()
        );
        assert!(
            items.windows(2).all(|pair| pair[0] <= pair[1]),
            "parse_files should return the items sorted"
        );
    }

    #[test]
    fn verbose_output_does_not_change_the_items() {
        let root = fixture_directory();
        let file = vec![root.join("visa_sample.xml")];

        let quiet = parse_files(&root, file.clone(), false).expect("the fixture should parse");
        let verbose = parse_files(&root, file, true).expect("the fixture should parse");

        assert_eq!(quiet, verbose);
    }

    #[test]
    fn a_file_without_transactions_contributes_nothing() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let empty = directory.path().join("empty.xml");
        std::fs::write(&empty, "<Finvoice></Finvoice>\n").expect("file should be written");

        let items = parse_files(directory.path(), vec![empty], false).expect("an empty file should parse");

        assert_eq!(items, [] as [VisaItem; 0]);
    }
}

#[cfg(test)]
mod test_write_to_csv {
    use super::*;

    fn items() -> Vec<VisaItem> {
        vec![
            VisaItem {
                date: Date::new(2024, 1, 5).expect("valid date"),
                name: "K-MARKET".to_string(),
                sum: 25.5,
            },
            VisaItem {
                date: Date::new(2024, 2, 17).expect("valid date"),
                name: "WOLT".to_string(),
                sum: 18.9,
            },
        ]
    }

    #[test]
    fn writes_a_header_and_one_row_per_item() {
        let directory = tempfile::TempDir::new().expect("temporary directory");

        write_to_csv(&items(), &directory.path().join("VISA.csv")).expect("the csv should be written");

        let content = std::fs::read_to_string(directory.path().join("VISA.csv")).expect("the csv should exist");
        assert_eq!(
            content,
            "Date,Name,Sum\n2024.01.05,K-MARKET,25.50\n2024.02.17,WOLT,18.90\n"
        );
    }

    #[test]
    fn an_output_path_naming_a_csv_file_is_used_as_it_is() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let output = directory.path().join("purchases.CSV");

        write_to_csv(&items(), &output).expect("the csv should be written");

        assert!(output.exists(), "the given file name should be used");
        assert!(!directory.path().join("VISA.csv").exists());
    }

    #[test]
    fn an_existing_file_is_replaced_rather_than_appended_to() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let output = directory.path().join("VISA.csv");
        std::fs::write(&output, "stale content that must not survive\n").expect("file should be written");

        write_to_csv(&items(), &directory.path().join("VISA.csv")).expect("the csv should be written");

        let content = std::fs::read_to_string(&output).expect("the csv should exist");
        assert!(!content.contains("stale"));
        assert_eq!(content.lines().count(), 3);
    }

    #[test]
    fn no_items_writes_only_the_header() {
        let directory = tempfile::TempDir::new().expect("temporary directory");

        write_to_csv(&[], &directory.path().join("VISA.csv")).expect("the csv should be written");

        let content = std::fs::read_to_string(directory.path().join("VISA.csv")).expect("the csv should exist");
        assert_eq!(content, "Date,Name,Sum\n");
    }

    #[test]
    fn quotes_csv_names_containing_commas_or_quotes() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let item = VisaItem {
            date: Date::constant(2024, 2, 5),
            name: "CAFE, \"HELSINKI\"".to_string(),
            sum: 12.5,
        };
        write_to_csv(&[item], &directory.path().join("VISA.csv")).expect("csv should be written");
        let content = std::fs::read_to_string(directory.path().join("VISA.csv")).expect("read csv");
        assert_eq!(content, "Date,Name,Sum\n2024.02.05,\"CAFE, \"\"HELSINKI\"\"\",12.50\n");
    }
}

#[cfg(test)]
mod test_write_to_excel {
    use super::*;

    fn items() -> Vec<VisaItem> {
        vec![
            VisaItem {
                date: Date::new(2024, 1, 5).expect("valid date"),
                name: "K-MARKET".to_string(),
                sum: 25.5,
            },
            VisaItem {
                date: Date::new(2024, 2, 17).expect("valid date"),
                name: "WOLT".to_string(),
                sum: 18.9,
            },
        ]
    }

    #[test]
    fn writes_a_workbook_for_the_items_and_the_totals() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let totals = calculate_totals_for_each_name(&items());

        write_to_excel(&items(), &totals, &[], &directory.path().join("VISA.xlsx"))
            .expect("the workbook should be written");

        let output = directory.path().join("VISA.xlsx");
        let size = std::fs::metadata(&output).expect("the workbook should exist").len();
        // The writer produces a zip container, so any real workbook is well over a few hundred bytes.
        assert!(size > 1000, "the workbook looks empty at {size} bytes");
    }

    #[test]
    fn an_output_path_naming_an_xlsx_file_is_used_as_it_is() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let output = directory.path().join("purchases.xlsx");

        write_to_excel(&items(), &[], &[], &output).expect("the workbook should be written");

        assert!(output.exists(), "the given file name should be used");
        assert!(!directory.path().join("VISA.xlsx").exists());
    }

    #[test]
    fn no_items_is_an_error_because_the_sheet_needs_a_first_date() {
        let directory = tempfile::TempDir::new().expect("temporary directory");

        let error = write_to_excel(&[], &[], &[], &directory.path().join("VISA.xlsx"))
            .expect_err("an empty workbook should fail");

        assert!(error.to_string().contains("without items"));
    }

    #[test]
    fn dj_and_totals_sheets_store_numeric_cells_with_ooxml_dot_format() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let totals = calculate_totals_for_each_name(&items());

        write_to_excel(&items(), &totals, &[], &directory.path().join("VISA.xlsx"))
            .expect("workbook should be written");
        let output = directory.path().join("VISA.xlsx");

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

        let styles = read_entry("xl/styles.xml");
        assert!(
            styles.contains("formatCode=\"0.00\"") || styles.contains("numFmtId=\"2\""),
            "styles.xml should use OOXML 0.00 numeric format, got: {styles}"
        );
        assert!(
            !styles.contains("formatCode=\"0,00\""),
            "invalid 0,00 format code must not appear: {styles}"
        );

        let dj_xml = read_entry("xl/worksheets/sheet2.xml");
        assert!(
            dj_xml.contains("<v>25.5</v>") && !dj_xml.contains("t=\"s\"><v>25.5</v>"),
            "DJ sheet should store numeric values, got: {dj_xml}"
        );
        let totals_xml = read_entry("xl/worksheets/sheet3.xml");
        assert!(
            totals_xml.contains("<v>25.5</v>") && !totals_xml.contains("t=\"s\"><v>25.5</v>"),
            "TOTALS sheet should store numeric values, got: {totals_xml}"
        );
    }
}

#[cfg(test)]
mod test_visa_parse {
    use super::*;

    /// Config for the fixture directory, writing into the given output directory.
    fn config(output: &Path, print: bool) -> Config {
        Config {
            input_path: Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures"),
            output_path: output.to_path_buf(),
            print,
            number: 3,
            verbose: false,
            filter_prefixes: Vec::new(),
        }
    }

    #[test]
    fn writes_both_reports_for_the_fixture_directory() {
        let directory = tempfile::TempDir::new().expect("temporary directory");

        visa_parse(&config(directory.path(), false)).expect("the fixtures should parse");

        let csv = std::fs::read_to_string(directory.path().join("VISA.csv")).expect("the csv should exist");
        assert!(csv.starts_with("Date,Name,Sum\n"));
        assert!(csv.lines().count() > 9, "every fixture item should be a row: {csv}");
        assert!(directory.path().join("VISA.xlsx").exists(), "the workbook should exist");
    }

    #[test]
    fn print_mode_writes_no_files() {
        let directory = tempfile::TempDir::new().expect("temporary directory");

        visa_parse(&config(directory.path(), true)).expect("the fixtures should parse");

        assert!(!directory.path().join("VISA.csv").exists());
        assert!(!directory.path().join("VISA.xlsx").exists());
    }

    #[test]
    fn verbose_mode_prints_the_totals_and_still_writes() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let mut config = config(directory.path(), false);
        config.verbose = true;

        visa_parse(&config).expect("the fixtures should parse");

        assert!(directory.path().join("VISA.csv").exists());
    }

    #[test]
    fn a_directory_without_xml_files_is_an_error() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let config = Config {
            input_path: directory.path().to_path_buf(),
            output_path: directory.path().to_path_buf(),
            print: true,
            number: 3,
            verbose: false,
            filter_prefixes: Vec::new(),
        };

        let error = visa_parse(&config).expect_err("an empty directory should fail");

        assert!(error.to_string().contains("No XML files to parse"));
    }
}

#[cfg(test)]
mod test_print_statistics {
    use super::*;

    fn items() -> Vec<VisaItem> {
        vec![
            VisaItem {
                date: Date::new(2024, 1, 5).expect("valid date"),
                name: "K-MARKET".to_string(),
                sum: 25.5,
            },
            VisaItem {
                date: Date::new(2024, 2, 17).expect("valid date"),
                name: "WOLT".to_string(),
                sum: 18.9,
            },
        ]
    }

    #[test]
    fn reports_the_totals_without_panicking() {
        let items = items();
        let totals = calculate_totals_for_each_name(&items);

        print_statistics(&items, &totals, 1, false, 3);
        print_statistics(&items, &totals, 2, true, 3);
    }

    #[test]
    fn asking_for_more_totals_than_exist_is_not_an_error() {
        let items = items();
        let totals = calculate_totals_for_each_name(&items);

        print_statistics(&items, &totals, 1, true, 100);
    }

    #[test]
    fn no_items_reports_a_zero_average() {
        print_statistics(&[], &[], 1, true, 3);
    }
}

#[cfg(test)]
mod test_space_grouped_thousand_sums {
    use cli_tools_common::assert_f64_eq;

    use super::*;

    #[test]
    fn splits_long_merchant_with_single_space_before_thousand_grouped_sum() {
        let (date, name, sum) = split_item_text("25.05. Osto VERY LONG MERCHANT NAME HELSINKI 1 488,90");
        assert_eq!(date, "25.05.");
        assert_eq!(name, "Osto VERY LONG MERCHANT NAME HELSINKI");
        assert_eq!(sum, "1 488,90");

        let items = extract_items(
            &["25.05. Osto VERY LONG MERCHANT NAME HELSINKI 1 488,90".to_string()],
            StatementMonth { year: 2026, month: 6 },
        )
        .expect("item should parse");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "VERY LONG MERCHANT NAME HELSINKI");
        assert_f64_eq(items[0].sum, 1488.90);
    }

    #[test]
    fn splits_tab_negative_and_million_grouped_sums() {
        let (date, name, sum) = split_item_text("25.05. Osto VERY LONG MERCHANT NAME HELSINKI\t1 488,90");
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
    fn parses_narrow_no_break_space_grouped_amounts_from_xml() {
        let xml_content = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<Finvoice>\n",
            "  <InvoiceDetails>\n",
            "    <InvoiceDate Format=\"CCYYMMDD\">20260301</InvoiceDate>\n",
            "  </InvoiceDetails>\n",
            "  <SpecificationDetails>\n",
            "    <SpecificationFreeText>05.02. Osto CAFE  1&#x202F;234,56</SpecificationFreeText>\n",
            "    <SpecificationFreeText>06.02. Hyvitys REFUND  -1&#x202F;234&#x202F;567,89</SpecificationFreeText>\n",
            "  </SpecificationDetails>\n",
            "</Finvoice>\n",
        );
        let directory = tempfile::TempDir::new().unwrap();
        let xml_path = directory.path().join("statement.xml");
        std::fs::write(&xml_path, xml_content).unwrap();

        let items = parse_files(directory.path(), vec![xml_path], false).expect("XML statement should parse");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "CAFE");
        assert_f64_eq(items[0].sum, 1234.56);
        assert_eq!(items[1].name, "HYVITYS REFUND");
        assert_f64_eq(items[1].sum, -1_234_567.89);
    }
}

#[cfg(test)]
mod test_visa_item_equality {
    use super::*;

    #[test]
    fn partial_eq_compares_date_name_and_sum() {
        let base = VisaItem {
            date: Date::constant(2025, 3, 10),
            name: "STORE".to_string(),
            sum: 12.50,
        };
        assert_eq!(base, base.clone());
        assert_ne!(
            base,
            VisaItem {
                date: Date::constant(2025, 3, 11),
                ..base.clone()
            }
        );
        assert_ne!(
            base,
            VisaItem {
                name: "OTHER".to_string(),
                ..base.clone()
            }
        );
        assert_ne!(
            base,
            VisaItem {
                sum: 99.0,
                ..base.clone()
            }
        );
    }
}

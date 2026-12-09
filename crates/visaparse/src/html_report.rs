//! Self-contained offline interactive HTML report generator.
//!
//! Embeds CSS, vanilla JavaScript,
//! and safely escaped inline JSON transaction data into a single HTML file with zero external CDN
//! or network dependencies.

use std::path::Path;

use anyhow::{Context, Result};
use jiff::ZonedDateTime;
use jiff::civil::Weekday;
use serde::Serialize;

use crate::rules::ProcessingRules;
use crate::stats::{MerchantYoYChange, ReconciliationReport, RecurringMerchant, VisaStatistics};
use crate::types::VisaItem;

/// Base HTML document template embedded at compile time.
const REPORT_TEMPLATE: &str = include_str!("html_report/template.html");

/// Offline stylesheet adapting the Onyx Laser / Titanium-Quartz palette.
const REPORT_CSS: &str = include_str!("html_report/style.css");

/// Interactive vanilla JS dashboard controller embedded at compile time.
const REPORT_JS: &str = include_str!("html_report/app.js");

/// Top-level JSON payload serialized into `<script id="visaparse-data" type="application/json">`.
#[derive(Debug, Serialize)]
struct HtmlReportPayload<'a> {
    title: &'a str,
    generated_at: String,
    items: Vec<HtmlItem<'a>>,
    reconciliation: &'a ReconciliationReport,
    recurring: &'a [RecurringMerchant],
    yoy_movers: &'a [MerchantYoYChange],
}

/// Compact per-transaction record embedded in the offline HTML report.
#[derive(Debug, Serialize)]
struct HtmlItem<'a> {
    date: String,
    year: i32,
    month: i32,
    weekday: u8,
    name: &'a str,
    raw_name: &'a str,
    category: &'a str,
    sum_cents: i64,
    is_dj: bool,
}

/// Render a complete self-contained offline HTML report string.
///
/// # Errors
/// Returns an error if serializing the embedded JSON payload fails.
pub fn render_html_report(
    items: &[VisaItem],
    stats: &VisaStatistics,
    rules: &ProcessingRules,
    title: &str,
) -> Result<String> {
    let html_items: Vec<HtmlItem<'_>> = items
        .iter()
        .map(|item| HtmlItem {
            date: item.iso_date(),
            year: i32::from(item.date.year()),
            month: i32::from(item.date.month()),
            weekday: weekday_to_index(item.date.weekday()),
            name: &item.name,
            raw_name: &item.raw_name,
            category: &item.category,
            sum_cents: item.sum_cents,
            is_dj: rules.is_dj_item(&item.name),
        })
        .collect();

    let payload = HtmlReportPayload {
        title,
        generated_at: ZonedDateTime::now().strftime("%Y-%m-%d %H:%M").to_string(),
        items: html_items,
        reconciliation: &stats.reconciliation,
        recurring: &stats.recurring,
        yoy_movers: &stats.merchant_yoy_movers,
    };

    let raw_json = serde_json::to_string(&payload).context("Failed to serialize HTML report payload")?;
    let safe_json = escape_inline_json(&raw_json);
    let safe_title = escape_html_text(title);

    let html = REPORT_TEMPLATE
        .replace("__REPORT_TITLE__", &safe_title)
        .replace("__REPORT_CSS__", REPORT_CSS)
        .replace("__REPORT_JSON__", &safe_json)
        .replace("__REPORT_JS__", REPORT_JS);
    Ok(html)
}

/// Render and atomically write a self-contained offline HTML report to `output_file`.
///
/// # Errors
/// Returns an error if rendering fails or writing the output file fails.
pub fn write_html_report(
    items: &[VisaItem],
    stats: &VisaStatistics,
    rules: &ProcessingRules,
    title: &str,
    output_file: &Path,
) -> Result<()> {
    crate::export::ensure_parent_directory(output_file)?;
    let html = render_html_report(items, stats, rules, title)?;
    cli_tools_common::write_atomically(output_file, html)
        .with_context(|| format!("Failed to write HTML report: {}", output_file.display()))?;
    Ok(())
}

/// Map `Weekday` to a zero-based Monday..Sunday index (`0..=6`).
const fn weekday_to_index(weekday: Weekday) -> u8 {
    match weekday {
        Weekday::Monday => 0,
        Weekday::Tuesday => 1,
        Weekday::Wednesday => 2,
        Weekday::Thursday => 3,
        Weekday::Friday => 4,
        Weekday::Saturday => 5,
        Weekday::Sunday => 6,
    }
}

/// Escape inline JSON so merchant strings cannot terminate `<script>` or break JS parsers.
fn escape_inline_json(json: &str) -> String {
    json.replace("</", "<\\/")
        .replace("<!--", "<\\!--")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Escape plain text for safe insertion into HTML elements.
fn escape_html_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

#[cfg(test)]
mod test_html_report {
    use jiff::civil::Date;

    use super::*;
    use crate::stats::compute_statistics;

    #[test]
    fn renders_offline_html_with_valid_embedded_json_and_zero_external_urls() {
        let rules = ProcessingRules::default();
        let items = vec![
            VisaItem::new(
                Date::constant(2024, 2, 5),
                "Osto K-MARKET KAMPPI".to_string(),
                "K-MARKET".to_string(),
                2_550,
                "Groceries".to_string(),
            ),
            VisaItem::new(
                Date::constant(2025, 1, 8),
                "Osto WOLT OY".to_string(),
                "WOLT".to_string(),
                1_890,
                "Dining & Delivery".to_string(),
            ),
        ];
        let stats = compute_statistics(&items, &[], &rules, &[]);

        let html = render_html_report(&items, &stats, &rules, "Visa Report 2024-2025").unwrap();
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("<title>Visa Report 2024-2025</title>"));
        // Verify zero external network assets (allowing only the standard SVG XML namespace URI).
        assert!(!html.contains("https://"));
        assert!(!html.contains("src=\"http"));
        assert!(!html.contains("href=\"http"));
        assert!(!html.contains("url(http"));
        assert!(!html.contains("@import"));
        let without_svg_ns = html.replace("http://www.w3.org/2000/svg", "");
        assert!(!without_svg_ns.contains("http://"));

        // Verify the embedded JSON parses back cleanly.
        let marker = "<script id=\"visaparse-data\" type=\"application/json\">";
        let (_, after_marker) = html.split_once(marker).expect("data script tag");
        let (json_text, _) = after_marker.split_once("</script>").expect("closing script tag");
        let parsed: serde_json::Value = serde_json::from_str(json_text).expect("valid embedded json");
        assert_eq!(parsed["items"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["items"][0]["name"], "K-MARKET");
        assert_eq!(parsed["items"][0]["sum_cents"], 2_550);
    }

    #[test]
    fn escapes_script_breakout_in_merchant_names_and_titles() {
        let rules = ProcessingRules::default();
        let adversarial = "</script><img src=x onerror=alert(1)><!--";
        let items = vec![VisaItem::new(
            Date::constant(2024, 6, 1),
            adversarial.to_string(),
            adversarial.to_string(),
            500,
            "Other".to_string(),
        )];
        let stats = compute_statistics(&items, &[], &rules, &[]);
        let directory = tempfile::TempDir::new().unwrap();
        let output = directory.path().join("report.html");

        write_html_report(&items, &stats, &rules, "<script>bad</script>", &output).unwrap();
        let html = std::fs::read_to_string(&output).unwrap();

        assert!(html.contains("<title>&lt;script&gt;bad&lt;/script&gt;</title>"));
        assert!(!html.contains("</script><img"));
        assert!(html.contains("<\\/script>"));
    }
}

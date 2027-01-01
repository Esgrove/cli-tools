//! Self-contained offline interactive HTML report generator powered by Askama.
//!
//! Renders all KPI tiles, reconciliation notices, inline SVG charts, summary tables,
//! and transaction rows directly in Rust from `VisaStatistics`,
//! embedding a lightweight compiled TypeScript island for hover readouts,
//! panel tabs, theme persistence, and transaction table filtering.

mod charts;

use std::path::Path;

use anyhow::{Context, Result};
use askama::Template;
use cli_tools_web::charts::series_color_at;
use jiff::ZonedDateTime;

use crate::rules::ProcessingRules;
use crate::stats::VisaStatistics;
use crate::types::{ReconciliationWarning, VisaItem, format_cents_grouped_euro};
use charts::{
    build_category_color_map, render_category_donut_svg, render_cumulative_svg, render_merchants_svg,
    render_monthly_timeline_svg, render_monthly_yoy_svg, render_weekday_svg, year_color,
};

/// Visaparse-specific stylesheet overrides layered on top of `cli_tools_web::THEME_CSS`.
const REPORT_CSS: &str = include_str!("html_report/style.css");

/// Lightweight browser interaction script bundled from `crates/visaparse/web/`.
const REPORT_JS: &str = include_str!("html_report/app.js");

/// Top-level Askama template rendered into a standalone offline HTML document.
#[derive(Template)]
#[template(path = "report.html")]
struct ReportTemplate<'a> {
    title: &'a str,
    theme_bootstrap_js: String,
    theme_css: &'static str,
    css: &'static str,
    js: &'static str,
    generated_at: String,
    date_range: String,
    item_count_pill: String,
    recon_pill_text: String,
    recon_pill_class: &'static str,
    kpi_tiles: Vec<KpiTileView>,
    reconciliation_alerts: Vec<ReconciliationAlertView>,
    yearly_rows: Vec<YearlyRowView>,
    year_legend: Vec<LegendEntryView>,
    monthly_timeline_svg: String,
    monthly_yoy_svg: String,
    cumulative_svg: String,
    cumulative_readout: String,
    category_donut_svg: String,
    category_rows: Vec<CategoryRowView>,
    weekday_svg: String,
    weekday_readout: String,
    merchants_spend_svg: String,
    merchants_freq_svg: String,
    recurring_readout: String,
    recurring_rows: Vec<RecurringRowView>,
    largest_rows: Vec<LargestRowView>,
    movers_previous_year: i32,
    movers_current_year: i32,
    yoy_mover_rows: Vec<YoYMoverRowView>,
    available_years: Vec<i32>,
    transaction_rows: Vec<TransactionRowView>,
}

/// One headline KPI metric card rendered in the hairline grid.
struct KpiTileView {
    label: &'static str,
    value: String,
    subtitle: String,
    tone_class: &'static str,
}

/// One reconciliation alert row.
struct ReconciliationAlertView {
    badge_label: &'static str,
    badge_class: &'static str,
    message: String,
}

/// One yearly summary table row.
struct YearlyRowView {
    year: i32,
    net: String,
    gross: String,
    refunds: String,
    count: usize,
    active_months: usize,
    monthly_avg: String,
    yoy_text: String,
    yoy_class: &'static str,
}

/// Legend swatch entry pairing a label with its CSS color token.
struct LegendEntryView {
    label: String,
    color: &'static str,
}

/// One category legend row beside the donut chart.
struct CategoryRowView {
    name: String,
    color: &'static str,
    share: String,
    net: String,
}

/// One recurring subscription table row.
struct RecurringRowView {
    name: String,
    category: String,
    distinct_months: usize,
    typical: String,
    monthly: String,
    annual: String,
}

/// One largest purchase table row.
struct LargestRowView {
    date: String,
    name: String,
    category: String,
    amount: String,
}

/// One year-over-year merchant mover table row.
struct YoYMoverRowView {
    name: String,
    previous: String,
    current: String,
    delta: String,
    delta_class: &'static str,
}

/// One transaction table row carrying `data-*` attributes for client-side filtering and sorting.
struct TransactionRowView {
    year: i32,
    date: String,
    name: String,
    raw_name: String,
    category: String,
    category_color: &'static str,
    sum_cents: i64,
    amount: String,
    amount_class: &'static str,
    is_dj: &'static str,
}

/// Render a complete self-contained offline HTML report string using Askama.
///
/// # Errors
/// Returns an error if Askama template rendering fails.
pub fn render_html_report(
    items: &[VisaItem],
    stats: &VisaStatistics,
    rules: &ProcessingRules,
    title: &str,
) -> Result<String> {
    let summary = &stats.summary;
    let date_range = match (&summary.earliest_date, &summary.latest_date) {
        (Some(start), Some(end)) => format!("{start} .. {end}"),
        _ => "No data".to_owned(),
    };
    let (recon_pill_text, recon_pill_class) = build_recon_pill(stats);
    let category_colors = build_category_color_map(&stats.categories);
    let available_years: Vec<i32> = stats.yearly.iter().map(|entry| entry.year).collect();
    let year_legend = available_years
        .iter()
        .map(|&year| LegendEntryView {
            label: year.to_string(),
            color: year_color(&available_years, year),
        })
        .collect();
    let (movers_previous_year, movers_current_year) = stats
        .merchant_yoy_movers
        .first()
        .map_or((0, 0), |entry| (entry.previous_year, entry.current_year));

    let template = ReportTemplate {
        title,
        theme_bootstrap_js: cli_tools_web::theme_bootstrap_script("visaparse-theme"),
        theme_css: cli_tools_web::THEME_CSS,
        css: REPORT_CSS,
        js: REPORT_JS,
        generated_at: ZonedDateTime::now().strftime("%Y-%m-%d %H:%M").to_string(),
        date_range,
        item_count_pill: format!("{} items · {} mo", summary.total_count, summary.active_months),
        recon_pill_text,
        recon_pill_class,
        kpi_tiles: build_kpi_tiles(stats),
        reconciliation_alerts: build_reconciliation_alerts(&stats.reconciliation.warnings),
        yearly_rows: build_yearly_rows(stats),
        year_legend,
        monthly_timeline_svg: render_monthly_timeline_svg(&stats.monthly),
        monthly_yoy_svg: render_monthly_yoy_svg(&stats.monthly, &stats.yearly),
        cumulative_svg: render_cumulative_svg(&stats.monthly, &stats.yearly),
        cumulative_readout: build_cumulative_readout(stats),
        category_donut_svg: render_category_donut_svg(&stats.categories, summary.net_total_cents, &category_colors),
        category_rows: build_category_rows(stats, &category_colors),
        weekday_svg: render_weekday_svg(&stats.weekdays),
        weekday_readout: format!(
            "Weekday {:.1}% · Weekend {:.1}%",
            stats.weekday_split.weekday_share_percent, stats.weekday_split.weekend_share_percent
        ),
        merchants_spend_svg: render_merchants_svg(&stats.merchants_by_spend, false, &category_colors),
        merchants_freq_svg: render_merchants_svg(&stats.merchants_by_frequency, true, &category_colors),
        recurring_readout: build_recurring_readout(stats),
        recurring_rows: build_recurring_rows(stats),
        largest_rows: build_largest_rows(stats),
        movers_previous_year,
        movers_current_year,
        yoy_mover_rows: build_mover_rows(stats),
        available_years,
        transaction_rows: build_transaction_rows(items, rules, &category_colors),
    };

    template.render().context("Failed to render Askama HTML report")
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

/// Build the 6 headline KPI cards from `VisaStatistics`.
fn build_kpi_tiles(stats: &VisaStatistics) -> Vec<KpiTileView> {
    let summary = &stats.summary;
    let dj = &stats.dj_split;
    let median = summary
        .median_purchase_cents
        .map_or_else(|| "—".to_owned(), format_cents_grouped_euro);
    let p90 = summary
        .p90_purchase_cents
        .map_or_else(|| "—".to_owned(), format_cents_grouped_euro);

    vec![
        KpiTileView {
            label: "Net Spending",
            value: format_cents_grouped_euro(summary.net_total_cents),
            subtitle: format!(
                "{} transactions · {} merchants",
                summary.total_count, summary.unique_merchants
            ),
            tone_class: "tone-highlight",
        },
        KpiTileView {
            label: "Gross Purchases",
            value: format_cents_grouped_euro(summary.gross_purchases_cents),
            subtitle: format!("{} charges", summary.purchase_count),
            tone_class: "",
        },
        KpiTileView {
            label: "Refunds & Credits",
            value: format_cents_grouped_euro(summary.refunds_total_cents),
            subtitle: format!(
                "{} refund{}",
                summary.refund_count,
                if summary.refund_count == 1 { "" } else { "s" }
            ),
            tone_class: "tone-positive",
        },
        KpiTileView {
            label: "Monthly Average",
            value: format_cents_grouped_euro(summary.monthly_average_cents),
            subtitle: format!(
                "across {} active month{}",
                summary.active_months,
                if summary.active_months == 1 { "" } else { "s" }
            ),
            tone_class: "tone-teal",
        },
        KpiTileView {
            label: "Median / P90 Ticket",
            value: median,
            subtitle: format!("P90 {p90}"),
            tone_class: "tone-accent",
        },
        KpiTileView {
            label: "DJ Sheet Share",
            value: format_cents_grouped_euro(dj.dj_net_cents),
            subtitle: format!("{:.1}% · {} items", dj.dj_share_percent, dj.dj_count),
            tone_class: "tone-purple",
        },
    ]
}

/// Convert reconciliation warnings into badge-styled alert views.
fn build_reconciliation_alerts(warnings: &[ReconciliationWarning]) -> Vec<ReconciliationAlertView> {
    warnings
        .iter()
        .map(|warning| match warning {
            ReconciliationWarning::TotalMismatch {
                source_path,
                declared_cents,
                parsed_cents,
                difference_cents,
                ..
            } => ReconciliationAlertView {
                badge_label: "MISMATCH",
                badge_class: "pill-danger",
                message: format!(
                    "{source_path}: declared {} vs parsed {} (diff {})",
                    format_cents_grouped_euro(*declared_cents),
                    format_cents_grouped_euro(*parsed_cents),
                    format_cents_grouped_euro(*difference_cents),
                ),
            },
            ReconciliationWarning::DuplicateStatement {
                source_path,
                existing_path,
                ..
            } => ReconciliationAlertView {
                badge_label: "DUPLICATE",
                badge_class: "pill-warning",
                message: format!("{source_path} duplicates {existing_path}"),
            },
            ReconciliationWarning::MissingMonths { missing, .. } => {
                let labels: Vec<String> = missing.iter().map(ToString::to_string).collect();
                ReconciliationAlertView {
                    badge_label: "GAP",
                    badge_class: "pill-warning",
                    message: format!("Missing statement month(s): {}", labels.join(", ")),
                }
            }
        })
        .collect()
}

/// Build header reconciliation pill text and tone class.
fn build_recon_pill(stats: &VisaStatistics) -> (String, &'static str) {
    if !stats.reconciliation.warnings.is_empty() {
        let count = stats.reconciliation.warnings.len();
        let pill_class = if stats.reconciliation.mismatched_statements > 0 {
            "pill-danger"
        } else {
            "pill-warning"
        };
        (
            format!("{count} notice{}", if count == 1 { "" } else { "s" }),
            pill_class,
        )
    } else if stats.reconciliation.statement_count > 0 {
        (
            format!("{} statements ok", stats.reconciliation.statement_count),
            "pill-positive",
        )
    } else {
        (String::new(), "")
    }
}

/// Build default readout string for the cumulative spending chart.
fn build_cumulative_readout(stats: &VisaStatistics) -> String {
    if stats.yearly.len() > 1 {
        "Year-to-date cumulative trajectories".to_owned()
    } else {
        format!(
            "Cumulative net spend: {}",
            format_cents_grouped_euro(stats.summary.net_total_cents)
        )
    }
}

/// Build category legend rows paired with their SVG series color.
fn build_category_rows(
    stats: &VisaStatistics,
    category_colors: &std::collections::HashMap<String, &'static str>,
) -> Vec<CategoryRowView> {
    stats
        .categories
        .iter()
        .map(|entry| CategoryRowView {
            name: entry.name.clone(),
            color: category_colors
                .get(&entry.name)
                .copied()
                .unwrap_or_else(|| series_color_at(0)),
            share: format!("{:.1}%", entry.share_percent),
            net: format_cents_grouped_euro(entry.net_cents),
        })
        .collect()
}

/// Build recurring subscription header summary text.
fn build_recurring_readout(stats: &VisaStatistics) -> String {
    if stats.recurring.is_empty() {
        "none detected".to_owned()
    } else {
        let annual_sum: i64 = stats.recurring.iter().map(|entry| entry.estimated_annual_cents).sum();
        format!(
            "{} detected · est. {}/yr",
            stats.recurring.len(),
            format_cents_grouped_euro(annual_sum)
        )
    }
}

/// Build top recurring subscription rows for the Askama table.
fn build_recurring_rows(stats: &VisaStatistics) -> Vec<RecurringRowView> {
    stats
        .recurring
        .iter()
        .take(15)
        .map(|entry| RecurringRowView {
            name: entry.name.clone(),
            category: entry.category.clone(),
            distinct_months: entry.distinct_months,
            typical: format_cents_grouped_euro(entry.typical_amount_cents),
            monthly: format_cents_grouped_euro(entry.estimated_monthly_cents),
            annual: format_cents_grouped_euro(entry.estimated_annual_cents),
        })
        .collect()
}

/// Build top largest purchase rows for the Askama table.
fn build_largest_rows(stats: &VisaStatistics) -> Vec<LargestRowView> {
    stats
        .largest_purchases
        .iter()
        .take(15)
        .map(|entry| LargestRowView {
            date: entry.date.clone(),
            name: entry.name.clone(),
            category: entry.category.clone(),
            amount: format_cents_grouped_euro(entry.sum_cents),
        })
        .collect()
}

/// Build top year-over-year merchant mover rows for the Askama table.
fn build_mover_rows(stats: &VisaStatistics) -> Vec<YoYMoverRowView> {
    stats
        .merchant_yoy_movers
        .iter()
        .take(15)
        .map(|entry| YoYMoverRowView {
            name: entry.name.clone(),
            previous: format_cents_grouped_euro(entry.previous_cents),
            current: format_cents_grouped_euro(entry.current_cents),
            delta: if entry.delta_cents > 0 {
                format!("+{}", format_cents_grouped_euro(entry.delta_cents))
            } else {
                format_cents_grouped_euro(entry.delta_cents)
            },
            delta_class: if entry.delta_cents > 0 {
                "tone-danger"
            } else {
                "tone-positive"
            },
        })
        .collect()
}

/// Convert yearly summary stats into table rows with semantic year-over-year delta classes.
fn build_yearly_rows(stats: &VisaStatistics) -> Vec<YearlyRowView> {
    stats
        .yearly
        .iter()
        .map(|entry| {
            let (yoy_text, yoy_class) = entry.yoy_delta_percent.map_or_else(
                || ("—".to_owned(), "tone-muted"),
                |percent| {
                    let text = if percent >= 0.0 {
                        format!("+{percent:.1}%")
                    } else {
                        format!("{percent:.1}%")
                    };
                    let class_name = if percent < -1.0 {
                        "tone-positive"
                    } else if percent > 15.0 {
                        "tone-danger"
                    } else if percent > 1.0 {
                        "tone-warning"
                    } else {
                        "tone-muted"
                    };
                    (text, class_name)
                },
            );
            YearlyRowView {
                year: entry.year,
                net: format_cents_grouped_euro(entry.net_cents),
                gross: format_cents_grouped_euro(entry.gross_cents),
                refunds: format_cents_grouped_euro(entry.refunds_cents),
                count: entry.count,
                active_months: entry.active_months,
                monthly_avg: format_cents_grouped_euro(entry.monthly_average_cents),
                yoy_text,
                yoy_class,
            }
        })
        .collect()
}

/// Build transaction table rows sorted newest-first by default.
fn build_transaction_rows(
    items: &[VisaItem],
    rules: &ProcessingRules,
    category_colors: &std::collections::HashMap<String, &'static str>,
) -> Vec<TransactionRowView> {
    let mut rows: Vec<TransactionRowView> = items
        .iter()
        .rev()
        .map(|item| TransactionRowView {
            year: i32::from(item.date.year()),
            date: item.iso_date(),
            name: item.name.clone(),
            raw_name: item.raw_name.clone(),
            category: item.category.clone(),
            category_color: category_colors
                .get(&item.category)
                .copied()
                .unwrap_or_else(|| series_color_at(0)),
            sum_cents: item.sum_cents,
            amount: format_cents_grouped_euro(item.sum_cents),
            amount_class: if item.sum_cents < 0 { "tone-positive" } else { "" },
            is_dj: if rules.is_dj_item(&item.name) { "1" } else { "0" },
        })
        .collect();
    rows.sort_by(|left, right| {
        right
            .date
            .cmp(&left.date)
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| right.sum_cents.cmp(&left.sum_cents))
    });
    rows
}

#[cfg(test)]
mod test_html_report {
    use jiff::civil::Date;

    use super::*;
    use crate::stats::compute_statistics;

    #[test]
    fn renders_askama_offline_html_with_rust_svg_charts_and_zero_external_urls() {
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
        assert!(html.contains("<svg viewBox=\"0 0 640 240\""));
        assert!(html.contains("Yearly Comparison (YoY)"));
        assert!(html.contains("data-tx-row=\"1\""));
        assert!(html.contains("K-MARKET"));
        assert!(html.contains("44,40€"));
        assert!(html.contains("--tone-accent-fg:"));
        assert!(html.contains(r#"localStorage.getItem("visaparse-theme")"#));
        assert!(html.contains(".btn.is-dj-active"));

        // Verify zero external network assets (HTTP/HTTPS references).
        assert!(!html.contains("https://"));
        assert!(!html.contains("http://"));
    }

    #[test]
    fn every_chart_class_in_the_report_has_a_style() {
        let rules = ProcessingRules::default();
        let items: Vec<VisaItem> = (1..=6)
            .map(|month| {
                VisaItem::new(
                    Date::constant(2025, month, 8),
                    "Osto WOLT OY".to_string(),
                    "WOLT".to_string(),
                    i64::from(month) * 1_000,
                    "Dining & Delivery".to_string(),
                )
            })
            .collect();
        let stats = compute_statistics(&items, &[], &rules, &[]);
        let html = render_html_report(&items, &stats, &rules, "Visa Report").unwrap();

        let classes: std::collections::BTreeSet<&str> = html
            .split("class=\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .flat_map(str::split_whitespace)
            .filter(|class| class.starts_with("chart-"))
            .collect();
        assert!(classes.contains("chart-bar"), "{classes:?}");

        let styles = [cli_tools_web::THEME_CSS, REPORT_CSS].concat();
        for class in classes {
            let is_styled = styles.split(&format!(".{class}")).skip(1).any(|rest| {
                !rest.starts_with(|character: char| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
            });
            assert!(is_styled, "no style for the class {class:?}");
        }
    }

    #[test]
    fn auto_escapes_html_and_svg_injection_in_merchant_names_and_titles() {
        let rules = ProcessingRules::default();
        let adversarial = "</script><img src=x onerror=alert(1)>";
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

        assert!(
            html.contains("<title>&#60;script&#62;bad&#60;/script&#62;</title>")
                || html.contains("&lt;script&gt;bad&lt;/script&gt;")
        );
        assert!(!html.contains("</script><img"));
        assert!(!html.contains("<img src=x"));
    }
}

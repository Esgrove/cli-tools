//! Terminal rendering with hairline KPI strips, Unicode sparklines, and horizontal bar charts.
//!
//! Draws visual inspiration from high-density operational dashboards,
//! using muted hairline rules, uppercase micro-labels, tabular right-aligned figures,
//! and semantic ANSI colors that respect `NO_COLOR`.

use std::io::Write;

use anyhow::Result;
use cli_tools_visaparse::{
    CategoryStats, MerchantStats, MonthlyStats, ReconciliationWarning, VisaStatistics, format_cents_finnish,
    format_cents_grouped_euro,
};
use colored::Colorize;

/// Default column width used when stdout is piped or terminal size cannot be queried.
const DEFAULT_WIDTH: usize = 100;

/// Minimum render width to keep tables readable on narrow panes.
const MIN_WIDTH: usize = 64;

/// Maximum render width so wide terminals keep scannable line lengths.
const MAX_WIDTH: usize = 132;

/// Unicode eighth-block characters for smooth horizontal bars.
const BAR_BLOCKS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];

/// Unicode sparkline levels from lowest to highest.
const SPARKLINE_LEVELS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// Display options controlling terminal rendering.
#[derive(Debug, Clone, Copy)]
pub struct TerminalRenderOptions {
    /// Target column width for hairlines and bar charts.
    pub width: usize,
    /// Render Unicode sparklines and horizontal bar charts when true.
    pub show_charts: bool,
    /// Maximum number of merchants to display in the top-merchants table.
    pub top_merchants: usize,
    /// Show extended sections (weekdays, recurring subscriptions, largest purchases, year-over-year movers).
    pub verbose: bool,
}

impl Default for TerminalRenderOptions {
    fn default() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            show_charts: true,
            top_merchants: 20,
            verbose: false,
        }
    }
}

/// Detect the current stdout terminal width clamped to a readable range.
#[must_use]
pub fn detect_terminal_width() -> usize {
    let (_rows, cols) = console::Term::stdout().size();
    if cols == 0 {
        DEFAULT_WIDTH
    } else {
        usize::from(cols).clamp(MIN_WIDTH, MAX_WIDTH)
    }
}

/// Render complete terminal statistics into `writer`.
///
/// # Errors
/// Returns an error if writing to `writer` fails.
pub fn render_statistics(writer: &mut dyn Write, stats: &VisaStatistics, options: TerminalRenderOptions) -> Result<()> {
    let width = options.width.clamp(MIN_WIDTH, MAX_WIDTH);
    render_overview(writer, stats, width, options.show_charts)?;
    render_reconciliation_alerts(writer, stats, width)?;

    if stats.summary.total_count == 0 {
        writeln!(writer, "{}", "No transactions found for the selected filter.".dimmed())?;
        return Ok(());
    }

    if stats.yearly.len() > 1 {
        render_yearly_section(writer, stats, width)?;
    }
    if !stats.monthly.is_empty() {
        render_monthly_section(writer, &stats.monthly, width, options.show_charts)?;
    }
    if !stats.categories.is_empty() {
        render_categories_section(writer, &stats.categories, width, options.show_charts)?;
    }
    if !stats.merchants_by_spend.is_empty() && options.top_merchants > 0 {
        render_merchants_section(
            writer,
            &stats.merchants_by_spend,
            options.top_merchants,
            width,
            options.show_charts,
        )?;
    }

    if options.verbose {
        render_weekday_section(writer, stats, width, options.show_charts)?;
        if !stats.recurring.is_empty() {
            render_recurring_section(writer, stats, width)?;
        }
        if !stats.largest_purchases.is_empty() {
            render_largest_purchases_section(writer, stats, width)?;
        }
        if !stats.merchant_yoy_movers.is_empty() {
            render_yoy_movers_section(writer, stats, width)?;
        }
    }

    writeln!(writer)?;
    Ok(())
}

/// Render a smooth sub-character Unicode horizontal bar of up to `max_width` columns.
#[must_use]
pub fn render_bar(value: i64, max_value: i64, max_width: usize) -> String {
    if max_width == 0 || max_value <= 0 || value <= 0 {
        return String::new();
    }
    let ratio = (value as f64 / max_value as f64).clamp(0.0, 1.0);
    let total_eighths = (ratio * (max_width * 8) as f64).round() as usize;
    let full_blocks = total_eighths / 8;
    let remainder = total_eighths % 8;

    let mut bar = String::with_capacity(full_blocks + 1);
    for _ in 0..full_blocks {
        bar.push('█');
    }
    if remainder > 0
        && full_blocks < max_width
        && let Some(&partial) = BAR_BLOCKS.get(remainder)
    {
        bar.push(partial);
    }
    if bar.is_empty() && value > 0 {
        bar.push('▏');
    }
    bar
}

/// Render a compact single-line Unicode sparkline over `values`.
#[must_use]
pub fn render_sparkline(values: &[i64]) -> String {
    if values.is_empty() {
        return String::new();
    }
    let min_value = values.iter().copied().min().unwrap_or(0);
    let max_value = values.iter().copied().max().unwrap_or(0);
    let span = max_value - min_value;

    let mut line = String::with_capacity(values.len() * 3);
    for &value in values {
        let index = if span <= 0 {
            3
        } else {
            let scaled = ((value - min_value) as f64 / span as f64) * 7.0;
            (scaled.round() as usize).min(7)
        };
        if let Some(&glyph) = SPARKLINE_LEVELS.get(index) {
            line.push(glyph);
        }
    }
    line
}

/// Render the top KPI overview strip and distribution line.
fn render_overview(writer: &mut dyn Write, stats: &VisaStatistics, width: usize, show_charts: bool) -> Result<()> {
    let summary = &stats.summary;
    let date_span = match (&summary.earliest_date, &summary.latest_date) {
        (Some(start), Some(end)) => format!("{start} .. {end}"),
        _ => "empty".to_string(),
    };
    write_section_header(writer, "OVERVIEW", &date_span, width)?;

    let net_label = format_cents_grouped_euro(summary.net_total_cents).bold().yellow();
    let gross_label = format_cents_grouped_euro(summary.gross_purchases_cents);
    let refund_label = format_cents_grouped_euro(summary.refunds_total_cents).green();
    let monthly_avg = format_cents_grouped_euro(summary.monthly_average_cents).cyan();
    let sep = "│".dimmed();

    writeln!(
        writer,
        "  {} {}  {sep}  {} {} ({})  {sep}  {} {} ({})  {sep}  {} {}",
        "NET".dimmed(),
        net_label,
        "PURCHASES".dimmed(),
        gross_label,
        summary.purchase_count,
        "REFUNDS".dimmed(),
        refund_label,
        summary.refund_count,
        "AVG/MO".dimmed(),
        monthly_avg,
    )?;

    let median = summary
        .median_purchase_cents
        .map_or_else(|| "n/a".to_string(), format_cents_grouped_euro);
    let p90 = summary
        .p90_purchase_cents
        .map_or_else(|| "n/a".to_string(), format_cents_grouped_euro);
    let max_purchase = summary
        .max_purchase_cents
        .map_or_else(|| "n/a".to_string(), format_cents_grouped_euro);

    writeln!(
        writer,
        "  {} {}  {sep}  {} {}  {sep}  {} {}  {sep}  {} {}  {sep}  {} {}  {sep}  {} {}",
        "ITEMS".dimmed(),
        summary.total_count,
        "MERCHANTS".dimmed(),
        summary.unique_merchants,
        "AVG".dimmed(),
        format_cents_grouped_euro(summary.average_purchase_cents),
        "MEDIAN".dimmed(),
        median,
        "P90".dimmed(),
        p90,
        "MAX".dimmed(),
        max_purchase,
    )?;

    let dj = &stats.dj_split;
    let spark_fragment = if show_charts && !stats.monthly.is_empty() {
        let series: Vec<i64> = stats.monthly.iter().map(|entry| entry.net_cents).collect();
        format!("  {sep}  {} {}", "TREND".dimmed(), render_sparkline(&series).cyan())
    } else {
        String::new()
    };

    writeln!(
        writer,
        "  {} {} ({:.1}%, {} items)  {sep}  {} {}/day{spark_fragment}",
        "DJ".dimmed(),
        format_cents_grouped_euro(dj.dj_net_cents).magenta(),
        dj.dj_share_percent,
        dj.dj_count,
        "PACE".dimmed(),
        format_cents_grouped_euro(summary.daily_average_cents),
    )?;
    Ok(())
}

/// Render reconciliation alert lines when mismatches, duplicates, or missing months exist.
fn render_reconciliation_alerts(writer: &mut dyn Write, stats: &VisaStatistics, width: usize) -> Result<()> {
    if stats.reconciliation.warnings.is_empty() {
        return Ok(());
    }
    let meta = format!("{} warning(s)", stats.reconciliation.warnings.len());
    write_section_header(writer, "RECONCILIATION", &meta, width)?;
    for warning in &stats.reconciliation.warnings {
        match warning {
            ReconciliationWarning::TotalMismatch {
                source_path,
                declared_cents,
                parsed_cents,
                difference_cents,
                ..
            } => {
                writeln!(
                    writer,
                    "  {} {source_path}: declared {}€ vs parsed {}€ (diff {}€)",
                    "MISMATCH".red().bold(),
                    format_cents_finnish(*declared_cents),
                    format_cents_finnish(*parsed_cents),
                    format_cents_finnish(*difference_cents),
                )?;
            }
            ReconciliationWarning::DuplicateStatement {
                source_path,
                existing_path,
                ..
            } => {
                writeln!(
                    writer,
                    "  {} {source_path} duplicates {existing_path}",
                    "DUPLICATE".yellow().bold(),
                )?;
            }
            ReconciliationWarning::MissingMonths { missing, .. } => {
                let labels: Vec<String> = missing.iter().map(ToString::to_string).collect();
                writeln!(
                    writer,
                    "  {} missing statement month(s): {}",
                    "GAP".yellow().bold(),
                    labels.join(", "),
                )?;
            }
        }
    }
    Ok(())
}

/// Render multi-year summary table with year-over-year deltas.
fn render_yearly_section(writer: &mut dyn Write, stats: &VisaStatistics, width: usize) -> Result<()> {
    let meta = format!("{} years", stats.yearly.len());
    write_section_header(writer, "YEARLY SUMMARY", &meta, width)?;
    writeln!(
        writer,
        "  {} {} {} {} {} {} {}",
        format!("{:<6}", "YEAR").dimmed(),
        format!("{:>12}", "NET").dimmed(),
        format!("{:>12}", "PURCHASES").dimmed(),
        format!("{:>12}", "REFUNDS").dimmed(),
        format!("{:>7}", "ITEMS").dimmed(),
        format!("{:>12}", "AVG/MO").dimmed(),
        format!("{:>10}", "YOY").dimmed(),
    )?;

    for entry in &stats.yearly {
        let yoy_str = format_delta_percent(entry.yoy_delta_percent, 10);
        writeln!(
            writer,
            "  {} {} {:>12} {} {:>7} {:>12} {yoy_str}",
            format!("{:<6}", entry.year).bold(),
            format!("{:>12}", format_cents_grouped_euro(entry.net_cents)).yellow(),
            format_cents_grouped_euro(entry.gross_cents),
            format!("{:>12}", format_cents_grouped_euro(entry.refunds_cents)).green(),
            entry.count,
            format_cents_grouped_euro(entry.monthly_average_cents),
        )?;
    }
    Ok(())
}

/// Render chronological monthly spending bars with counts and month-over-month deltas.
fn render_monthly_section(
    writer: &mut dyn Write,
    monthly: &[MonthlyStats],
    width: usize,
    show_charts: bool,
) -> Result<()> {
    let meta = format!("{} months", monthly.len());
    write_section_header(writer, "MONTHLY SPENDING", &meta, width)?;

    let max_net = monthly.iter().map(|entry| entry.net_cents.max(0)).max().unwrap_or(0);
    let fixed_columns = 44;
    let bar_width = width.saturating_sub(fixed_columns).clamp(10, 44);

    for entry in monthly {
        let delta = format_delta_percent(entry.mom_delta_percent, 8);
        if show_charts {
            let bar = render_bar(entry.net_cents, max_net, bar_width);
            writeln!(
                writer,
                "  {} {:>11} {} {delta}  {}",
                entry.label.bold(),
                format_cents_grouped_euro(entry.net_cents),
                format!("{:>4}", format!("{}x", entry.count)).dimmed(),
                bar.cyan(),
            )?;
        } else {
            writeln!(
                writer,
                "  {} {:>11} {:>5} items  {delta}  3m avg {}",
                entry.label.bold(),
                format_cents_grouped_euro(entry.net_cents),
                entry.count,
                format_cents_grouped_euro(entry.rolling_3m_avg_cents).dimmed(),
            )?;
        }
    }
    Ok(())
}

/// Render category totals with share percentages and horizontal bars.
fn render_categories_section(
    writer: &mut dyn Write,
    categories: &[CategoryStats],
    width: usize,
    show_charts: bool,
) -> Result<()> {
    let meta = format!("{} categories", categories.len());
    write_section_header(writer, "CATEGORIES", &meta, width)?;

    let max_net = categories.iter().map(|entry| entry.net_cents.max(0)).max().unwrap_or(0);
    let name_width = categories
        .iter()
        .map(|entry| entry.name.chars().count())
        .max()
        .unwrap_or(14)
        .clamp(12, 24);
    let bar_width = width.saturating_sub(name_width + 34).clamp(10, 38);

    for entry in categories {
        let label = truncate_label(&entry.name, name_width);
        if show_charts {
            let bar = render_bar(entry.net_cents, max_net, bar_width);
            writeln!(
                writer,
                "  {label:<name_width$} {:>11} {:>5.1}% {}  {}",
                format_cents_grouped_euro(entry.net_cents),
                entry.share_percent,
                format!("{:>4}", format!("{}x", entry.count)).dimmed(),
                bar.magenta(),
            )?;
        } else {
            writeln!(
                writer,
                "  {label:<name_width$} {:>11} {:>5.1}% {:>5} items ({} merchants)",
                format_cents_grouped_euro(entry.net_cents),
                entry.share_percent,
                entry.count,
                entry.merchant_count,
            )?;
        }
    }
    Ok(())
}

/// Render top-N merchants by net spend with share, count, average ticket, and horizontal bars.
fn render_merchants_section(
    writer: &mut dyn Write,
    merchants: &[MerchantStats],
    limit: usize,
    width: usize,
    show_charts: bool,
) -> Result<()> {
    let slice = merchants.get(..limit).unwrap_or(merchants);
    let meta = format!("top {} of {}", slice.len(), merchants.len());
    write_section_header(writer, "TOP MERCHANTS", &meta, width)?;

    let max_net = slice.iter().map(|entry| entry.net_cents.max(0)).max().unwrap_or(0);
    let name_width = slice
        .iter()
        .map(|entry| entry.name.chars().count())
        .max()
        .unwrap_or(16)
        .clamp(14, 28);
    let bar_width = width.saturating_sub(name_width + 44).clamp(8, 30);

    for entry in slice {
        let label = truncate_label(&entry.name, name_width);
        if show_charts {
            let bar = render_bar(entry.net_cents, max_net, bar_width);
            writeln!(
                writer,
                "  {label:<name_width$} {:>11} {:>5.1}% {} avg {}  {}",
                format_cents_grouped_euro(entry.net_cents),
                entry.share_percent,
                format!("{:>4}", format!("{}x", entry.count)).dimmed(),
                format!("{:>9}", format_cents_grouped_euro(entry.average_cents)).dimmed(),
                bar.blue(),
            )?;
        } else {
            writeln!(
                writer,
                "  {label:<name_width$} {:>11} {:>5.1}% {:>4}x  avg {:>9}  {}",
                format_cents_grouped_euro(entry.net_cents),
                entry.share_percent,
                entry.count,
                format_cents_grouped_euro(entry.average_cents),
                entry.category.dimmed(),
            )?;
        }
    }
    Ok(())
}

/// Render Monday through Sunday spending distribution and weekday/weekend summary.
fn render_weekday_section(
    writer: &mut dyn Write,
    stats: &VisaStatistics,
    width: usize,
    show_charts: bool,
) -> Result<()> {
    let split = &stats.weekday_split;
    let meta = format!(
        "weekday {:.1}% / weekend {:.1}%",
        split.weekday_share_percent, split.weekend_share_percent
    );
    write_section_header(writer, "WEEKDAYS", &meta, width)?;

    let max_net = stats.weekdays.iter().map(|day| day.net_cents.max(0)).max().unwrap_or(0);
    let bar_width = width.saturating_sub(36).clamp(10, 40);

    for day in &stats.weekdays {
        if show_charts {
            let bar = render_bar(day.net_cents, max_net, bar_width);
            writeln!(
                writer,
                "  {} {:>11} {:>5.1}% {}  {}",
                format!("{:<3}", day.short_name).bold(),
                format_cents_grouped_euro(day.net_cents),
                day.share_percent,
                format!("{:>4}", format!("{}x", day.count)).dimmed(),
                bar.blue(),
            )?;
        } else {
            writeln!(
                writer,
                "  {:<9} {:>11} {:>5.1}% {:>4} items",
                day.name,
                format_cents_grouped_euro(day.net_cents),
                day.share_percent,
                day.count,
            )?;
        }
    }
    Ok(())
}

/// Render detected recurring subscriptions with estimated monthly and annual cost.
fn render_recurring_section(writer: &mut dyn Write, stats: &VisaStatistics, width: usize) -> Result<()> {
    let annual_total: i64 = stats.recurring.iter().map(|entry| entry.estimated_annual_cents).sum();
    let meta = format!(
        "{} detected, est. {}/yr",
        stats.recurring.len(),
        format_cents_grouped_euro(annual_total)
    );
    write_section_header(writer, "RECURRING SUBSCRIPTIONS", &meta, width)?;

    for entry in stats.recurring.iter().take(15) {
        let label = truncate_label(&entry.name, 26);
        writeln!(
            writer,
            "  {label:<26} {}/mo  {}/yr  ({} mo, typ. {})",
            format!("{:>10}", format_cents_grouped_euro(entry.estimated_monthly_cents)).cyan(),
            format!("{:>11}", format_cents_grouped_euro(entry.estimated_annual_cents)).yellow(),
            entry.distinct_months,
            format_cents_grouped_euro(entry.typical_amount_cents),
        )?;
    }
    Ok(())
}

/// Render top largest single positive purchases.
fn render_largest_purchases_section(writer: &mut dyn Write, stats: &VisaStatistics, width: usize) -> Result<()> {
    let top = stats.largest_purchases.get(..10).unwrap_or(&stats.largest_purchases);
    let meta = format!("top {}", top.len());
    write_section_header(writer, "LARGEST PURCHASES", &meta, width)?;

    for entry in top {
        let label = truncate_label(&entry.name, 30);
        writeln!(
            writer,
            "  {}  {}  {label:<30}  {}",
            entry.date.dimmed(),
            format!("{:>11}", format_cents_grouped_euro(entry.sum_cents)).yellow(),
            entry.category.dimmed(),
        )?;
    }
    Ok(())
}

/// Render biggest year-over-year merchant spend changes.
fn render_yoy_movers_section(writer: &mut dyn Write, stats: &VisaStatistics, width: usize) -> Result<()> {
    let top = stats
        .merchant_yoy_movers
        .get(..10)
        .unwrap_or(&stats.merchant_yoy_movers);
    let Some(first) = top.first() else {
        return Ok(());
    };
    let meta = format!("{} vs {}", first.current_year, first.previous_year);
    write_section_header(writer, "YOY MERCHANT MOVERS", &meta, width)?;

    for entry in top {
        let label = truncate_label(&entry.name, 26);
        let delta_text = if entry.delta_cents > 0 {
            format!("+{}", format_cents_grouped_euro(entry.delta_cents)).red()
        } else {
            format_cents_grouped_euro(entry.delta_cents).green()
        };
        writeln!(
            writer,
            "  {label:<26} {} -> {:>11}  ({delta_text})",
            format!("{:>11}", format_cents_grouped_euro(entry.previous_cents)).dimmed(),
            format_cents_grouped_euro(entry.current_cents),
        )?;
    }
    Ok(())
}

/// Render a dashboard-style hairline section rule with an uppercase title and right metadata.
fn write_section_header(writer: &mut dyn Write, title: &str, meta: &str, width: usize) -> Result<()> {
    let prefix = format!("── {title} ");
    let suffix = if meta.is_empty() {
        String::new()
    } else {
        format!(" {meta} ──")
    };
    let used = prefix.chars().count() + suffix.chars().count();
    let fill_count = width.saturating_sub(used).max(2);
    let fill = "─".repeat(fill_count);
    writeln!(writer)?;
    writeln!(writer, "{}{}{}", prefix.bold(), fill.dimmed(), suffix.dimmed())?;
    Ok(())
}

/// Format a signed percentage delta with semantic coloring (green for decreases, red for spikes).
fn format_delta_percent(delta: Option<f64>, width: usize) -> String {
    let Some(value) = delta else {
        return format!("{:>width$}", "—").dimmed().to_string();
    };
    let raw = if value >= 0.0 {
        format!("+{value:.1}%")
    } else {
        format!("{value:.1}%")
    };
    let padded = format!("{raw:>width$}");
    if value < -1.0 {
        padded.green().to_string()
    } else if value > 15.0 {
        padded.red().to_string()
    } else if value > 1.0 {
        padded.yellow().to_string()
    } else {
        padded.dimmed().to_string()
    }
}

/// Truncate a string cleanly to `max_chars` characters, appending an ellipsis when shortened.
fn truncate_label(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    if max_chars <= 1 {
        return "…".to_owned();
    }
    let prefix: String = text.chars().take(max_chars - 1).collect();
    format!("{prefix}…")
}

#[cfg(test)]
mod test_terminal_rendering {
    use cli_tools_visaparse::{ProcessingRules, VisaItem, compute_statistics};
    use jiff::civil::Date;

    use super::*;

    fn sample_stats() -> VisaStatistics {
        let rules = ProcessingRules::default();
        let items = vec![
            VisaItem::new(
                Date::constant(2024, 1, 15),
                "SPOTIFY".to_string(),
                "SPOTIFY".to_string(),
                1_099,
                "Subscriptions & Digital".to_string(),
            ),
            VisaItem::new(
                Date::constant(2024, 2, 15),
                "SPOTIFY".to_string(),
                "SPOTIFY".to_string(),
                1_099,
                "Subscriptions & Digital".to_string(),
            ),
            VisaItem::new(
                Date::constant(2024, 3, 15),
                "SPOTIFY".to_string(),
                "SPOTIFY".to_string(),
                1_099,
                "Subscriptions & Digital".to_string(),
            ),
            VisaItem::new(
                Date::constant(2024, 2, 5),
                "K-MARKET".to_string(),
                "K-MARKET".to_string(),
                4_550,
                "Groceries".to_string(),
            ),
            VisaItem::new(
                Date::constant(2025, 1, 10),
                "WOLT".to_string(),
                "WOLT".to_string(),
                8_500,
                "Dining & Delivery".to_string(),
            ),
            VisaItem::new(
                Date::constant(2025, 1, 12),
                "WOLT".to_string(),
                "WOLT".to_string(),
                -1_500,
                "Dining & Delivery".to_string(),
            ),
        ];
        compute_statistics(&items, &[], &rules, &[])
    }

    #[test]
    fn renders_bars_and_sparklines_deterministically() {
        assert_eq!(render_bar(100, 100, 10), "██████████");
        assert_eq!(render_bar(50, 100, 10), "█████");
        assert_eq!(render_bar(0, 100, 10), "");
        assert_eq!(render_bar(1, 100_000, 10), "▏");

        assert_eq!(render_sparkline(&[10, 50, 100]), "▁▄█");
        assert_eq!(render_sparkline(&[42, 42, 42]), "▄▄▄");
        assert_eq!(render_sparkline(&[]), "");
    }

    #[test]
    fn renders_full_multi_year_output_into_buffer() {
        colored::control::set_override(false);
        let stats = sample_stats();
        let mut buffer = Vec::new();
        let options = TerminalRenderOptions {
            width: 96,
            show_charts: true,
            top_merchants: 5,
            verbose: true,
        };

        render_statistics(&mut buffer, &stats, options).unwrap();
        let text = String::from_utf8(buffer).unwrap();

        assert!(text.contains("OVERVIEW"));
        assert!(text.contains("YEARLY SUMMARY"));
        assert!(text.contains("MONTHLY SPENDING"));
        assert!(text.contains("CATEGORIES"));
        assert!(text.contains("TOP MERCHANTS"));
        assert!(text.contains("WEEKDAYS"));
        assert!(text.contains("RECURRING SUBSCRIPTIONS"));
        assert!(text.contains("LARGEST PURCHASES"));
        assert!(text.contains("YOY MERCHANT MOVERS"));
        assert!(text.contains("█"));
    }

    #[test]
    fn renders_plain_tables_without_charts_and_handles_empty_data() {
        colored::control::set_override(false);
        let stats = sample_stats();
        let mut plain_buffer = Vec::new();
        render_statistics(
            &mut plain_buffer,
            &stats,
            TerminalRenderOptions {
                width: 64,
                show_charts: false,
                top_merchants: 5,
                verbose: false,
            },
        )
        .unwrap();
        let plain = String::from_utf8(plain_buffer).unwrap();
        assert!(!plain.contains('█'));
        assert!(plain.contains("3m avg"));

        let empty_stats = compute_statistics(&[], &[], &ProcessingRules::default(), &[]);
        let mut empty_buffer = Vec::new();
        render_statistics(&mut empty_buffer, &empty_stats, TerminalRenderOptions::default()).unwrap();
        let empty_text = String::from_utf8(empty_buffer).unwrap();
        assert!(empty_text.contains("No transactions found"));
    }
}

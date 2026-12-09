//! Server-side SVG chart builders rendered directly from `VisaStatistics`.
//!
//! Delegates shared primitives (palette, XML escaping, Y-axis grids, donut, vertical bars, and horizontal bars)
//! to `cli_tools_web::charts`, adding visaparse-specific multi-year timeline,
//! year-over-year overlay, and cumulative curves.

use std::collections::HashMap;
use std::fmt::Write as _;

use cli_tools_web::charts::{
    DonutOptions, DonutSlice, HorizontalBarItem, HorizontalBarOptions, VerticalBarItem, VerticalBarOptions,
    empty_chart_markup, escape_xml, render_donut_chart_svg, render_horizontal_bar_chart_svg,
    render_vertical_bar_chart_svg, scale_y, series_color_at, write_y_grid,
};

use crate::stats::{CategoryStats, MerchantStats, MonthlyStats, WeekdayStats, YearlyStats};
use crate::types::format_cents_grouped_euro;

/// Abbreviated month labels used on grouped multi-year axes.
const MONTH_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Build a deterministic category-name to CSS color map.
pub(super) fn build_category_color_map(categories: &[CategoryStats]) -> HashMap<String, &'static str> {
    let mut sorted_names: Vec<&str> = categories.iter().map(|entry| entry.name.as_str()).collect();
    sorted_names.sort_unstable();
    let mut colors = HashMap::with_capacity(sorted_names.len());
    for (index, name) in sorted_names.into_iter().enumerate() {
        colors.insert(name.to_owned(), series_color_at(index));
    }
    colors
}

/// Resolve a deterministic CSS color for a calendar year based on its index in `years`.
pub(super) fn year_color(years: &[i32], year: i32) -> &'static str {
    let index = years.iter().position(|&candidate| candidate == year).unwrap_or(0);
    series_color_at(index)
}

/// Format signed cents concisely for SVG axis ticks (`1.5k€` or `240€`).
pub(super) fn format_compact_euro(cents: i64) -> String {
    let abs_euros = cents.unsigned_abs() as f64 / 100.0;
    let sign = if cents < 0 { "-" } else { "" };
    if abs_euros >= 1000.0 {
        format!("{sign}{:.1}k€", abs_euros / 1000.0)
    } else {
        format!("{sign}{}€", abs_euros.round() as i64)
    }
}

/// Render the chronological monthly net spending bar chart with a 3-month rolling average polyline.
pub(super) fn render_monthly_timeline_svg(monthly: &[MonthlyStats]) -> String {
    if monthly.is_empty() {
        return empty_chart_markup("No monthly data available.");
    }

    let width = 640.0_f64;
    let height = 240.0_f64;
    let pad_left = 56.0_f64;
    let pad_right = 16.0_f64;
    let pad_top = 16.0_f64;
    let pad_bottom = 34.0_f64;
    let plot_width = width - pad_left - pad_right;
    let plot_height = height - pad_top - pad_bottom;
    let max_net = monthly.iter().fold(100_i64, |highest, entry| {
        highest.max(entry.net_cents).max(entry.rolling_3m_avg_cents)
    }) as f64;

    let mut svg = String::with_capacity(4096);
    let _ = write!(svg, r#"<svg viewBox="0 0 {width} {height}" class="chart-svg">"#);
    write_y_grid(
        &mut svg,
        pad_left,
        pad_top,
        width - pad_right,
        plot_height,
        max_net,
        |val| format_compact_euro(val.round() as i64),
    );

    let col_width = plot_width / monthly.len() as f64;
    let bar_width = (col_width * 0.68).clamp(4.0, 34.0);
    let label_step = monthly.len().div_ceil(10).max(1);
    let mut line_points = String::new();

    for (index, entry) in monthly.iter().enumerate() {
        let col_x = (index as f64).mul_add(col_width, pad_left);
        let center_x = col_x + col_width / 2.0;
        let bar_height = (entry.net_cents.max(0) as f64 / max_net) * plot_height;
        let bar_y = pad_top + plot_height - bar_height;
        let rolling_y = scale_y(entry.rolling_3m_avg_cents.max(0) as f64, max_net, pad_top, plot_height);
        if !line_points.is_empty() {
            line_points.push(' ');
        }
        let _ = write!(line_points, "{center_x:.1},{rolling_y:.1}");

        let readout = format!(
            "{} · {} ({}x) · 3m avg {}",
            entry.label,
            format_cents_grouped_euro(entry.net_cents),
            entry.count,
            format_cents_grouped_euro(entry.rolling_3m_avg_cents),
        );
        let tooltip = format!(
            "{}\nNet: {}\nPurchases: {}\nRefunds: {}\n3m avg: {} ({} items)",
            entry.label,
            format_cents_grouped_euro(entry.net_cents),
            format_cents_grouped_euro(entry.gross_cents),
            format_cents_grouped_euro(entry.refunds_cents),
            format_cents_grouped_euro(entry.rolling_3m_avg_cents),
            entry.count,
        );
        let _ = write!(
            svg,
            r#"<g data-chart-col="1" data-chart-readout="{}" data-tooltip="{}">"#,
            escape_xml(&readout),
            escape_xml(&tooltip),
        );
        let _ = write!(
            svg,
            r#"<rect x="{:.1}" y="{bar_y:.1}" width="{bar_width:.1}" height="{bar_height:.1}" rx="2" fill="hsl(var(--teal))" class="chart-bar"/>"#,
            center_x - bar_width / 2.0,
        );
        let _ = write!(
            svg,
            r#"<rect x="{col_x:.1}" y="{pad_top:.1}" width="{col_width:.1}" height="{plot_height:.1}" class="chart-hit"/></g>"#,
        );

        if index % label_step == 0 || index == monthly.len() - 1 {
            let _ = write!(
                svg,
                r#"<text x="{center_x:.1}" y="{:.1}" text-anchor="middle" class="chart-axis-label">{}</text>"#,
                height - 12.0,
                escape_xml(&entry.label),
            );
        }
    }

    if monthly.len() > 1 {
        let _ = write!(
            svg,
            r#"<polyline points="{line_points}" fill="none" stroke="hsl(var(--highlight))" stroke-width="2" pointer-events="none"/>"#
        );
    }
    svg.push_str("</svg>");
    svg
}

/// Render the grouped Jan–Dec year-over-year monthly comparison SVG when spanning multiple years.
pub(super) fn render_monthly_yoy_svg(monthly: &[MonthlyStats], yearly: &[YearlyStats]) -> String {
    if yearly.len() <= 1 || monthly.is_empty() {
        return String::new();
    }

    let years: Vec<i32> = yearly.iter().map(|entry| entry.year).collect();
    let mut grid: HashMap<(i32, i32), &MonthlyStats> = HashMap::with_capacity(monthly.len());
    let mut max_net = 100_i64;
    for entry in monthly {
        grid.insert((entry.year, entry.month), entry);
        max_net = max_net.max(entry.net_cents);
    }

    let width = 640.0_f64;
    let height = 240.0_f64;
    let pad_left = 56.0_f64;
    let pad_right = 16.0_f64;
    let pad_top = 16.0_f64;
    let pad_bottom = 34.0_f64;
    let plot_width = width - pad_left - pad_right;
    let plot_height = height - pad_top - pad_bottom;

    let mut svg = String::with_capacity(4096);
    let _ = write!(svg, r#"<svg viewBox="0 0 {width} {height}" class="chart-svg">"#);
    write_y_grid(
        &mut svg,
        pad_left,
        pad_top,
        width - pad_right,
        plot_height,
        max_net as f64,
        |val| format_compact_euro(val.round() as i64),
    );

    let group_width = plot_width / 12.0;
    let inner_width = ((group_width - 8.0) / years.len() as f64).max(4.0);
    for (month_idx, (month_num, month_name)) in (1_i32..=12).zip(MONTH_SHORT).enumerate() {
        let group_x = (month_idx as f64).mul_add(group_width, pad_left);
        let mut readout_parts = vec![month_name.to_owned()];
        let mut bars = String::new();

        for (year_idx, &year) in years.iter().enumerate() {
            let record = grid.get(&(year, month_num)).copied();
            let net = record.map_or(0, |entry| entry.net_cents.max(0));
            let bar_height = (net as f64 / max_net as f64) * plot_height;
            let bar_x = (year_idx as f64).mul_add(inner_width, group_x + 4.0);
            let _ = write!(
                bars,
                r#"<rect x="{bar_x:.1}" y="{:.1}" width="{:.1}" height="{bar_height:.1}" rx="2" fill="{}" class="chart-bar"/>"#,
                pad_top + plot_height - bar_height,
                (inner_width - 1.5).max(2.0),
                year_color(&years, year),
            );
            if let Some(entry) = record {
                readout_parts.push(format!(
                    "{year}: {} ({}x)",
                    format_cents_grouped_euro(entry.net_cents),
                    entry.count
                ));
            }
        }

        let readout = readout_parts.join(" · ");
        let tooltip = readout_parts.join("\n");
        let _ = write!(
            svg,
            r#"<g data-chart-col="1" data-chart-readout="{}" data-tooltip="{}">{bars}<rect x="{group_x:.1}" y="{pad_top:.1}" width="{group_width:.1}" height="{plot_height:.1}" class="chart-hit"/></g>"#,
            escape_xml(&readout),
            escape_xml(&tooltip),
        );
        let _ = write!(
            svg,
            r#"<text x="{:.1}" y="{:.1}" text-anchor="middle" class="chart-axis-label">{month_name}</text>"#,
            group_x + group_width / 2.0,
            height - 12.0,
        );
    }

    svg.push_str("</svg>");
    svg
}

/// Render the cumulative spending SVG (single area curve or overlaid per-year trajectories).
pub(super) fn render_cumulative_svg(monthly: &[MonthlyStats], yearly: &[YearlyStats]) -> String {
    if monthly.is_empty() {
        return empty_chart_markup("No data for cumulative curve.");
    }
    if yearly.len() > 1 {
        render_cumulative_multi_year_svg(monthly, yearly)
    } else {
        render_cumulative_single_year_svg(monthly)
    }
}

/// Render the clickable category donut SVG chart via `cli_tools_web::charts`.
pub(super) fn render_category_donut_svg(
    categories: &[CategoryStats],
    net_total_cents: i64,
    category_colors: &HashMap<String, &'static str>,
) -> String {
    let entries: Vec<(&CategoryStats, String, String, &'static str)> = categories
        .iter()
        .filter(|entry| entry.net_cents > 0)
        .map(|entry| {
            let color = category_colors
                .get(&entry.name)
                .copied()
                .unwrap_or_else(|| series_color_at(0));
            let readout = format!(
                "{} · {} ({:.1}%)",
                entry.name,
                format_cents_grouped_euro(entry.net_cents),
                entry.share_percent
            );
            let tooltip = format!(
                "{}\n{} ({:.1}%)\n{} items",
                entry.name,
                format_cents_grouped_euro(entry.net_cents),
                entry.share_percent,
                entry.count
            );
            (entry, readout, tooltip, color)
        })
        .collect();

    let slices: Vec<DonutSlice<'_>> = entries
        .iter()
        .map(|(entry, readout, tooltip, color)| DonutSlice {
            value: entry.net_cents as f64,
            fill: color,
            readout,
            tooltip,
            data_attribute: Some(("data-filter-category", entry.name.as_str())),
        })
        .collect();

    let total_label = format_compact_euro(net_total_cents);
    render_donut_chart_svg(
        &slices,
        &DonutOptions {
            center_label: "TOTAL",
            center_value: &total_label,
            empty_message: "No category data.",
            ..DonutOptions::default()
        },
    )
}

/// Render the Monday through Sunday weekday spending vertical bar chart via `cli_tools_web::charts`.
pub(super) fn render_weekday_svg(weekdays: &[WeekdayStats; 7]) -> String {
    let prepared: Vec<(&WeekdayStats, &'static str, String, String)> = weekdays
        .iter()
        .enumerate()
        .map(|(index, day)| {
            let fill = if index >= 5 {
                "hsl(var(--purple))"
            } else {
                "hsl(var(--accent))"
            };
            let readout = format!(
                "{} · {} ({:.1}%, {}x)",
                day.short_name,
                format_cents_grouped_euro(day.net_cents),
                day.share_percent,
                day.count,
            );
            let tooltip = format!(
                "{}\n{} ({:.1}%)\n{} transactions",
                day.name,
                format_cents_grouped_euro(day.net_cents),
                day.share_percent,
                day.count,
            );
            (day, fill, readout, tooltip)
        })
        .collect();

    let items: Vec<VerticalBarItem<'_>> = prepared
        .iter()
        .map(|(day, fill, readout, tooltip)| VerticalBarItem {
            label: &day.short_name,
            value: day.net_cents.max(0) as f64,
            fill,
            readout,
            tooltip,
            data_attribute: None,
        })
        .collect();

    render_vertical_bar_chart_svg(
        &items,
        &VerticalBarOptions {
            width: 520.0,
            height: 210.0,
            pad_left: 52.0,
            pad_right: 14.0,
            pad_top: 16.0,
            pad_bottom: 30.0,
            bar_width_ratio: 0.56,
            min_max_value: 100.0,
            empty_message: "No weekday data.",
        },
        |val| format_compact_euro(val.round() as i64),
    )
}

/// Render clickable top-15 horizontal merchant bars ranked by spend or frequency.
pub(super) fn render_merchants_svg(
    merchants: &[MerchantStats],
    by_frequency: bool,
    category_colors: &HashMap<String, &'static str>,
) -> String {
    let slice = merchants.get(..15).unwrap_or(merchants);
    let prepared: Vec<(&MerchantStats, f64, &'static str, String, String, String)> = slice
        .iter()
        .map(|entry| {
            let metric_val = if by_frequency {
                entry.count as f64
            } else {
                entry.net_cents.max(0) as f64
            };
            let color = category_colors
                .get(&entry.category)
                .copied()
                .unwrap_or_else(|| series_color_at(0));
            let readout = format!(
                "{} · {} ({}x, avg {})",
                entry.name,
                format_cents_grouped_euro(entry.net_cents),
                entry.count,
                format_cents_grouped_euro(entry.average_cents),
            );
            let tooltip = format!(
                "{} [{}]\nTotal: {} ({:.1}%)\nCount: {} · Avg: {}",
                entry.name,
                entry.category,
                format_cents_grouped_euro(entry.net_cents),
                entry.share_percent,
                entry.count,
                format_cents_grouped_euro(entry.average_cents),
            );
            let right_text = if by_frequency {
                format!("{}x · {}", entry.count, format_cents_grouped_euro(entry.net_cents))
            } else {
                format!(
                    "{} ({:.1}%)",
                    format_cents_grouped_euro(entry.net_cents),
                    entry.share_percent
                )
            };
            (entry, metric_val, color, right_text, readout, tooltip)
        })
        .collect();

    let items: Vec<HorizontalBarItem<'_>> = prepared
        .iter()
        .map(
            |(entry, value, color, right_text, readout, tooltip)| HorizontalBarItem {
                label: &entry.name,
                value: *value,
                fill: color,
                right_text,
                readout,
                tooltip,
                data_attribute: Some(("data-filter-merchant", entry.name.as_str())),
            },
        )
        .collect();

    render_horizontal_bar_chart_svg(
        &items,
        &HorizontalBarOptions {
            empty_message: "No merchant data available.",
            ..HorizontalBarOptions::default()
        },
    )
}

/// Render overlaid per-year cumulative trajectories across Jan–Dec.
fn render_cumulative_multi_year_svg(monthly: &[MonthlyStats], yearly: &[YearlyStats]) -> String {
    let width = 640.0_f64;
    let height = 240.0_f64;
    let pad_left = 56.0_f64;
    let pad_right = 16.0_f64;
    let pad_top = 16.0_f64;
    let pad_bottom = 34.0_f64;
    let plot_width = width - pad_left - pad_right;
    let plot_height = height - pad_top - pad_bottom;

    let years: Vec<i32> = yearly.iter().map(|entry| entry.year).collect();
    let mut per_year: HashMap<i32, [i64; 12]> = HashMap::with_capacity(years.len());
    let mut max_cum = 100_i64;

    for &year in &years {
        let mut running = 0_i64;
        let mut values = [0_i64; 12];
        for (month_num, slot) in (1_i32..=12).zip(values.iter_mut()) {
            if let Some(entry) = monthly
                .iter()
                .find(|candidate| candidate.year == year && candidate.month == month_num)
            {
                running += entry.net_cents;
            }
            *slot = running;
            max_cum = max_cum.max(running);
        }
        per_year.insert(year, values);
    }

    let mut svg = String::with_capacity(4096);
    let _ = write!(svg, r#"<svg viewBox="0 0 {width} {height}" class="chart-svg">"#);
    write_y_grid(
        &mut svg,
        pad_left,
        pad_top,
        width - pad_right,
        plot_height,
        max_cum as f64,
        |val| format_compact_euro(val.round() as i64),
    );

    for &year in &years {
        if let Some(values) = per_year.get(&year) {
            let mut points = String::new();
            for (month_idx, &value) in values.iter().enumerate() {
                let x_pos = (month_idx as f64 / 11.0).mul_add(plot_width, pad_left);
                let y_pos = scale_y(value.max(0) as f64, max_cum as f64, pad_top, plot_height);
                if !points.is_empty() {
                    points.push(' ');
                }
                let _ = write!(points, "{x_pos:.1},{y_pos:.1}");
            }
            let _ = write!(
                svg,
                r#"<polyline points="{points}" fill="none" stroke="{}" stroke-width="2.2"/>"#,
                year_color(&years, year),
            );
        }
    }

    for (month_idx, month_name) in MONTH_SHORT.iter().enumerate() {
        let center_x = (month_idx as f64 / 11.0).mul_add(plot_width, pad_left);
        let mut parts = vec![(*month_name).to_owned()];
        for &year in &years {
            let value = per_year
                .get(&year)
                .and_then(|series| series.get(month_idx))
                .copied()
                .unwrap_or(0);
            parts.push(format!("{year}: {}", format_cents_grouped_euro(value)));
        }
        let _ = write!(
            svg,
            r#"<g data-chart-col="1" data-chart-readout="{}" data-tooltip="{}"><rect x="{:.1}" y="{pad_top:.1}" width="{:.1}" height="{plot_height:.1}" class="chart-hit"/></g>"#,
            escape_xml(&parts.join(" · ")),
            escape_xml(&parts.join("\n")),
            center_x - plot_width / 24.0,
            plot_width / 12.0,
        );
        let _ = write!(
            svg,
            r#"<text x="{center_x:.1}" y="{:.1}" text-anchor="middle" class="chart-axis-label">{month_name}</text>"#,
            height - 12.0,
        );
    }

    svg.push_str("</svg>");
    svg
}

/// Render a single-year cumulative area and polyline curve.
fn render_cumulative_single_year_svg(monthly: &[MonthlyStats]) -> String {
    let width = 640.0_f64;
    let height = 240.0_f64;
    let pad_left = 56.0_f64;
    let pad_right = 16.0_f64;
    let pad_top = 16.0_f64;
    let pad_bottom = 34.0_f64;
    let plot_width = width - pad_left - pad_right;
    let plot_height = height - pad_top - pad_bottom;

    let mut running_total = 0_i64;
    let mut points: Vec<(&str, i64, i64)> = Vec::with_capacity(monthly.len());
    for entry in monthly {
        running_total += entry.net_cents;
        points.push((entry.label.as_str(), running_total, entry.net_cents));
    }
    let max_val = points
        .iter()
        .map(|&(_, cumulative, _)| cumulative)
        .max()
        .unwrap_or(100)
        .max(100) as f64;

    let mut svg = String::with_capacity(4096);
    let _ = write!(svg, r#"<svg viewBox="0 0 {width} {height}" class="chart-svg">"#);
    write_y_grid(
        &mut svg,
        pad_left,
        pad_top,
        width - pad_right,
        plot_height,
        max_val,
        |val| format_compact_euro(val.round() as i64),
    );

    let coords: Vec<(f64, f64, &str, i64, i64)> = points
        .iter()
        .enumerate()
        .map(|(index, &(label, cumulative, net))| {
            let x_pos = if points.len() == 1 {
                pad_left + plot_width / 2.0
            } else {
                (index as f64 / (points.len() - 1) as f64).mul_add(plot_width, pad_left)
            };
            let y_pos = scale_y(cumulative.max(0) as f64, max_val, pad_top, plot_height);
            (x_pos, y_pos, label, cumulative, net)
        })
        .collect();

    if coords.len() > 1
        && let (Some(first), Some(last)) = (coords.first(), coords.last())
    {
        let mut area = format!("M {:.1} {:.1}", first.0, pad_top + plot_height);
        let mut poly = String::new();
        for &(x_pos, y_pos, _, _, _) in &coords {
            let _ = write!(area, " L {x_pos:.1} {y_pos:.1}");
            if !poly.is_empty() {
                poly.push(' ');
            }
            let _ = write!(poly, "{x_pos:.1},{y_pos:.1}");
        }
        let _ = write!(area, " L {:.1} {:.1} Z", last.0, pad_top + plot_height);
        let _ = write!(svg, r#"<path d="{area}" fill="hsl(var(--accent) / 0.12)"/>"#);
        let _ = write!(
            svg,
            r#"<polyline points="{poly}" fill="none" stroke="hsl(var(--accent))" stroke-width="2.2"/>"#
        );
    }

    let label_step = coords.len().div_ceil(8).max(1);
    for (index, &(x_pos, y_pos, label, cumulative, net)) in coords.iter().enumerate() {
        let readout = format!(
            "{label} · Cumulative {} (+{})",
            format_cents_grouped_euro(cumulative),
            format_cents_grouped_euro(net)
        );
        let tooltip = format!(
            "{label}\nCumulative: {}\nMonth net: {}",
            format_cents_grouped_euro(cumulative),
            format_cents_grouped_euro(net)
        );
        let _ = write!(
            svg,
            r#"<g data-chart-col="1" data-chart-readout="{}" data-tooltip="{}"><circle cx="{x_pos:.1}" cy="{y_pos:.1}" r="3.5" fill="hsl(var(--accent))" class="chart-bar"/><circle cx="{x_pos:.1}" cy="{y_pos:.1}" r="12" class="chart-hit"/></g>"#,
            escape_xml(&readout),
            escape_xml(&tooltip),
        );
        if index % label_step == 0 || index == coords.len() - 1 {
            let _ = write!(
                svg,
                r#"<text x="{x_pos:.1}" y="{:.1}" text-anchor="middle" class="chart-axis-label">{}</text>"#,
                height - 12.0,
                escape_xml(label),
            );
        }
    }

    svg.push_str("</svg>");
    svg
}

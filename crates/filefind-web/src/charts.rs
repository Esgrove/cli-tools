//! Inline SVG chart builders for the filefind web dashboard.
//!
//! Uses shared primitives from [`cli_tools_web::charts`]
//! so every chart inherits the `@cli-tools/web-theme` palette, hover readouts, and floating tooltips.

use cli_tools_common::format_size;
use cli_tools_web::charts::{
    DonutOptions, DonutSlice, HorizontalBarItem, HorizontalBarOptions, VerticalBarItem, VerticalBarOptions,
    render_donut_chart_svg, render_horizontal_bar_chart_svg, render_vertical_bar_chart_svg, series_color_at,
};
use filefind_common::{CategoryBreakdown, ExtensionBreakdown, HistogramBucket};

/// Width of one histogram column in the SVG viewBox, wide enough for a compact bucket label.
const HISTOGRAM_COLUMN_WIDTH: f64 = 72.0;

/// Narrowest histogram viewBox, so charts with few buckets keep readable bars.
const HISTOGRAM_MIN_WIDTH: f64 = 560.0;

/// Left padding of the histogram viewBox reserved for the Y-axis tick labels.
const HISTOGRAM_PAD_LEFT: f64 = 64.0;

/// Right padding of the histogram viewBox.
const HISTOGRAM_PAD_RIGHT: f64 = 16.0;

/// Render a donut chart summarizing bytes by file category.
#[must_use]
pub fn render_category_donut_svg(categories: &[CategoryBreakdown], total_bytes: u64) -> String {
    let mut prepared: Vec<(f64, String, String, String)> = Vec::with_capacity(categories.len());
    for breakdown in categories {
        if breakdown.total_bytes == 0 {
            continue;
        }
        let share_percent = f64::from(breakdown.share_bps) / 100.0;
        let size_label = format_size(breakdown.total_bytes);
        let readout = format!(
            "{} · {size_label} ({share_percent:.1}%) · {} files",
            breakdown.label,
            format_count(breakdown.file_count)
        );
        let tooltip = format!(
            "{}\n{size_label} ({share_percent:.1}%)\n{} files",
            breakdown.label,
            format_count(breakdown.file_count)
        );
        prepared.push((
            breakdown.total_bytes as f64,
            readout,
            tooltip,
            breakdown.category.clone(),
        ));
    }

    let slices: Vec<DonutSlice<'_>> = prepared
        .iter()
        .enumerate()
        .map(|(index, entry)| DonutSlice {
            value: entry.0,
            fill: series_color_at(index),
            readout: &entry.1,
            tooltip: &entry.2,
            data_attribute: Some(("data-category", &entry.3)),
        })
        .collect();

    let center_value = format_size(total_bytes);
    render_donut_chart_svg(
        &slices,
        &DonutOptions {
            size: 204.0,
            radius: 70.0,
            stroke_width: 24.0,
            center_label: "INDEXED",
            center_value: &center_value,
            empty_message: "No file data indexed yet.",
        },
    )
}

/// Render a horizontal ranked bar chart for top file extensions (ranked by bytes or file count).
#[must_use]
pub fn render_top_extensions_svg(extensions: &[ExtensionBreakdown], by_count: bool) -> String {
    let mut rows: Vec<(String, f64, String, String, String, String)> = Vec::with_capacity(extensions.len());
    for entry in extensions {
        let display = if entry.extension == "(none)" {
            "(no extension)".to_string()
        } else {
            format!(".{}", entry.extension)
        };
        let size_label = format_size(entry.total_bytes);
        let count_label = format!("{} files", format_count(entry.file_count));
        let share_percent = f64::from(entry.share_bps) / 100.0;
        let right_text = if by_count {
            count_label.clone()
        } else {
            size_label.clone()
        };
        let metric_value = if by_count {
            entry.file_count as f64
        } else {
            entry.total_bytes as f64
        };
        let readout = format!("{display} · {size_label} ({share_percent:.1}%) · {count_label}");
        let tooltip = format!("{display}\n{size_label} ({share_percent:.1}%)\n{count_label}");
        rows.push((
            display,
            metric_value,
            right_text,
            readout,
            tooltip,
            entry.extension.clone(),
        ));
    }

    let items: Vec<HorizontalBarItem<'_>> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| HorizontalBarItem {
            label: &row.0,
            value: row.1,
            fill: series_color_at(index),
            right_text: &row.2,
            readout: &row.3,
            tooltip: &row.4,
            data_attribute: Some(("data-extension", &row.5)),
        })
        .collect();

    render_horizontal_bar_chart_svg(
        &items,
        &HorizontalBarOptions {
            width: 760.0,
            row_height: 24.0,
            label_width: 130.0,
            value_width: 120.0,
            max_label_chars: 18,
            empty_message: "No extensions found in the current scope.",
        },
    )
}

/// Render a vertical histogram bar chart for file size or modification age buckets.
#[must_use]
pub fn render_histogram_svg(buckets: &[HistogramBucket], by_bytes: bool, data_attr_name: &str) -> String {
    let mut prepared: Vec<(String, f64, String, String, String)> = Vec::with_capacity(buckets.len());
    for bucket in buckets {
        let size_label = format_size(bucket.total_bytes);
        let count_label = format!("{} files", format_count(bucket.count));
        let metric_value = if by_bytes {
            bucket.total_bytes as f64
        } else {
            bucket.count as f64
        };
        let readout = format!("{} · {count_label} · {size_label}", bucket.label);
        let tooltip = format!("{}\n{count_label}\n{size_label}", bucket.label);
        prepared.push((bucket.label.clone(), metric_value, readout, tooltip, bucket.key.clone()));
    }

    let items: Vec<VerticalBarItem<'_>> = prepared
        .iter()
        .map(|row| VerticalBarItem {
            label: &row.0,
            value: row.1,
            fill: series_color_at(0),
            readout: &row.2,
            tooltip: &row.3,
            data_attribute: Some((data_attr_name, &row.4)),
        })
        .collect();

    let column_count = u32::try_from(items.len()).unwrap_or(u32::MAX);
    let width = f64::mul_add(
        f64::from(column_count),
        HISTOGRAM_COLUMN_WIDTH,
        HISTOGRAM_PAD_LEFT + HISTOGRAM_PAD_RIGHT,
    )
    .max(HISTOGRAM_MIN_WIDTH);

    render_vertical_bar_chart_svg(
        &items,
        &VerticalBarOptions {
            width,
            height: 240.0,
            pad_left: HISTOGRAM_PAD_LEFT,
            pad_right: HISTOGRAM_PAD_RIGHT,
            pad_top: 16.0,
            pad_bottom: 34.0,
            bar_width_ratio: 0.62,
            min_max_value: 1.0,
            empty_message: "No distribution data available.",
        },
        move |value| {
            if by_bytes {
                format_compact_bytes(value)
            } else {
                format_compact_count(value)
            }
        },
    )
}

/// Format an integer count with comma grouping for readouts and tooltips.
#[must_use]
pub fn format_count(count: u64) -> String {
    let raw = count.to_string();
    let len = raw.len();
    if len <= 3 {
        return raw;
    }
    let mut formatted = String::with_capacity(len + len / 3);
    for (index, character) in raw.chars().enumerate() {
        let remaining = len - index;
        if index > 0 && remaining.is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(character);
    }
    formatted
}

/// Format a floating-point byte tick concisely for Y-axis labels.
fn format_compact_bytes(value: f64) -> String {
    if !value.is_finite() || value <= 0.0 {
        return "0 B".to_string();
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "value is finite and positive after the guard above"
    )]
    let bytes = value.round() as u64;
    format_size(bytes)
}

/// Format a floating-point file count tick concisely for Y-axis labels.
fn format_compact_count(value: f64) -> String {
    if !value.is_finite() || value <= 0.0 {
        return "0".to_string();
    }
    if value >= 1_000_000.0 {
        format!("{:.1}M", value / 1_000_000.0)
    } else if value >= 1_000.0 {
        format!("{:.1}k", value / 1_000.0)
    } else {
        format!("{value:.0}")
    }
}

#[cfg(test)]
mod test_charts {
    use super::*;

    #[test]
    fn renders_non_empty_svg_for_categories_extensions_and_histograms() {
        let categories = vec![CategoryBreakdown {
            category: "video".to_string(),
            label: "Video".to_string(),
            file_count: 12,
            total_bytes: 4_000_000,
            share_bps: 8000,
        }];
        let cat_svg = render_category_donut_svg(&categories, 5_000_000);
        assert!(cat_svg.starts_with("<svg"));
        assert!(cat_svg.contains(r#"data-category="video""#));

        let extensions = vec![ExtensionBreakdown {
            extension: "mkv".to_string(),
            category: "video".to_string(),
            file_count: 12,
            total_bytes: 4_000_000,
            share_bps: 8000,
        }];
        let ext_svg = render_top_extensions_svg(&extensions, false);
        assert!(ext_svg.starts_with("<svg"));
        assert!(ext_svg.contains(r#"data-extension="mkv""#));

        let buckets = vec![HistogramBucket {
            key: "1m_10m".to_string(),
            label: "1–10 MB".to_string(),
            count: 5,
            total_bytes: 20_000_000,
        }];
        let hist_svg = render_histogram_svg(&buckets, false, "data-size-bucket");
        assert!(hist_svg.starts_with("<svg"));
        assert!(hist_svg.contains(r#"data-size-bucket="1m_10m""#));
    }

    #[test]
    fn formats_large_counts_with_commas() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_234_567), "1,234,567");
    }
}

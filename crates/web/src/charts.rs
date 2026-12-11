//! Reusable inline SVG chart primitives styled with `@cli-tools/web-theme` CSS custom properties.
//!
//! Charts emit lightweight `<svg>` markup with `data-chart-col`, `data-chart-readout`,
//! and `data-tooltip` attributes so the shared hover script binds readouts and floating tooltips automatically.

use std::f64::consts::PI;
use std::fmt::Write as _;

/// Ordered chart series CSS color tokens shared between SVG charts and HTML legend badges.
pub const SERIES_COLORS: [&str; 10] = [
    "hsl(var(--accent))",
    "hsl(var(--teal))",
    "hsl(var(--highlight))",
    "hsl(var(--purple))",
    "hsl(var(--positive))",
    "hsl(var(--series-magenta))",
    "hsl(var(--series-amber))",
    "hsl(var(--series-lime))",
    "hsl(var(--series-coral))",
    "hsl(var(--muted-foreground))",
];

/// Narrowest vertical chart column that fits its own axis label, so every column gets one.
const MIN_LABELED_COLUMN_WIDTH: f64 = 56.0;

/// Most axis labels a vertical chart shows when its columns are too narrow to label each one.
const MAX_CROWDED_AXIS_LABELS: usize = 12;

/// One bar in a vertical bar chart.
pub struct VerticalBarItem<'a> {
    /// Short label shown on the X axis beneath the bar.
    pub label: &'a str,
    /// Non-negative numeric value determining the bar height.
    pub value: f64,
    /// CSS color string used for the bar fill.
    pub fill: &'a str,
    /// Single-line readout displayed in the panel header on hover.
    pub readout: &'a str,
    /// Multi-line tooltip text shown in the floating tooltip on hover.
    pub tooltip: &'a str,
    /// Optional `data-*` attribute name and value placed on the bar's `<g>` element.
    pub data_attribute: Option<(&'a str, &'a str)>,
}

/// Layout options for [`render_vertical_bar_chart_svg`].
pub struct VerticalBarOptions<'a> {
    /// SVG viewBox width in pixels.
    pub width: f64,
    /// SVG viewBox height in pixels.
    pub height: f64,
    /// Left padding reserved for Y-axis tick labels.
    pub pad_left: f64,
    /// Right padding inside the viewBox.
    pub pad_right: f64,
    /// Top padding inside the viewBox.
    pub pad_top: f64,
    /// Bottom padding reserved for X-axis labels.
    pub pad_bottom: f64,
    /// Fraction of each column width occupied by the bar rectangle.
    pub bar_width_ratio: f64,
    /// Minimum ceiling value used to avoid division by zero on all-zero datasets.
    pub min_max_value: f64,
    /// Message rendered when `items` is empty.
    pub empty_message: &'a str,
}

/// One row in a horizontal bar chart.
pub struct HorizontalBarItem<'a> {
    /// Full display label shown on the left (truncated to `max_label_chars`).
    pub label: &'a str,
    /// Non-negative numeric value determining the bar width.
    pub value: f64,
    /// CSS color string used for the bar fill.
    pub fill: &'a str,
    /// Formatted value label aligned to the right edge of the row.
    pub right_text: &'a str,
    /// Single-line readout displayed in the panel header on hover.
    pub readout: &'a str,
    /// Multi-line tooltip text shown in the floating tooltip on hover.
    pub tooltip: &'a str,
    /// Optional `data-*` attribute name and value placed on the row's `<g>` element.
    pub data_attribute: Option<(&'a str, &'a str)>,
}

/// Layout options for [`render_horizontal_bar_chart_svg`].
pub struct HorizontalBarOptions<'a> {
    /// SVG viewBox width in pixels.
    pub width: f64,
    /// Height of each horizontal row in pixels.
    pub row_height: f64,
    /// Width reserved for left labels before the bar starts.
    pub label_width: f64,
    /// Width reserved for right-aligned value text.
    pub value_width: f64,
    /// Maximum character count for left labels before adding an ellipsis.
    pub max_label_chars: usize,
    /// Message rendered when `items` is empty.
    pub empty_message: &'a str,
}

/// One slice in a donut chart.
pub struct DonutSlice<'a> {
    /// Non-negative numeric value proportional to slice arc length.
    pub value: f64,
    /// CSS color string used for the slice stroke.
    pub fill: &'a str,
    /// Single-line readout displayed in the panel header on hover.
    pub readout: &'a str,
    /// Multi-line tooltip text shown in the floating tooltip on hover.
    pub tooltip: &'a str,
    /// Optional `data-*` attribute name and value placed on the slice's `<g>` element.
    pub data_attribute: Option<(&'a str, &'a str)>,
}

/// Layout options for [`render_donut_chart_svg`].
pub struct DonutOptions<'a> {
    /// Width and height of the square SVG viewBox in pixels.
    pub size: f64,
    /// Radius of the donut ring center line.
    pub radius: f64,
    /// Stroke width of the donut ring.
    pub stroke_width: f64,
    /// Small uppercase label displayed in the center above `center_value`.
    pub center_label: &'a str,
    /// Prominent value displayed in the center of the donut.
    pub center_value: &'a str,
    /// Message rendered when no slice has a positive value.
    pub empty_message: &'a str,
}

impl Default for VerticalBarOptions<'_> {
    fn default() -> Self {
        Self {
            width: 560.0,
            height: 220.0,
            pad_left: 56.0,
            pad_right: 16.0,
            pad_top: 16.0,
            pad_bottom: 32.0,
            bar_width_ratio: 0.62,
            min_max_value: 1.0,
            empty_message: "No chart data available.",
        }
    }
}

impl Default for HorizontalBarOptions<'_> {
    fn default() -> Self {
        Self {
            width: 960.0,
            row_height: 24.0,
            label_width: 240.0,
            value_width: 135.0,
            max_label_chars: 30,
            empty_message: "No chart data available.",
        }
    }
}

impl Default for DonutOptions<'_> {
    fn default() -> Self {
        Self {
            size: 196.0,
            radius: 68.0,
            stroke_width: 24.0,
            center_label: "TOTAL",
            center_value: "0",
            empty_message: "No data available.",
        }
    }
}

/// Return the series color at `index` modulo the palette length without panicking.
#[must_use]
pub fn series_color_at(index: usize) -> &'static str {
    SERIES_COLORS
        .get(index % SERIES_COLORS.len())
        .copied()
        .unwrap_or("hsl(var(--accent))")
}

/// Escape XML special characters for safe SVG text and attribute values.
#[must_use]
pub fn escape_xml(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            '\n' => escaped.push_str("&#10;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

/// Truncate a label cleanly by character count, appending an ellipsis when shortened.
#[must_use]
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}

/// Render an empty-state placeholder block when a chart has no series data.
#[must_use]
pub fn empty_chart_markup(message: &str) -> String {
    format!(r#"<div class="empty-state">{}</div>"#, escape_xml(message))
}

/// Convert a non-negative data value into its SVG Y coordinate inside `[pad_top, pad_top + plot_height]`.
#[must_use]
pub fn scale_y(value: f64, max_value: f64, pad_top: f64, plot_height: f64) -> f64 {
    if max_value <= 0.0 {
        return pad_top + plot_height;
    }
    (value / max_value).mul_add(-plot_height, pad_top + plot_height)
}

/// Write horizontal grid lines and left Y-axis tick labels onto `svg`.
pub fn write_y_grid(
    svg: &mut String,
    pad_left: f64,
    pad_top: f64,
    x_end: f64,
    plot_height: f64,
    max_value: f64,
    format_tick: impl Fn(f64) -> String,
) {
    for step in 0..=4 {
        let value = (max_value / 4.0) * f64::from(step);
        let y_pos = scale_y(value, max_value, pad_top, plot_height);
        let _ = write!(
            svg,
            r#"<line x1="{pad_left:.1}" y1="{y_pos:.1}" x2="{x_end:.1}" y2="{y_pos:.1}" class="chart-grid-line"/>"#
        );
        let _ = write!(
            svg,
            r#"<text x="{:.1}" y="{:.1}" text-anchor="end" class="chart-axis-label">{}</text>"#,
            pad_left - 6.0,
            y_pos + 3.0,
            escape_xml(&format_tick(value)),
        );
    }
}

/// Render a vertical bar chart with Y-axis grid lines and hover readouts.
#[must_use]
pub fn render_vertical_bar_chart_svg(
    items: &[VerticalBarItem<'_>],
    options: &VerticalBarOptions<'_>,
    format_tick: impl Fn(f64) -> String,
) -> String {
    if items.is_empty() {
        return empty_chart_markup(options.empty_message);
    }

    let plot_width = options.width - options.pad_left - options.pad_right;
    let plot_height = options.height - options.pad_top - options.pad_bottom;
    let max_value = items
        .iter()
        .map(|item| item.value.max(0.0))
        .fold(options.min_max_value.max(1.0), f64::max);

    let mut svg = String::with_capacity(2048);
    let _ = write!(
        svg,
        r#"<svg viewBox="0 0 {} {}" class="chart-svg">"#,
        options.width, options.height
    );
    write_y_grid(
        &mut svg,
        options.pad_left,
        options.pad_top,
        options.width - options.pad_right,
        plot_height,
        max_value,
        format_tick,
    );

    let column_width = plot_width / items.len() as f64;
    let bar_width = (column_width * options.bar_width_ratio).clamp(4.0, 54.0);
    let label_step = if column_width >= MIN_LABELED_COLUMN_WIDTH {
        1
    } else {
        items.len().div_ceil(MAX_CROWDED_AXIS_LABELS).max(1)
    };

    for (index, item) in items.iter().enumerate() {
        let column_x = (index as f64).mul_add(column_width, options.pad_left);
        let center_x = column_x + column_width / 2.0;
        let clamped_value = item.value.max(0.0);
        let bar_height = (clamped_value / max_value) * plot_height;
        let bar_y = options.pad_top + plot_height - bar_height;

        write_group_open(&mut svg, item.data_attribute, item.readout, item.tooltip);
        let _ = write!(
            svg,
            r#"<rect x="{:.1}" y="{bar_y:.1}" width="{bar_width:.1}" height="{bar_height:.1}" rx="2" fill="{}" class="chart-bar"/><rect x="{column_x:.1}" y="{:.1}" width="{column_width:.1}" height="{plot_height:.1}" class="chart-hit"/></g>"#,
            center_x - bar_width / 2.0,
            item.fill,
            options.pad_top,
        );

        if index % label_step == 0 || index == items.len() - 1 {
            let _ = write!(
                svg,
                r#"<text x="{center_x:.1}" y="{:.1}" text-anchor="middle" class="chart-axis-label">{}</text>"#,
                options.height - 10.0,
                escape_xml(item.label),
            );
        }
    }

    svg.push_str("</svg>");
    svg
}

/// Render a horizontal ranked bar chart with truncated left labels and right-aligned values.
#[must_use]
pub fn render_horizontal_bar_chart_svg(items: &[HorizontalBarItem<'_>], options: &HorizontalBarOptions<'_>) -> String {
    if items.is_empty() {
        return empty_chart_markup(options.empty_message);
    }

    let height = (items.len() as f64).mul_add(options.row_height, 12.0);
    let bar_area = (options.width - options.label_width - options.value_width - 16.0).max(20.0);
    let max_metric = items.iter().map(|item| item.value.max(0.0)).fold(1.0_f64, f64::max);

    let mut svg = String::with_capacity(4096);
    let _ = write!(
        svg,
        r#"<svg viewBox="0 0 {} {height}" class="chart-svg">"#,
        options.width
    );

    for (index, item) in items.iter().enumerate() {
        let row_y = (index as f64).mul_add(options.row_height, 6.0);
        let bar_width = ((item.value.max(0.0) / max_metric) * bar_area).max(2.0);
        let label = truncate_chars(item.label, options.max_label_chars);

        write_group_open(&mut svg, item.data_attribute, item.readout, item.tooltip);
        let _ = write!(
            svg,
            r#"<rect x="0" y="{:.1}" width="{}" height="{}" class="chart-hit"/><text x="4" y="{:.1}" class="chart-axis-label" fill="hsl(var(--foreground))">{}</text><rect x="{}" y="{:.1}" width="{bar_width:.1}" height="13" rx="2" fill="{}" class="chart-bar"/><text x="{:.1}" y="{:.1}" text-anchor="end" class="chart-axis-label">{}</text></g>"#,
            row_y - 2.0,
            options.width,
            options.row_height,
            row_y + 13.0,
            escape_xml(&label),
            options.label_width,
            row_y + 3.0,
            item.fill,
            options.width - 4.0,
            row_y + 13.0,
            escape_xml(item.right_text),
        );
    }

    svg.push_str("</svg>");
    svg
}

/// Render a donut chart with proportional stroke-dash segments and centered summary text.
#[must_use]
pub fn render_donut_chart_svg(slices: &[DonutSlice<'_>], options: &DonutOptions<'_>) -> String {
    let positives: Vec<&DonutSlice<'_>> = slices.iter().filter(|slice| slice.value > 0.0).collect();
    if positives.is_empty() {
        return empty_chart_markup(options.empty_message);
    }

    let total_positive: f64 = positives.iter().map(|slice| slice.value).sum();
    let center = options.size / 2.0;
    let circumference = 2.0 * PI * options.radius;
    let mut offset = 0.0_f64;

    let mut svg = String::with_capacity(2048);
    let _ = write!(
        svg,
        r#"<svg viewBox="0 0 {} {}" class="chart-svg" style="max-width:{}px;margin:0 auto">"#,
        options.size, options.size, options.size
    );

    for slice in positives {
        let fraction = slice.value / total_positive;
        let dash = fraction * circumference;
        write_group_open(&mut svg, slice.data_attribute, slice.readout, slice.tooltip);
        let _ = write!(
            svg,
            r#"<circle cx="{center}" cy="{center}" r="{}" fill="none" stroke="{}" stroke-width="{}" stroke-dasharray="{dash:.2} {:.2}" stroke-dashoffset="{:.2}" transform="rotate(-90 {center} {center})" class="chart-bar"/></g>"#,
            options.radius,
            slice.fill,
            options.stroke_width,
            circumference - dash,
            -offset,
        );
        offset += dash;
    }

    let _ = write!(
        svg,
        r#"<text x="{center}" y="{:.1}" text-anchor="middle" class="chart-axis-label">{}</text>"#,
        center - 3.0,
        escape_xml(options.center_label),
    );
    let _ = write!(
        svg,
        r#"<text x="{center}" y="{:.1}" text-anchor="middle" fill="hsl(var(--foreground))" style="font-family:var(--font-display);font-size:13px;font-weight:700">{}</text>"#,
        center + 14.0,
        escape_xml(options.center_value),
    );
    svg.push_str("</svg>");
    svg
}

/// Write an opening `<g data-chart-col="1" ...>` tag with optional custom `data-*` attribute.
fn write_group_open(svg: &mut String, data_attribute: Option<(&str, &str)>, readout: &str, tooltip: &str) {
    svg.push_str(r#"<g data-chart-col="1""#);
    if let Some((attr_name, attr_value)) = data_attribute {
        let _ = write!(svg, r#" {attr_name}="{}""#, escape_xml(attr_value));
    }
    let _ = write!(
        svg,
        r#" data-chart-readout="{}" data-tooltip="{}">"#,
        escape_xml(readout),
        escape_xml(tooltip),
    );
}

#[cfg(test)]
mod test_svg_primitives {
    use super::*;

    #[test]
    fn series_color_wraps_without_panicking() {
        assert_eq!(series_color_at(0), SERIES_COLORS[0]);
        assert_eq!(series_color_at(SERIES_COLORS.len()), SERIES_COLORS[0]);
        assert_eq!(series_color_at(SERIES_COLORS.len() + 2), SERIES_COLORS[2]);
    }

    #[test]
    fn escapes_xml_special_characters_and_newlines() {
        assert_eq!(
            escape_xml("<tag attr=\"a\" & 'b'>\nnext"),
            "&lt;tag attr=&quot;a&quot; &amp; &#39;b&#39;&gt;&#10;next"
        );
    }

    #[test]
    fn truncates_multibyte_labels_safely() {
        assert_eq!(truncate_chars("short", 10), "short");
        assert_eq!(truncate_chars("äöåäöå", 4), "äöå…");
    }

    #[test]
    fn vertical_bar_chart_handles_empty_and_non_empty_data() {
        let options = VerticalBarOptions {
            empty_message: "Nothing here",
            ..VerticalBarOptions::default()
        };
        assert_eq!(
            render_vertical_bar_chart_svg(&[], &options, |val| format!("{val:.0}")),
            r#"<div class="empty-state">Nothing here</div>"#
        );

        let items = [VerticalBarItem {
            label: "Mon",
            value: 42.0,
            fill: series_color_at(0),
            readout: "Mon · 42",
            tooltip: "Monday\n42",
            data_attribute: Some(("data-bucket", "mon")),
        }];
        let svg = render_vertical_bar_chart_svg(&items, &options, |val| format!("{val:.0}"));
        assert!(svg.starts_with("<svg"));
        assert!(svg.contains(r#"data-bucket="mon""#));
        assert!(svg.contains("Mon"));
        assert!(svg.ends_with("</svg>"));
    }

    #[test]
    fn vertical_bar_chart_labels_every_wide_column_and_thins_narrow_ones() {
        let labels: Vec<String> = (0..14).map(|index| format!("bucket{index}")).collect();
        let items: Vec<VerticalBarItem<'_>> = labels
            .iter()
            .map(|label| VerticalBarItem {
                label,
                value: 1.0,
                fill: series_color_at(0),
                readout: label,
                tooltip: label,
                data_attribute: None,
            })
            .collect();
        let count_labels = |svg: &str| svg.matches("chart-axis-label\">bucket").count();

        let wide = VerticalBarOptions {
            width: 1100.0,
            ..VerticalBarOptions::default()
        };
        let wide_svg = render_vertical_bar_chart_svg(&items, &wide, |val| format!("{val:.0}"));
        assert_eq!(count_labels(&wide_svg), 14);

        let narrow = VerticalBarOptions {
            width: 400.0,
            ..VerticalBarOptions::default()
        };
        let narrow_svg = render_vertical_bar_chart_svg(&items, &narrow, |val| format!("{val:.0}"));
        assert_eq!(count_labels(&narrow_svg), 8);
    }

    #[test]
    fn horizontal_bar_chart_and_donut_chart_render_markup() {
        let bars = [HorizontalBarItem {
            label: "videos",
            value: 100.0,
            fill: series_color_at(1),
            right_text: "100 GB",
            readout: "videos · 100 GB",
            tooltip: "videos\n100 GB",
            data_attribute: Some(("data-ext", "mp4")),
        }];
        let bar_svg = render_horizontal_bar_chart_svg(&bars, &HorizontalBarOptions::default());
        assert!(bar_svg.contains(r#"data-ext="mp4""#));
        assert!(bar_svg.contains("100 GB"));

        let slices = [
            DonutSlice {
                value: 75.0,
                fill: series_color_at(0),
                readout: "Video · 75%",
                tooltip: "Video\n75%",
                data_attribute: Some(("data-category", "Video")),
            },
            DonutSlice {
                value: 25.0,
                fill: series_color_at(1),
                readout: "Audio · 25%",
                tooltip: "Audio\n25%",
                data_attribute: None,
            },
        ];
        let donut_svg = render_donut_chart_svg(
            &slices,
            &DonutOptions {
                center_value: "100 GB",
                ..DonutOptions::default()
            },
        );
        assert!(donut_svg.contains(r#"data-category="Video""#));
        assert!(donut_svg.contains("100 GB"));
    }
}

//! Drawing the interactive view of one duplicate group.
//!
//! The view has a header line with the review figures, a sidebar of every group with its decision,
//! a table of the current group's files with the best value of each column highlighted,
//! a detail pane for the selected file, a prompt while renaming or confirming, and a line of key hints.
//! Terminals narrower than `WIDE_LAYOUT_COLUMNS` drop the sidebar and the less important columns.

use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::prelude::*;
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, List, ListItem, ListState, Padding, Paragraph, Row, Table, TableState,
};

use cli_tools_common::MatchRange;
use cli_tools_dupefind::DupeFileInfo;
use cli_tools_media::video_info::VideoInfo;

use super::ranking::codec_quality_rank;
use super::session::{GroupStatus, GroupSummary, GroupView, ReviewSession};
use super::state::TuiState;
use super::theme::TuiTheme;

/// Narrowest terminal that shows the sidebar and every table column.
const WIDE_LAYOUT_COLUMNS: u16 = 100;
/// Share of the width the sidebar takes in the wide layout.
const SIDEBAR_PERCENT: u16 = 28;
/// Height of the detail pane including its borders.
const DETAIL_HEIGHT: u16 = 7;
/// Height of the rename and confirmation prompt including its borders.
const PROMPT_HEIGHT: u16 = 3;
/// Width of the labels in the detail pane.
const DETAIL_LABEL_WIDTH: usize = 10;
/// Narrowest name column the table keeps before it drops other columns.
const MIN_NAME_WIDTH: u16 = 36;
/// Width the marker column, the borders, and the padding of the table take.
const TABLE_FRAME_WIDTH: u16 = 6;
/// Every key of the review and what it does, as the help overlay lists them.
const HELP_KEYS: [(&str, &str); 12] = [
    ("↑ ↓  k j", "select a file"),
    ("Enter", "keep the selected file and remove the others"),
    ("r", "rename the selected file, keep it, and remove the others"),
    ("n", "rename the selected file and keep every file"),
    ("s", "skip the group"),
    ("o", "open the selected file"),
    ("e", "reveal the selected file in the file manager"),
    ("?", "show this help"),
    ("q  Esc", "stop reviewing and apply the decisions so far"),
    ("Ctrl+C", "stop reviewing"),
    ("y  n", "answer the confirmation"),
    ("Esc", "cancel renaming"),
];
/// Separator between the header figures.
const SEPARATOR: &str = " │ ";

/// Columns of the file table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileColumn {
    Size,
    Duration,
    Resolution,
    Codec,
    Bitrate,
    Modified,
}

impl FileColumn {
    /// Every column, in display order.
    const ALL: [Self; 6] = [
        Self::Size,
        Self::Duration,
        Self::Resolution,
        Self::Codec,
        Self::Bitrate,
        Self::Modified,
    ];
    /// Columns dropped first when the table is too narrow, in the order they are dropped.
    const DROP_ORDER: [Self; 3] = [Self::Modified, Self::Duration, Self::Codec];

    /// Column heading.
    const fn title(self) -> &'static str {
        match self {
            Self::Size => "Size",
            Self::Duration => "Duration",
            Self::Resolution => "Resolution",
            Self::Codec => "Codec",
            Self::Bitrate => "Bitrate",
            Self::Modified => "Modified",
        }
    }

    /// Column width in characters.
    const fn width(self) -> u16 {
        match self {
            Self::Size | Self::Resolution | Self::Bitrate => 10,
            Self::Duration => 9,
            Self::Codec => 6,
            Self::Modified => 16,
        }
    }

    /// Cell text for one file.
    fn text(self, session: &ReviewSession, file: &DupeFileInfo) -> String {
        let info = session.metadata.get(&file.path);
        let unknown = || "–".to_string();
        match self {
            Self::Size => cli_tools_common::format_size(session.file_size(&file.path)),
            Self::Duration => info
                .and_then(|info| info.duration)
                .map_or_else(unknown, cli_tools_common::format_duration_seconds),
            Self::Resolution => info.and_then(VideoInfo::resolution_string).unwrap_or_else(unknown),
            Self::Codec => info.and_then(|info| info.codec.clone()).unwrap_or_else(unknown),
            Self::Bitrate => info
                .and_then(|info| info.bitrate_kbps)
                .map_or_else(unknown, format_bitrate),
            Self::Modified => session
                .facts(&file.path)
                .modified
                .and_then(format_system_time)
                .unwrap_or_else(unknown),
        }
    }

    /// Value that ranks files in this column, larger being better, or `None` when it has no best value.
    fn rank(self, session: &ReviewSession, file: &DupeFileInfo) -> Option<u64> {
        let info = session.metadata.get(&file.path);
        match self {
            Self::Size => Some(session.file_size(&file.path)).filter(|size| *size > 0),
            Self::Duration => info
                .and_then(|info| info.duration)
                .map(|seconds| (seconds * 1000.0) as u64),
            Self::Resolution => info
                .and_then(|info| info.resolution)
                .map(|resolution| resolution.pixel_count()),
            Self::Codec => info
                .and_then(|info| info.codec.as_deref())
                .map(|codec| u64::from(codec_quality_rank(codec))),
            Self::Bitrate => info.and_then(|info| info.bitrate_kbps),
            Self::Modified => None,
        }
    }
}

impl GroupStatus {
    /// Sidebar marker and its style.
    fn marker(self, theme: &TuiTheme) -> Span<'static> {
        match self {
            Self::Pending => Span::styled("·", theme.muted),
            Self::Kept => Span::styled("✓", theme.positive),
            Self::Renamed => Span::styled("✎", theme.positive),
            Self::Skipped => Span::styled("»", theme.muted),
        }
    }
}

/// Draw the whole view for the group under review.
pub(super) fn render_ui(
    frame: &mut Frame,
    session: &ReviewSession,
    group: &GroupView,
    state: &TuiState,
    table_state: &mut TableState,
) {
    let area = frame.area();
    let wide = area.width >= WIDE_LAYOUT_COLUMNS;
    let [header_area, body_area, footer_area] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(0), Constraint::Length(1)]).areas(area);

    frame.render_widget(Paragraph::new(header_line(session, group)), header_area);
    frame.render_widget(Paragraph::new(key_hints(&session.theme, state)), footer_area);

    let main_area = if wide {
        let [sidebar_area, main_area] =
            Layout::horizontal([Constraint::Percentage(SIDEBAR_PERCENT), Constraint::Min(0)]).areas(body_area);
        render_sidebar(frame, session, group.index, sidebar_area);
        main_area
    } else {
        body_area
    };

    let prompting = state.editing || state.confirming;
    let table_height = u16::try_from(group.files.len())
        .unwrap_or(u16::MAX)
        .saturating_add(3)
        .min(main_area.height.saturating_sub(DETAIL_HEIGHT).max(main_area.height / 2));
    let [table_area, detail_area, prompt_area, _] = Layout::vertical([
        Constraint::Length(table_height),
        Constraint::Length(DETAIL_HEIGHT),
        Constraint::Length(if prompting { PROMPT_HEIGHT } else { 0 }),
        Constraint::Min(0),
    ])
    .areas(main_area);

    render_file_table(frame, session, group, state, table_state, table_area);
    render_details(frame, session, group, state.selected, detail_area);
    if prompting {
        render_prompt(frame, session, group, state, prompt_area);
    }
    if state.show_help {
        render_help(frame, &session.theme, area);
    }
}

/// Lines of the detail pane for the selected file.
pub(super) fn detail_lines(session: &ReviewSession, group: &GroupView, selected: usize) -> Vec<Line<'static>> {
    let theme = &session.theme;
    let Some(file) = group.files.get(selected) else {
        return Vec::new();
    };
    let label = |text: &str| Span::styled(format!("{text:<DETAIL_LABEL_WIDTH$}"), theme.muted);
    let facts = session.facts(&file.path);

    let mut path_line = vec![
        label("Path"),
        Span::styled(cli_tools_common::path_to_string_relative(&file.path), theme.text),
    ];
    if selected == group.best_index {
        path_line.push(Span::styled("  ★ suggested", theme.keeper));
    }
    if session.is_identical(file, &group.files) {
        path_line.push(Span::styled("  ≡ identical", theme.identical));
    }

    let folder = file.path.parent().map_or_default(|parent| parent.display().to_string());
    let modified = facts
        .modified
        .and_then(format_system_time)
        .unwrap_or_else(|| "unknown".to_string());

    vec![
        Line::from(path_line),
        Line::from(vec![label("Folder"), Span::styled(folder, theme.text)]),
        Line::from(vec![
            label("Modified"),
            Span::styled(modified, theme.text),
            Span::styled("   Size ", theme.muted),
            Span::styled(cli_tools_common::format_size(session.file_size(&file.path)), theme.text),
        ]),
        Line::from(vec![
            label("Video"),
            video_summary(session.metadata.get(&file.path), theme),
        ]),
        Line::from(vec![label("On keep"), removal_summary(session, group, selected)]),
    ]
}

/// The header line with the review position, figures, and mode badges.
fn header_line(session: &ReviewSession, group: &GroupView) -> Line<'static> {
    let theme = &session.theme;
    let separator = || Span::styled(SEPARATOR, theme.muted);
    let mut spans = vec![
        Span::styled(" dupefind", theme.accent),
        separator(),
        Span::styled("Group ", theme.muted),
        Span::styled(format!("{}/{}", group.index + 1, session.groups.len()), theme.text),
        separator(),
        Span::styled(session.total_files().to_string(), theme.text),
        Span::styled(" files", theme.muted),
        separator(),
        Span::styled(
            cli_tools_common::format_size(session.total_reclaimable()),
            theme.positive,
        ),
        Span::styled(" reclaimable", theme.muted),
        separator(),
        Span::styled(session.decided_count().to_string(), theme.text),
        Span::styled(" decided", theme.muted),
    ];
    for (enabled, name) in [(session.hash_mode, "hash"), (session.index_mode, "index")] {
        if enabled {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(format!("[{name}]"), theme.mode_badge));
        }
    }
    Line::from(spans)
}

/// The key hints for the current mode.
fn key_hints(theme: &TuiTheme, state: &TuiState) -> Line<'static> {
    if let Some(message) = &state.message {
        let style = if message.is_error { theme.danger } else { theme.positive };
        return Line::from(vec![Span::raw(" "), Span::styled(message.text.clone(), style)]);
    }
    let hints: &[(&str, &str)] = if state.show_help {
        &[("any key", "close the help")]
    } else if state.editing {
        &[("⏎", "confirm"), ("esc", "cancel"), ("←→", "move cursor")]
    } else if state.confirming {
        &[("y", "keep and remove the others"), ("n", "cancel")]
    } else {
        &[
            ("↑↓", "select"),
            ("⏎", "keep"),
            ("r", "rename and keep"),
            ("n", "rename only"),
            ("s", "skip"),
            ("o", "open"),
            ("e", "reveal"),
            ("?", "help"),
            ("q", "quit"),
        ]
    };
    let mut spans = vec![Span::raw(" ")];
    for (key, label) in hints {
        spans.push(Span::styled(*key, theme.accent));
        spans.push(Span::styled(format!(" {label}  "), theme.muted));
    }
    Line::from(spans)
}

/// The sidebar listing every group with its decision, file count, and reclaimable size.
fn render_sidebar(frame: &mut Frame, session: &ReviewSession, current: usize, area: Rect) {
    let theme = &session.theme;
    let items: Vec<ListItem> = session
        .groups
        .iter()
        .map(|summary| sidebar_item(summary, theme))
        .collect();
    let list = List::new(items)
        .block(panel(theme, Span::styled(" Groups ", theme.accent), false))
        .highlight_style(theme.selected);
    let mut list_state = ListState::default();
    list_state.select(Some(current));
    frame.render_stateful_widget(list, area, &mut list_state);
}

/// One sidebar entry, the group name and a line of its figures.
fn sidebar_item(summary: &GroupSummary, theme: &TuiTheme) -> ListItem<'static> {
    let mut figures = vec![
        Span::raw("  "),
        Span::styled(
            format!(
                "{} · {}",
                cli_tools_common::count_label(summary.file_count, "file", "files"),
                cli_tools_common::format_size(summary.reclaimable_bytes)
            ),
            theme.muted,
        ),
    ];
    if summary.identical {
        figures.push(Span::styled(" ≡", theme.identical));
    }
    ListItem::new(vec![
        Line::from(vec![
            summary.status.marker(theme),
            Span::raw(" "),
            Span::styled(summary.name.clone(), theme.text),
        ]),
        Line::from(figures),
    ])
}

/// The table of the group's files.
fn render_file_table(
    frame: &mut Frame,
    session: &ReviewSession,
    group: &GroupView,
    state: &TuiState,
    table_state: &mut TableState,
    area: Rect,
) {
    let theme = &session.theme;
    let columns = visible_columns(area.width);
    let best: Vec<Vec<bool>> = columns
        .iter()
        .map(|column| {
            best_values(
                &group
                    .files
                    .iter()
                    .map(|file| column.rank(session, file))
                    .collect::<Vec<_>>(),
            )
        })
        .collect();

    let rows: Vec<Row> = group
        .files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            let removed = state.confirming && index != state.selected;
            let marker = if index == group.best_index {
                Cell::from(Span::styled("★", theme.keeper))
            } else {
                Cell::from("")
            };
            let mut cells = vec![marker, Cell::from(name_line(session, group, file, removed))];
            for (column_index, column) in columns.iter().enumerate() {
                let is_best = best
                    .get(column_index)
                    .and_then(|flags| flags.get(index))
                    .copied()
                    .unwrap_or(false);
                let style = if removed {
                    theme.danger
                } else if is_best {
                    theme.best
                } else {
                    theme.text
                };
                cells.push(Cell::from(Span::styled(column.text(session, file), style)));
            }
            Row::new(cells)
        })
        .collect();

    let header = Row::new(
        ["", "Name"]
            .into_iter()
            .chain(columns.iter().map(|column| column.title()))
            .map(|title| Cell::from(Span::styled(title, theme.muted))),
    );
    let widths: Vec<Constraint> = [Constraint::Length(1), Constraint::Fill(1)]
        .into_iter()
        .chain(columns.iter().map(|column| Constraint::Length(column.width())))
        .collect();

    let summary = session.groups.get(group.index);
    let mut title = vec![Span::styled(
        format!(" {} ", summary.map_or("", |summary| summary.name.as_str())),
        theme.accent,
    )];
    if summary.is_some_and(|summary| summary.identical) {
        title.push(Span::styled("≡ identical ", theme.identical));
    }
    let table = Table::new(rows, widths)
        .header(header)
        .block(panel(theme, title, true))
        .row_highlight_style(theme.selected)
        .column_spacing(1);
    table_state.select(Some(state.selected));
    frame.render_stateful_widget(table, area, table_state);
}

/// The file name with the pattern match highlighted and an identical badge.
fn name_line(session: &ReviewSession, group: &GroupView, file: &DupeFileInfo, removed: bool) -> Line<'static> {
    let theme = &session.theme;
    let base = if removed { theme.danger } else { theme.text };
    let mut spans = highlighted_name(&file.filename, file.pattern_match, base, theme.accent);
    if session.is_identical(file, &group.files) {
        spans.push(Span::styled(" ≡", theme.identical));
    }
    Line::from(spans)
}

/// The detail pane of the selected file.
fn render_details(frame: &mut Frame, session: &ReviewSession, group: &GroupView, selected: usize, area: Rect) {
    let details = Paragraph::new(detail_lines(session, group, selected)).block(panel(
        &session.theme,
        Span::styled(" Details ", session.theme.accent),
        false,
    ));
    frame.render_widget(details, area);
}

/// The rename or confirmation prompt.
fn render_prompt(frame: &mut Frame, session: &ReviewSession, group: &GroupView, state: &TuiState, area: Rect) {
    let theme = &session.theme;
    let Some(selected_file) = group.files.get(state.selected) else {
        return;
    };
    let (title, line) = if state.editing {
        let (before_cursor, after_cursor) = state
            .edit_buffer
            .split_at_checked(state.cursor_pos)
            .unwrap_or((&state.edit_buffer, ""));
        let title = if state.rename_only {
            " Rename only "
        } else {
            " Rename and keep "
        };
        (
            title,
            Line::from(vec![
                Span::styled("New name: ", theme.muted),
                Span::styled(before_cursor.to_string(), theme.positive),
                Span::styled("│", theme.accent),
                Span::styled(after_cursor.to_string(), theme.positive),
                Span::styled(format!(".{}", selected_file.extension), theme.muted),
            ]),
        )
    } else {
        (
            " Confirm ",
            Line::from(vec![
                Span::styled(format!("Keep '{}' and ", selected_file.filename), theme.warning),
                removal_summary(session, group, state.selected),
                Span::styled("? [y/N]", theme.warning),
            ]),
        )
    };
    frame.render_widget(
        Paragraph::new(line).block(panel(theme, Span::styled(title, theme.accent), true)),
        area,
    );
}

/// The help overlay listing every key, centered over `area`.
fn render_help(frame: &mut Frame, theme: &TuiTheme, area: Rect) {
    let key_width = HELP_KEYS.iter().map(|(key, _)| key.chars().count()).max().unwrap_or(0) + 2;
    let lines: Vec<Line> = HELP_KEYS
        .iter()
        .map(|(key, description)| {
            Line::from(vec![
                Span::styled(format!("{key:<key_width$}"), theme.accent),
                Span::styled(*description, theme.text),
            ])
        })
        .collect();
    let height = u16::try_from(lines.len()).unwrap_or(u16::MAX).saturating_add(2);
    let popup = area.centered(Constraint::Max(72), Constraint::Max(height));
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(panel(theme, Span::styled(" Keys ", theme.accent), true)),
        popup,
    );
}

/// A rounded panel with a title, drawn with the focused border color when `focused`.
fn panel<'a>(theme: &TuiTheme, title: impl Into<Line<'a>>, focused: bool) -> Block<'a> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if focused { theme.border_focused } else { theme.border })
        .title(title)
        .padding(Padding::horizontal(1))
}

/// What keeping the file at `selected` does to the other files of the group.
fn removal_summary(session: &ReviewSession, group: &GroupView, selected: usize) -> Span<'static> {
    let (network, local): (Vec<&&DupeFileInfo>, Vec<&&DupeFileInfo>) = group
        .files
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != selected)
        .map(|(_, file)| file)
        .partition(|file| session.facts(&file.path).network);
    let mut parts = Vec::new();
    if !local.is_empty() {
        parts.push(format!(
            "move {} to the trash",
            cli_tools_common::count_label(local.len(), "other file", "other files")
        ));
    }
    if !network.is_empty() {
        parts.push(format!(
            "delete {} on a network share",
            cli_tools_common::count_label(network.len(), "other file", "other files")
        ));
    }
    if parts.is_empty() {
        return Span::styled("nothing else to remove", session.theme.muted);
    }
    Span::styled(parts.join(" and "), session.theme.danger)
}

/// One line describing the probed video, or that it is unknown.
fn video_summary(info: Option<&VideoInfo>, theme: &TuiTheme) -> Span<'static> {
    let Some(info) = info else {
        return Span::styled("metadata unavailable", theme.muted);
    };
    let parts: Vec<String> = [
        info.resolution_string(),
        info.codec.clone(),
        info.bitrate_kbps.map(format_bitrate),
        info.duration.map(cli_tools_common::format_duration_seconds),
        info.frames_per_second.map(|fps| format!("{fps:.3} fps")),
        info.bit_depth.map(|depth| format!("{depth} bit")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if parts.is_empty() {
        Span::styled("metadata unavailable", theme.muted)
    } else {
        Span::styled(parts.join(" · "), theme.text)
    }
}

/// The columns that fit next to a name column of at least `MIN_NAME_WIDTH` in a table `width` wide.
fn visible_columns(width: u16) -> Vec<FileColumn> {
    let mut columns = FileColumn::ALL.to_vec();
    let needed = |columns: &[FileColumn]| -> u16 {
        columns.iter().map(|column| column.width() + 1).sum::<u16>() + MIN_NAME_WIDTH + TABLE_FRAME_WIDTH
    };
    for dropped in FileColumn::DROP_ORDER {
        if needed(&columns) <= width {
            break;
        }
        columns.retain(|column| *column != dropped);
    }
    columns
}

/// Which values are the best of their column.
///
/// Nothing is highlighted when fewer than two files have a value or every value is the same.
fn best_values(values: &[Option<u64>]) -> Vec<bool> {
    let known: Vec<u64> = values.iter().flatten().copied().collect();
    let Some(&maximum) = known.iter().max() else {
        return vec![false; values.len()];
    };
    if known.len() < 2 || known.iter().all(|value| *value == maximum) {
        return vec![false; values.len()];
    }
    values.iter().map(|value| *value == Some(maximum)).collect()
}

/// Name spans with the pattern match in the accent style.
fn highlighted_name(
    filename: &str,
    pattern_match: Option<MatchRange>,
    base: Style,
    accent: Style,
) -> Vec<Span<'static>> {
    let parts = pattern_match.and_then(|range| {
        Some((
            filename.get(..range.start)?,
            filename.get(range.start..range.end)?,
            filename.get(range.end..)?,
        ))
    });
    match parts {
        Some((before, matched, after)) if !matched.is_empty() => vec![
            Span::styled(before.to_string(), base),
            Span::styled(matched.to_string(), accent),
            Span::styled(after.to_string(), base),
        ],
        _ => vec![Span::styled(filename.to_string(), base)],
    }
}

/// Bitrate in megabits per second.
fn format_bitrate(kilobits_per_second: u64) -> String {
    format!("{:.1} Mbps", kilobits_per_second as f64 / 1000.0)
}

/// A local date and time, or `None` before the Unix epoch.
fn format_system_time(time: SystemTime) -> Option<String> {
    let seconds = time.duration_since(UNIX_EPOCH).ok()?.as_secs();
    i64::try_from(seconds).ok().map(cli_tools_common::format_timestamp)
}

#[cfg(test)]
mod test_detail_lines {
    use std::path::PathBuf;

    use super::*;
    use crate::tui::session::FileFacts;
    use crate::tui::test_helpers::*;

    /// The visible text of the rendered lines, one string per line.
    fn text(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>())
            .collect()
    }

    #[test]
    fn the_suggested_file_is_marked() {
        let first = file("/videos/movie.1080p.mp4");
        let second = file("/videos/movie.720p.mp4");
        let fixture = SessionFixture::new(&[&first, &second]);
        let session = fixture.session();
        let group = fixture.group();

        let suggested = text(&detail_lines(&session, &group, 0));
        let other = text(&detail_lines(&session, &group, 1));

        assert!(suggested[0].contains("★ suggested"), "{suggested:?}");
        assert!(!other[0].contains("★"), "{other:?}");
    }

    #[test]
    fn the_folder_is_shown_in_full() {
        let info = file("/videos/movie.1080p.mp4");
        let fixture = SessionFixture::new(&[&info]);

        let lines = text(&detail_lines(&fixture.session(), &fixture.group(), 0));

        assert!(lines[0].contains("movie.1080p.mp4"), "{lines:?}");
        assert!(
            lines[1].contains(&PathBuf::from("/videos").display().to_string()),
            "{lines:?}"
        );
    }

    #[test]
    fn known_metadata_is_listed_for_the_file() {
        let info = file("/videos/movie.mp4");
        let mut fixture = SessionFixture::new(&[&info]);
        fixture.metadata.insert(info.path, video_info(1920, 1080, "hevc"));

        let joined = text(&detail_lines(&fixture.session(), &fixture.group(), 0)).join("\n");

        assert!(joined.contains("1920x1080"), "the resolution should be shown: {joined}");
        assert!(joined.contains("hevc"), "the codec should be shown: {joined}");
    }

    #[test]
    fn a_file_without_metadata_still_renders() {
        let info = file("/videos/movie.mp4");
        let fixture = SessionFixture::new(&[&info]);

        let joined = text(&detail_lines(&fixture.session(), &fixture.group(), 0)).join("\n");

        assert!(joined.contains("metadata unavailable"), "{joined}");
    }

    #[test]
    fn the_removal_of_the_other_files_is_described() {
        let first = file("/videos/a/movie.mp4");
        let second = file("/videos/b/movie.mp4");
        let third = file("/videos/c/movie.mp4");
        let mut fixture = SessionFixture::new(&[&first, &second, &third]);
        fixture.facts.insert(
            third.path,
            FileFacts {
                network: true,
                ..FileFacts::default()
            },
        );

        let joined = text(&detail_lines(&fixture.session(), &fixture.group(), 0)).join("\n");

        assert!(joined.contains("move 1 other file to the trash"), "{joined}");
        assert!(joined.contains("delete 1 other file on a network share"), "{joined}");
    }

    #[test]
    fn a_selection_outside_the_group_has_no_lines() {
        let info = file("/videos/movie.mp4");
        let fixture = SessionFixture::new(&[&info]);

        assert_eq!(
            detail_lines(&fixture.session(), &fixture.group(), 5),
            [] as [ratatui::prelude::Line<'_>; 0]
        );
    }
}

#[cfg(test)]
mod test_visible_columns {
    use super::*;

    #[test]
    fn a_wide_table_shows_every_column() {
        assert_eq!(visible_columns(200), FileColumn::ALL);
    }

    #[test]
    fn narrower_tables_drop_the_minor_columns_first() {
        let medium = visible_columns(100);
        assert!(!medium.contains(&FileColumn::Modified), "{medium:?}");
        assert!(medium.contains(&FileColumn::Resolution), "{medium:?}");
        assert_eq!(
            visible_columns(10),
            [FileColumn::Size, FileColumn::Resolution, FileColumn::Bitrate]
        );
    }
}

#[cfg(test)]
mod test_best_values {
    use super::*;

    #[test]
    fn the_largest_value_is_the_best() {
        assert_eq!(
            best_values(&[Some(1), Some(3), None, Some(3)]),
            [false, true, false, true]
        );
    }

    #[test]
    fn equal_or_single_values_have_no_best() {
        assert_eq!(best_values(&[Some(2), Some(2)]), [false, false]);
        assert_eq!(best_values(&[Some(2), None]), [false, false]);
        assert_eq!(best_values(&[None, None]), [false, false]);
        assert_eq!(best_values(&[]), [] as [bool; 0]);
    }
}

#[cfg(test)]
mod test_highlighted_name {
    use super::*;

    fn text(spans: &[Span<'static>]) -> Vec<String> {
        spans.iter().map(|span| span.content.to_string()).collect()
    }

    #[test]
    fn the_match_is_its_own_span() {
        let spans = highlighted_name(
            "show.ABC123.mp4",
            Some(MatchRange { start: 5, end: 11 }),
            Style::new(),
            Style::new().bold(),
        );
        assert_eq!(text(&spans), ["show.", "ABC123", ".mp4"]);
        assert_eq!(spans[1].style, Style::new().bold());
    }

    #[test]
    fn a_range_off_character_boundaries_keeps_the_name_whole() {
        let spans = highlighted_name(
            "ä.mp4",
            Some(MatchRange { start: 1, end: 3 }),
            Style::new(),
            Style::new(),
        );
        assert_eq!(text(&spans), ["ä.mp4"]);
        let spans = highlighted_name(
            "a.mp4",
            Some(MatchRange { start: 2, end: 99 }),
            Style::new(),
            Style::new(),
        );
        assert_eq!(text(&spans), ["a.mp4"]);
    }
}

#[cfg(test)]
mod test_render_ui {
    use super::*;
    use crate::tui::state::Launch;
    use crate::tui::test_helpers::*;

    #[test]
    fn shows_the_group_position_figures_and_every_file_name() {
        let first = file("/videos/movie.1080p.mp4");
        let second = file("/videos/movie.720p.mp4");
        let fixture = SessionFixture::new(&[&first, &second]);

        let rows = fixture.render(&TuiState::new(), 120, 40).join("\n");

        assert!(rows.contains("movie.1080p.mp4"), "{rows}");
        assert!(rows.contains("movie.720p.mp4"), "{rows}");
        assert!(rows.contains("Group 2/3"), "the group position should be shown: {rows}");
        assert!(
            rows.contains("6 files"),
            "the file count of every group should be shown: {rows}"
        );
        assert!(rows.contains("reclaimable"), "{rows}");
    }

    #[test]
    fn the_wide_layout_lists_every_group_in_the_sidebar() {
        let only = file("/videos/movie.mp4");
        let fixture = SessionFixture::new(&[&only]);

        let rows = fixture.render(&TuiState::new(), 140, 30).join("\n");

        assert!(rows.contains("Groups"), "{rows}");
        assert!(rows.contains("first-group"), "{rows}");
        assert!(rows.contains("last-group"), "{rows}");
        assert!(rows.contains("Modified"), "{rows}");
    }

    #[test]
    fn the_narrow_layout_drops_the_sidebar_and_minor_columns() {
        let only = file("/videos/movie.mp4");
        let fixture = SessionFixture::new(&[&only]);

        let rows = fixture.render(&TuiState::new(), 80, 30);

        let joined = rows.join("\n");
        let table_header = rows
            .iter()
            .find(|row| row.contains("Name"))
            .expect("the table header should be drawn");
        assert!(!joined.contains("first-group"), "{joined}");
        assert!(!table_header.contains("Modified"), "{joined}");
        assert!(table_header.contains("Resolution"), "{joined}");
    }

    #[test]
    fn edit_mode_shows_the_buffer_being_typed() {
        let only = file("/videos/movie.mp4");
        let fixture = SessionFixture::new(&[&only]);
        let mut state = TuiState::new();
        state.start_editing("new name");

        let rows = fixture.render(&state, 120, 40).join("\n");

        assert!(rows.contains("new name"), "the edit buffer should be shown: {rows}");
        assert!(rows.contains("Rename and keep"), "{rows}");
    }

    #[test]
    fn the_confirmation_dialog_is_rendered() {
        let first = file("/videos/a/movie.mp4");
        let second = file("/videos/b/movie.mp4");
        let fixture = SessionFixture::new(&[&first, &second]);
        let mut state = TuiState::new();
        state.confirming = true;

        let rows = fixture.render(&state, 120, 40).join("\n");

        assert!(
            rows.contains("Keep 'movie.mp4' and move 1 other file to the trash? [y/N]"),
            "{rows}"
        );
    }

    #[test]
    fn rename_only_mode_is_rendered() {
        let only = file("/videos/movie.mp4");
        let fixture = SessionFixture::new(&[&only]);
        let mut state = TuiState::new();
        state.start_editing("renamed");
        state.rename_only = true;

        let rows = fixture.render(&state, 120, 40).join("\n");

        assert!(rows.contains("renamed"), "{rows}");
        assert!(rows.contains("Rename only"), "{rows}");
    }

    #[test]
    fn metadata_is_rendered_for_the_listed_files() {
        let only = file("/videos/movie.mp4");
        let mut fixture = SessionFixture::new(&[&only]);
        fixture.metadata.insert(only.path, video_info(3840, 2160, "hevc"));

        let rows = fixture.render(&TuiState::new(), 120, 40).join("\n");

        assert!(rows.contains("3840x2160"), "{rows}");
    }

    #[test]
    fn identical_files_get_a_badge() {
        let first = file("/videos/a/movie.mp4");
        let second = file("/videos/b/movie.mp4");
        let mut fixture = SessionFixture::new(&[&first, &second]);
        fixture.options.content_classes.insert(first.path, 0);
        fixture.options.content_classes.insert(second.path, 0);
        fixture.options.hash_mode = true;

        let rows = fixture.render(&TuiState::new(), 120, 40).join("\n");

        assert!(rows.contains("≡ identical"), "{rows}");
        assert!(rows.contains("[hash]"), "{rows}");
    }

    #[test]
    fn the_best_value_of_a_column_is_highlighted() {
        let first = file("/videos/a/movie.mp4");
        let second = file("/videos/b/movie.mp4");
        let mut fixture = SessionFixture::new(&[&first, &second]);
        fixture.metadata.insert(first.path, video_info(3840, 2160, "hevc"));
        fixture.metadata.insert(second.path, video_info(1280, 720, "h264"));

        let buffer = fixture.render_buffer(&TuiState::new(), 140, 30);

        let best = fixture.theme.best;
        let cell_style = |text: &str| {
            let (column, row) = find_text(&buffer, text).unwrap_or_else(|| panic!("{text} should be drawn"));
            buffer.cell((column, row)).unwrap().style()
        };
        assert_eq!(cell_style("3840x2160").fg, best.fg);
        assert_ne!(cell_style("1280x720").fg, best.fg);
    }

    #[test]
    fn the_help_overlay_lists_the_keys() {
        let only = file("/videos/movie.mp4");
        let fixture = SessionFixture::new(&[&only]);
        let mut state = TuiState::new();
        state.show_help = true;

        let rows = fixture.render(&state, 120, 40).join("\n");

        assert!(rows.contains("reveal the selected file in the file manager"), "{rows}");
        assert!(rows.contains("close the help"), "{rows}");
    }

    #[test]
    fn a_status_message_replaces_the_key_hints() {
        let only = file("/videos/movie.mp4");
        let fixture = SessionFixture::new(&[&only]);
        let mut state = TuiState::new();
        state.report_launch(Launch::Open, &only, Ok(()));

        let rows = fixture.render(&state, 120, 40);

        assert_eq!(rows.last().map(String::as_str), Some(" Opened movie.mp4"));
    }

    #[test]
    fn a_narrow_short_terminal_does_not_panic() {
        let only = file("/videos/movie.mp4");
        let fixture = SessionFixture::new(&[&only]);

        let rows = fixture.render(&TuiState::new(), 20, 8);

        assert_eq!(rows.len(), 8);
    }

    #[test]
    fn many_files_do_not_overflow_the_layout() {
        let owned: Vec<DupeFileInfo> = (0..12)
            .map(|index| file(&format!("/videos/movie.{index}.mp4")))
            .collect();
        let files: Vec<&DupeFileInfo> = owned.iter().collect();
        let fixture = SessionFixture::new(&files);

        let rows = fixture.render(&TuiState::new(), 100, 24);

        assert_eq!(rows.len(), 24);
    }
}

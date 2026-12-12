//! Drawing the interactive view of one duplicate group.

use std::collections::HashMap;
use std::path::PathBuf;

use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};

use cli_tools_dupefind::DupeFileInfo;
use cli_tools_media::video_info::VideoInfo;

use super::state::TuiState;

/// Format a metadata detail line for a single file.
pub(super) fn format_file_detail_lines(
    file: &DupeFileInfo,
    index: usize,
    selected: usize,
    metadata: &HashMap<PathBuf, VideoInfo>,
) -> Vec<Line<'static>> {
    let is_selected = index == selected;
    let prefix = if is_selected { "► " } else { "  " };

    let base_style = if is_selected {
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };

    let label_style = if is_selected {
        Style::default().fg(Color::DarkGray).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let mut lines = Vec::new();

    // File path line
    let path_str = file.path.display().to_string();
    lines.push(Line::from(Span::styled(format!("{prefix}{path_str}"), base_style)));

    // Metadata details
    if let Some(meta) = metadata.get(&file.path) {
        let size_str = cli_tools_common::format_size(meta.size_bytes.unwrap_or(0));

        let duration_str = meta
            .duration
            .map_or_else(|| "N/A".to_string(), cli_tools_common::format_duration_seconds);

        let resolution_str = meta.resolution_string().unwrap_or_else(|| "N/A".to_string());

        let codec_str = meta.codec.as_deref().unwrap_or("N/A");

        let bitrate_str = meta
            .bitrate_kbps
            .map_or_else(|| "N/A".to_string(), |kbps| format!("{:.1} Mbps", kbps as f64 / 1000.0));

        let detail_line = Line::from(vec![
            Span::styled("     ".to_string(), base_style),
            Span::styled("Size: ", label_style),
            Span::styled(format!("{size_str:<12}"), base_style),
            Span::styled("Duration: ", label_style),
            Span::styled(format!("{duration_str:<14}"), base_style),
            Span::styled("Resolution: ", label_style),
            Span::styled(format!("{resolution_str:<12}"), base_style),
            Span::styled("Codec: ", label_style),
            Span::styled(format!("{codec_str:<10}"), base_style),
            Span::styled("Bitrate: ", label_style),
            Span::styled(bitrate_str, base_style),
        ]);
        lines.push(detail_line);
    } else {
        lines.push(Line::from(Span::styled(
            "     (metadata unavailable)".to_string(),
            label_style,
        )));
    }

    // Empty separator line between files
    lines.push(Line::from(""));

    lines
}

/// Render the TUI
#[expect(clippy::too_many_arguments, reason = "rendering needs every part of the UI state")]
pub(super) fn render_ui(
    frame: &mut Frame,
    key: &str,
    files: &[&DupeFileInfo],
    state: &TuiState,
    list_state: &mut ListState,
    current_group: usize,
    total_groups: usize,
    metadata: &HashMap<PathBuf, VideoInfo>,
) {
    let area = frame.area();

    // Calculate how many lines the file list needs (just path lines)
    // 2 for borders + 1 per file
    let file_list_height = (files.len() as u16).saturating_add(2).min(area.height / 3);

    // Calculate how many lines the details section needs 2 for borders + 3 lines per file (path, metadata, separator)
    let details_height = (files.len() as u16)
        .saturating_mul(3)
        .saturating_add(2)
        .min(area.height / 2);

    // Create layout
    let [
        header_area,
        file_list_area,
        details_area,
        status_area,
        help_area,
        _spacer_area,
    ] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            // Header
            Constraint::Length(3),
            // File list (compact)
            Constraint::Length(file_list_height),
            // File details
            Constraint::Length(details_height),
            // Status/Edit area
            Constraint::Length(3),
            // Help
            Constraint::Length(3),
            // Spacer (unused space below)
            Constraint::Min(0),
        ])
        .areas(area);

    let Some(selected_file) = files.get(state.selected) else {
        return;
    };

    // Header
    let header_text = format!("Duplicate Group {}/{}: {}", current_group + 1, total_groups, key);
    let header = Paragraph::new(header_text)
        .style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD))
        .block(Block::default().borders(Borders::ALL).title("Duplicate Finder"));
    frame.render_widget(header, header_area);

    // File list
    let items: Vec<ListItem> = files
        .iter()
        .enumerate()
        .map(|(i, file)| {
            let prefix = if i == state.selected { "► " } else { "  " };
            let style = if i == state.selected {
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            ListItem::new(format!("{prefix}{}", file.filename)).style(style)
        })
        .collect();

    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title("Files (↑/↓ to select)"))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(list, file_list_area, list_state);

    // File details panel
    let mut detail_lines: Vec<Line> = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let lines = format_file_detail_lines(file, index, state.selected, metadata);
        detail_lines.extend(lines);
    }

    let details = Paragraph::new(detail_lines).block(Block::default().borders(Borders::ALL).title("File Details"));
    frame.render_widget(details, details_area);

    // Status/Edit area
    let status_content = if state.editing {
        let (before_cursor, after_cursor) = state
            .edit_buffer
            .split_at_checked(state.cursor_pos)
            .unwrap_or((&state.edit_buffer, ""));
        format!("New name: {before_cursor}│{after_cursor}.{}", selected_file.extension)
    } else if state.confirming {
        format!(
            "Keep '{}' and delete {}? [y/N]",
            selected_file.filename,
            cli_tools_common::count_label(files.len() - 1, "other file", "other files")
        )
    } else {
        format!("Selected: {}", selected_file.filename)
    };

    let status_style = if state.editing {
        Style::default().fg(Color::Green)
    } else if state.confirming {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default()
    };

    let edit_title = if state.rename_only {
        "Rename Only (Enter to confirm, Esc to cancel)"
    } else {
        "Rename & Keep (Enter to confirm, Esc to cancel)"
    };

    let status = Paragraph::new(status_content).style(status_style).block(
        Block::default()
            .borders(Borders::ALL)
            .title(if state.editing { edit_title } else { "Status" }),
    );
    frame.render_widget(status, status_area);

    // Help
    let help_text = if state.editing {
        "Type new name | Enter: confirm | Esc: cancel"
    } else if state.confirming {
        "y: confirm | n: cancel"
    } else {
        "Enter: keep selected | r: rename & keep | n: rename only | s: skip | q: quit"
    };
    let help = Paragraph::new(help_text)
        .style(Style::default().fg(Color::DarkGray))
        .block(Block::default().borders(Borders::ALL).title("Help"));

    frame.render_widget(help, help_area);
}

#[cfg(test)]
mod test_format_file_detail_lines {
    use super::*;
    use crate::tui::test_helpers::*;

    /// The visible text of the rendered lines, one string per line.
    fn text(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>())
            .collect()
    }

    #[test]
    fn the_selected_file_is_marked_with_an_arrow() {
        let info = file("/videos/movie.1080p.mp4");

        let selected = text(&format_file_detail_lines(&info, 0, 0, &HashMap::new()));
        let other = text(&format_file_detail_lines(&info, 1, 0, &HashMap::new()));

        assert!(selected[0].starts_with("► "), "{selected:?}");
        assert!(other[0].starts_with("  "), "{other:?}");
    }

    #[test]
    fn the_path_is_shown_in_full() {
        let info = file("/videos/movie.1080p.mp4");

        let lines = text(&format_file_detail_lines(&info, 0, 0, &HashMap::new()));

        assert!(lines[0].contains("/videos/movie.1080p.mp4"), "{lines:?}");
    }

    #[test]
    fn known_metadata_is_listed_for_the_file() {
        let info = file("/videos/movie.mp4");
        let mut metadata = HashMap::new();
        metadata.insert(info.path.clone(), video_info(1920, 1080, "hevc"));

        let joined = text(&format_file_detail_lines(&info, 0, 0, &metadata)).join("\n");

        assert!(joined.contains("1080"), "the resolution should be shown: {joined}");
        assert!(joined.contains("hevc"), "the codec should be shown: {joined}");
    }

    #[test]
    fn a_file_without_metadata_still_renders() {
        let info = file("/videos/movie.mp4");

        let lines = format_file_detail_lines(&info, 0, 0, &HashMap::new());

        assert_ne!(lines, [] as [Line<'_>; 0]);
    }
}

#[cfg(test)]
mod test_render_ui {
    use super::*;
    use crate::tui::test_helpers::*;

    #[test]
    fn shows_the_group_position_and_every_file_name() {
        let first = file("/videos/movie.1080p.mp4");
        let second = file("/videos/movie.720p.mp4");
        let files = vec![&first, &second];

        let rows = render(&files, &TuiState::new(), &HashMap::new(), 120, 40).join("\n");

        assert!(rows.contains("movie.1080p.mp4"), "{rows}");
        assert!(rows.contains("movie.720p.mp4"), "{rows}");
        assert!(rows.contains('3'), "the group count should be shown: {rows}");
    }

    #[test]
    fn edit_mode_shows_the_buffer_being_typed() {
        let only = file("/videos/movie.mp4");
        let files = vec![&only];
        let mut state = TuiState::new();
        state.start_editing("new name");

        let rows = render(&files, &state, &HashMap::new(), 120, 40).join("\n");

        assert!(rows.contains("new name"), "the edit buffer should be shown: {rows}");
    }

    #[test]
    fn the_confirmation_dialog_is_rendered() {
        let only = file("/videos/movie.mp4");
        let files = vec![&only];
        let mut state = TuiState::new();
        state.confirming = true;

        let rows = render(&files, &state, &HashMap::new(), 120, 40).join("\n");

        assert!(!rows.trim().is_empty(), "the dialog should draw something");
    }

    #[test]
    fn rename_only_mode_is_rendered() {
        let only = file("/videos/movie.mp4");
        let files = vec![&only];
        let mut state = TuiState::new();
        state.start_editing("renamed");
        state.rename_only = true;

        let rows = render(&files, &state, &HashMap::new(), 120, 40).join("\n");

        assert!(rows.contains("renamed"), "{rows}");
    }

    #[test]
    fn metadata_is_rendered_for_the_listed_files() {
        let video = PathBuf::from("/videos/movie.mp4");
        let only = file("/videos/movie.mp4");
        let files = vec![&only];
        let mut metadata = HashMap::new();
        metadata.insert(video, video_info(3840, 2160, "hevc"));

        let rows = render(&files, &TuiState::new(), &metadata, 120, 40).join("\n");

        assert!(rows.contains("2160"), "{rows}");
    }

    #[test]
    fn a_narrow_short_terminal_does_not_panic() {
        let only = file("/videos/movie.mp4");
        let files = vec![&only];

        let rows = render(&files, &TuiState::new(), &HashMap::new(), 20, 8);

        assert_eq!(rows.len(), 8);
    }

    #[test]
    fn many_files_do_not_overflow_the_layout() {
        let owned: Vec<DupeFileInfo> = (0..12)
            .map(|index| file(&format!("/videos/movie.{index}.mp4")))
            .collect();
        let files: Vec<&DupeFileInfo> = owned.iter().collect();

        let rows = render(&files, &TuiState::new(), &HashMap::new(), 100, 24);

        assert_eq!(rows.len(), 24);
    }
}

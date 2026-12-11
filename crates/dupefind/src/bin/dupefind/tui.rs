//! Interactive terminal interface for reviewing and resolving duplicate groups.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use crossterm::ExecutableCommand;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use itertools::Itertools;
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};

use cli_tools_common::{OverwritePolicy, PathChange, RegularFileIdentity, RenameOutcome, print_yellow};
use cli_tools_db::locks::{ActiveLockStore, FileLockGuard, OptionalAcquireOutcome, try_acquire_optional};

use cli_tools_media::video_info::VideoInfo;

use cli_tools_dupefind::{DupeFileInfo, DuplicateGroup};

/// An action to apply to a specific duplicate group.
#[derive(Debug)]
struct GroupAction {
    /// Index of the duplicate group this action applies to.
    group_index: usize,
    /// The action to perform on the group.
    action: DuplicateAction,
}

/// State for the interactive TUI
struct TuiState {
    /// Current selection index in the file list
    selected: usize,
    /// Whether we're in rename mode
    editing: bool,
    /// Whether editing is rename-only (keep all files)
    rename_only: bool,
    /// The new filename being edited
    edit_buffer: String,
    /// Cursor position in edit buffer
    cursor_pos: usize,
    /// Whether to show confirmation dialog
    confirming: bool,
}

/// RAII guard that leaves the alternate screen and disables raw mode on drop.
struct TerminalGuard {
    active: bool,
}

/// Action to perform on a duplicate group
#[derive(Debug, Clone)]
enum DuplicateAction {
    /// Keep the file at this index, delete others
    Keep {
        keep_index: usize,
        new_name: Option<String>,
    },
    /// Rename the selected file without deleting any others
    RenameOnly { rename_index: usize, new_name: String },
    /// Skip this group
    Skip,
    /// Quit the interactive session
    Quit,
}

/// Result of attempting to acquire an active cross-tool lock for a TUI file operation.
enum LockAttempt {
    /// Proceed with the operation while holding the optional active lock guard.
    Proceed(Option<FileLockGuard>),
    /// Skip the operation because another live process holds the lock.
    Locked,
}

impl TuiState {
    /// Create initial TUI state with the first entry selected.
    const fn new() -> Self {
        Self {
            selected: 0,
            editing: false,
            rename_only: false,
            edit_buffer: String::new(),
            cursor_pos: 0,
            confirming: false,
        }
    }

    /// Move selection down by one row without exceeding the item count.
    const fn select_next(&mut self, max: usize) {
        if self.selected < max.saturating_sub(1) {
            self.selected += 1;
        }
    }

    /// Move selection up by one row, clamping at zero.
    const fn select_prev(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    /// Enter inline filename editing mode with `initial` as the buffer contents.
    fn start_editing(&mut self, initial: &str) {
        self.editing = true;
        self.edit_buffer = initial.to_string();
        self.cursor_pos = 0;
    }

    /// Exit inline editing mode and reset the edit buffer and cursor.
    fn stop_editing(&mut self) {
        self.editing = false;
        self.rename_only = false;
        self.edit_buffer.clear();
        self.cursor_pos = 0;
    }

    /// Move the edit cursor left by one UTF-8 character.
    fn move_cursor_left(&mut self) {
        if self.cursor_pos > 0 {
            self.cursor_pos = self.edit_buffer.floor_char_boundary(self.cursor_pos - 1);
        }
    }

    /// Move the edit cursor right by one UTF-8 character.
    fn move_cursor_right(&mut self) {
        if self.cursor_pos < self.edit_buffer.len() {
            self.cursor_pos = self.edit_buffer.ceil_char_boundary(self.cursor_pos + 1);
        }
    }

    /// Insert `character` at the current cursor byte offset and advance the cursor.
    fn insert_char(&mut self, character: char) {
        self.edit_buffer.insert(self.cursor_pos, character);
        self.cursor_pos += character.len_utf8();
    }

    /// Delete the character immediately before the edit cursor.
    fn delete_char(&mut self) {
        if self.cursor_pos > 0 {
            let previous_position = self.edit_buffer.floor_char_boundary(self.cursor_pos - 1);
            self.edit_buffer.replace_range(previous_position..self.cursor_pos, "");
            self.cursor_pos = previous_position;
        }
    }

    /// Delete the character at the current edit cursor position.
    fn delete_char_forward(&mut self) {
        if let Some(character) = self
            .edit_buffer
            .get(self.cursor_pos..)
            .and_then(|remaining| remaining.chars().next())
        {
            self.edit_buffer
                .replace_range(self.cursor_pos..self.cursor_pos + character.len_utf8(), "");
        }
    }
}

impl TerminalGuard {
    /// Enter raw mode and the alternate screen, returning a guard that restores them on drop.
    fn enter() -> anyhow::Result<Self> {
        let mut stdout = std::io::stdout();
        stdout.execute(EnterAlternateScreen)?;
        if let Err(error) = enable_raw_mode() {
            let _ = stdout.execute(LeaveAlternateScreen);
            return Err(error.into());
        }
        Ok(Self { active: true })
    }

    /// Restore the terminal explicitly and surface any I/O error.
    fn restore(&mut self) -> anyhow::Result<()> {
        if self.active {
            self.active = false;
            disable_raw_mode()?;
            std::io::stdout().execute(LeaveAlternateScreen)?;
        }
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            let _ = disable_raw_mode();
            let _ = std::io::stdout().execute(LeaveAlternateScreen);
        }
    }
}

/// Run interactive TUI mode for handling duplicates.
///
/// # Errors
/// Returns an error if terminal setup, rendering, input reading, or terminal restoration fails.
pub fn run_interactive(duplicates: &[DuplicateGroup], metadata: &HashMap<PathBuf, VideoInfo>) -> anyhow::Result<()> {
    let reviewed_identities = capture_reviewed_identities(duplicates);
    let mut guard = TerminalGuard::enter()?;

    let backend = CrosstermBackend::new(std::io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let actions = interactive_loop(&mut terminal, duplicates, metadata)?;

    // Restore terminal before applying actions so warnings display correctly.
    guard.restore()?;

    if !actions.is_empty() {
        apply_actions(duplicates, &actions, &reviewed_identities)?;
    }

    Ok(())
}

/// Find the index of the best file to preselect using filename heuristics only.
#[cfg(test)]
pub fn find_best_file_index(files: &[&DupeFileInfo]) -> usize {
    find_best_file_index_with_metadata(files, &HashMap::new())
}

/// Find the index of the best file to keep using probed [`VideoInfo`] metadata when available,
/// falling back to filename resolution and codec labels when metadata is absent.
///
/// Files outside any `Duplicates` directory are always preferred over copies already inside `Duplicates`.
pub fn find_best_file_index_with_metadata(files: &[&DupeFileInfo], metadata: &HashMap<PathBuf, VideoInfo>) -> usize {
    files
        .iter()
        .enumerate()
        .max_by(|(_, left), (_, right)| {
            let left_outside = !is_in_duplicates_directory(&left.path);
            let right_outside = !is_in_duplicates_directory(&right.path);

            let left_score = rank_file(left, metadata.get(&left.path));
            let right_score = rank_file(right, metadata.get(&right.path));

            left_outside
                .cmp(&right_outside)
                .then_with(|| left_score.cmp(&right_score))
        })
        .map_or(0, |(idx, _)| idx)
}

/// Main interactive loop - returns collected actions to be applied after terminal is restored
fn interactive_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    duplicates: &[DuplicateGroup],
    metadata: &HashMap<PathBuf, VideoInfo>,
) -> anyhow::Result<Vec<GroupAction>> {
    let mut group_index = 0;
    let mut actions: Vec<GroupAction> = Vec::new();

    while group_index < duplicates.len() {
        let group = duplicates
            .get(group_index)
            .with_context(|| format!("Duplicate group index {group_index} is out of bounds"))?;
        let sorted_files: Vec<&DupeFileInfo> = group.files.iter().sorted_by_key(|file| &file.path).collect();

        let action = handle_duplicate_group(
            terminal,
            &group.display_name(),
            &sorted_files,
            group_index,
            duplicates.len(),
            metadata,
        )?;

        match action {
            DuplicateAction::Quit => break,
            DuplicateAction::Skip => {
                group_index += 1;
            }
            DuplicateAction::Keep { keep_index, new_name } => {
                actions.push(GroupAction {
                    group_index,
                    action: DuplicateAction::Keep { keep_index, new_name },
                });
                group_index += 1;
            }
            DuplicateAction::RenameOnly { rename_index, new_name } => {
                actions.push(GroupAction {
                    group_index,
                    action: DuplicateAction::RenameOnly { rename_index, new_name },
                });
                group_index += 1;
            }
        }
    }

    Ok(actions)
}

/// Handle a single duplicate group interactively
fn handle_duplicate_group(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    key: &str,
    files: &[&DupeFileInfo],
    current_group: usize,
    total_groups: usize,
    metadata: &HashMap<PathBuf, VideoInfo>,
) -> anyhow::Result<DuplicateAction> {
    if files.is_empty() {
        return Ok(DuplicateAction::Skip);
    }
    let best_index = find_best_file_index_with_metadata(files, metadata);
    let mut state = TuiState::new();
    state.selected = best_index;
    let mut list_state = ListState::default();
    list_state.select(Some(best_index));

    loop {
        terminal.draw(|frame| {
            render_ui(
                frame,
                key,
                files,
                &state,
                &mut list_state,
                current_group,
                total_groups,
                metadata,
            );
        })?;

        if let Event::Key(key_event) = event::read()? {
            if key_event.kind != KeyEventKind::Press {
                continue;
            }
            if key_event.modifiers.contains(KeyModifiers::CONTROL) && matches!(key_event.code, KeyCode::Char('c' | 'C'))
            {
                return Ok(DuplicateAction::Quit);
            }

            if state.editing {
                if let Some(action) = handle_editing_key(key_event.code, &mut state, files) {
                    return Ok(action);
                }
            } else if state.confirming {
                match key_event.code {
                    KeyCode::Char('y' | 'Y') => {
                        return Ok(DuplicateAction::Keep {
                            keep_index: state.selected,
                            new_name: None,
                        });
                    }
                    KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                        state.confirming = false;
                    }
                    _ => {}
                }
            } else {
                match key_event.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(DuplicateAction::Quit),
                    KeyCode::Up | KeyCode::Char('k') => {
                        state.select_prev();
                        list_state.select(Some(state.selected));
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        state.select_next(files.len());
                        list_state.select(Some(state.selected));
                    }
                    KeyCode::Char('s') => return Ok(DuplicateAction::Skip),
                    KeyCode::Enter => {
                        state.confirming = true;
                    }
                    KeyCode::Char('r') => {
                        let selected_file = files.get(state.selected).context("Selected file is unavailable")?;
                        state.start_editing(&selected_file.stem);
                    }
                    KeyCode::Char('n') => {
                        let selected_file = files.get(state.selected).context("Selected file is unavailable")?;
                        state.start_editing(&selected_file.stem);
                        state.rename_only = true;
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Handle a key press while the inline rename editor is active.
fn handle_editing_key(code: KeyCode, state: &mut TuiState, files: &[&DupeFileInfo]) -> Option<DuplicateAction> {
    match code {
        KeyCode::Esc => state.stop_editing(),
        KeyCode::Enter => {
            if state.rename_only {
                if state.edit_buffer.trim().is_empty() {
                    state.stop_editing();
                } else if files
                    .get(state.selected)
                    .is_some_and(|file| build_renamed_path(&file.path, &state.edit_buffer, &file.extension).is_ok())
                {
                    return Some(DuplicateAction::RenameOnly {
                        rename_index: state.selected,
                        new_name: state.edit_buffer.clone(),
                    });
                }
            } else if state.edit_buffer.trim().is_empty() {
                return Some(DuplicateAction::Keep {
                    keep_index: state.selected,
                    new_name: None,
                });
            } else if files
                .get(state.selected)
                .is_some_and(|file| build_renamed_path(&file.path, &state.edit_buffer, &file.extension).is_ok())
            {
                return Some(DuplicateAction::Keep {
                    keep_index: state.selected,
                    new_name: Some(state.edit_buffer.clone()),
                });
            }
        }
        KeyCode::Backspace => state.delete_char(),
        KeyCode::Delete => state.delete_char_forward(),
        KeyCode::Left => state.move_cursor_left(),
        KeyCode::Right => state.move_cursor_right(),
        KeyCode::Home => state.cursor_pos = 0,
        KeyCode::End => state.cursor_pos = state.edit_buffer.len(),
        KeyCode::Char(c) => state.insert_char(c),
        _ => {}
    }
    None
}

/// Format a metadata detail line for a single file.
fn format_file_detail_lines(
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
fn render_ui(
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

/// Capture no-follow regular-file identities for every candidate before interactive review begins.
fn capture_reviewed_identities(duplicates: &[DuplicateGroup]) -> HashMap<PathBuf, RegularFileIdentity> {
    let mut identities = HashMap::new();
    for group in duplicates {
        for file in &group.files {
            if let Ok(identity) = RegularFileIdentity::capture(&file.path) {
                identities.insert(file.path.clone(), identity);
            }
        }
    }
    identities
}

/// Apply all collected actions, moving verified regular files to the trash when possible.
fn apply_actions(
    duplicates: &[DuplicateGroup],
    actions: &[GroupAction],
    reviewed_identities: &HashMap<PathBuf, RegularFileIdentity>,
) -> anyhow::Result<()> {
    let mut changes = Vec::new();
    let result = apply_actions_with_identities(
        duplicates,
        actions,
        reviewed_identities,
        &cli_tools_common::trash_or_delete_file,
        &mut changes,
    );
    if !cfg!(test) {
        for warning in filefind_common::enqueue_default(&changes) {
            print_yellow!("Could not update the filefind index: {warning}");
        }
    }
    result
}

/// Apply all collected actions, capturing current identities and removing files with `delete_file`.
#[cfg(test)]
fn apply_actions_with(
    duplicates: &[DuplicateGroup],
    actions: &[GroupAction],
    delete_file: &dyn Fn(&Path) -> std::io::Result<()>,
    changes: &mut Vec<PathChange>,
) -> anyhow::Result<()> {
    let reviewed_identities = capture_reviewed_identities(duplicates);
    apply_actions_with_identities(duplicates, actions, &reviewed_identities, delete_file, changes)
}

/// Apply all collected actions using pre-captured `reviewed_identities` and `delete_file`.
///
/// Failures on one group are recorded and reported without aborting remaining groups.
/// Completed renames and deletions are appended to `changes`.
fn apply_actions_with_identities(
    duplicates: &[DuplicateGroup],
    actions: &[GroupAction],
    reviewed_identities: &HashMap<PathBuf, RegularFileIdentity>,
    delete_file: &dyn Fn(&Path) -> std::io::Result<()>,
    changes: &mut Vec<PathChange>,
) -> anyhow::Result<()> {
    let actionable: Vec<&GroupAction> = actions
        .iter()
        .filter(|group_action| !matches!(group_action.action, DuplicateAction::Skip | DuplicateAction::Quit))
        .collect();
    let total = actionable.len();

    let lock_store = if cfg!(test) {
        None
    } else {
        ActiveLockStore::open_default_optional("dupefind")?
    };
    let mut scan_cache = if cfg!(test) {
        None
    } else {
        cli_tools_media::scan_cache::ScanCache::open_default_optional()?
    };

    let mut errors: Vec<String> = Vec::new();
    for (number, group_action) in actionable.into_iter().enumerate() {
        let Some(group) = duplicates.get(group_action.group_index) else {
            errors.push(format!(
                "Duplicate group index {} is out of bounds",
                group_action.group_index
            ));
            continue;
        };
        let sorted_files: Vec<&DupeFileInfo> = group.files.iter().sorted_by_key(|file| &file.path).collect();

        println!(
            "{}",
            colored::Colorize::bold(colored::Colorize::white(
                format!("── Group {}/{total} ──", number + 1).as_str()
            ))
        );

        let result = apply_single_group_action(
            &sorted_files,
            &group_action.action,
            reviewed_identities,
            delete_file,
            lock_store.as_ref(),
            scan_cache.as_mut(),
            changes,
        );
        if let Err(error) = result {
            cli_tools_common::print_error!("{error}");
            errors.push(error.to_string());
        }
    }

    if !errors.is_empty() {
        anyhow::bail!("{}", errors.join("; "));
    }
    Ok(())
}

/// Apply one group's decision, respecting active cross-tool locks and updating `ScanCache`.
fn apply_single_group_action(
    sorted_files: &[&DupeFileInfo],
    action: &DuplicateAction,
    reviewed_identities: &HashMap<PathBuf, RegularFileIdentity>,
    delete_file: &dyn Fn(&Path) -> std::io::Result<()>,
    lock_store: Option<&ActiveLockStore>,
    mut scan_cache: Option<&mut cli_tools_media::scan_cache::ScanCache>,
    changes: &mut Vec<PathChange>,
) -> anyhow::Result<()> {
    match action {
        DuplicateAction::Keep { keep_index, new_name } => {
            let keep_file = sorted_files
                .get(*keep_index)
                .copied()
                .context("Selected file to keep is unavailable")?;
            let keep_path = &keep_file.path;
            let expected_keep_identity = reviewed_identities.get(keep_path).copied().ok_or_else(|| {
                anyhow::anyhow!(
                    "Selected file to keep could not be verified from review: {}",
                    keep_path.display()
                )
            })?;
            verify_keeper_identity(keep_path, expected_keep_identity)?;

            let mut others: Vec<&DupeFileInfo> = sorted_files
                .iter()
                .enumerate()
                .filter(|(index, file)| *index != *keep_index && !same_location(&file.path, keep_path))
                .map(|(_, file)| *file)
                .collect();

            let rename_target = match new_name {
                Some(new_stem) => {
                    let candidate = build_renamed_path(keep_path, new_stem, &keep_file.extension)?;
                    (candidate != *keep_path).then_some(candidate)
                }
                None => None,
            };
            let occupant_position = rename_target
                .as_ref()
                .and_then(|new_path| others.iter().position(|file| same_location(&file.path, new_path)));

            let mut lock_paths = vec![keep_path.clone()];
            if let Some(ref new_path) = rename_target {
                lock_paths.push(new_path.clone());
                if let Some(position) = occupant_position
                    && let Some(occupant) = others.get(position)
                {
                    lock_paths.push(occupant.path.clone());
                }
            }
            let lock_operation = if rename_target.is_some() { "rename" } else { "keep" };
            let _keep_guard = match acquire_lock(lock_store, &lock_paths, lock_operation, keep_path) {
                LockAttempt::Proceed(guard) => guard,
                LockAttempt::Locked => return Ok(()),
            };

            verify_keeper_identity(keep_path, expected_keep_identity)?;
            let mut current_keep_path = keep_path.clone();

            if let Some(new_path) = rename_target {
                let mut can_rename = true;
                if let Some(position) = occupant_position {
                    let occupant = others.remove(position);
                    // The occupant path is already held by `_keep_guard`, so do not re-acquire here.
                    if !delete_duplicate(
                        &occupant.path,
                        reviewed_identities,
                        delete_file,
                        None,
                        scan_cache.as_deref_mut(),
                        changes,
                    ) {
                        print_yellow!("Keeping original name since {} still exists", new_path.display());
                        can_rename = false;
                    }
                }
                if can_rename {
                    verify_keeper_identity(keep_path, expected_keep_identity)?;
                    if rename_file(keep_path, &new_path)? {
                        changes.push(PathChange::moved_file(keep_path, &new_path));
                        if let Some(cache) = scan_cache.as_deref_mut() {
                            let _ = cache.move_cached_path(keep_path, &new_path);
                        }
                        current_keep_path = new_path;
                    }
                }
            }

            delete_all(
                &others,
                &current_keep_path,
                expected_keep_identity,
                reviewed_identities,
                delete_file,
                lock_store,
                scan_cache,
                changes,
            )?;
        }
        DuplicateAction::RenameOnly { rename_index, new_name } => {
            apply_rename_only_action(sorted_files, *rename_index, new_name, lock_store, scan_cache, changes)?;
        }
        DuplicateAction::Skip | DuplicateAction::Quit => unreachable!(),
    }
    Ok(())
}

/// Verify that the selected keeper at `path` is still the exact regular file captured before review.
fn verify_keeper_identity(path: &Path, expected: RegularFileIdentity) -> anyhow::Result<()> {
    let current = RegularFileIdentity::capture(path)
        .with_context(|| format!("Cannot verify selected file to keep: {}", path.display()))?;
    anyhow::ensure!(
        current == expected,
        "Selected file to keep changed since review: {}",
        path.display()
    );
    Ok(())
}

/// Rename one selected duplicate file without deleting any other files in its group.
fn apply_rename_only_action(
    sorted_files: &[&DupeFileInfo],
    rename_index: usize,
    new_name: &str,
    lock_store: Option<&ActiveLockStore>,
    scan_cache: Option<&mut cli_tools_media::scan_cache::ScanCache>,
    changes: &mut Vec<PathChange>,
) -> anyhow::Result<()> {
    let file_to_rename = sorted_files
        .get(rename_index)
        .copied()
        .context("Selected file to rename is unavailable")?;
    let new_path = build_renamed_path(&file_to_rename.path, new_name, &file_to_rename.extension)?;

    if new_path != file_to_rename.path {
        let _rename_guard = match acquire_lock(
            lock_store,
            &[file_to_rename.path.clone(), new_path.clone()],
            "rename",
            &file_to_rename.path,
        ) {
            LockAttempt::Proceed(guard) => guard,
            LockAttempt::Locked => return Ok(()),
        };
        if rename_file(&file_to_rename.path, &new_path)? {
            changes.push(PathChange::moved_file(&file_to_rename.path, &new_path));
            if let Some(cache) = scan_cache {
                let _ = cache.move_cached_path(&file_to_rename.path, &new_path);
            }
        }
    }
    Ok(())
}

/// Build a validated sibling destination path for a TUI rename.
///
/// Rejects path traversal and separators, and on Windows every name the file system would refuse or alter,
/// so the recorded path change always names the file that exists afterwards.
fn build_renamed_path(original: &Path, new_stem: &str, extension: &str) -> anyhow::Result<PathBuf> {
    let trimmed = new_stem.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        anyhow::bail!("Invalid rename target '{new_stem}': must be a single filename without path separators");
    }
    let file_name = if extension.is_empty() {
        trimmed.to_string()
    } else {
        format!("{trimmed}.{extension}")
    };
    if let Some(problem) = cli_tools_common::file_name_problem(&file_name) {
        anyhow::bail!("Invalid rename target '{file_name}': the name {problem}");
    }
    Ok(original.with_file_name(file_name))
}

/// Rename a file without replacing a different existing file, printing the change.
fn rename_file(source: &Path, target: &Path) -> anyhow::Result<bool> {
    println!("{}", colored::Colorize::cyan("Rename:"));
    cli_tools_common::show_diff(
        &cli_tools_common::path_to_string_relative(source),
        &cli_tools_common::path_to_string_relative(target),
    );
    let outcome = cli_tools_common::safe_rename(source, target, OverwritePolicy::Skip)
        .with_context(|| format!("Failed to rename {}", source.display()))?;
    if outcome == RenameOutcome::SkippedExisting {
        print_yellow!("Skipping rename, file already exists: {}", target.display());
        return Ok(false);
    }
    Ok(true)
}

/// Delete every given file, revalidating the keeper before each disposal and stopping if it changed.
#[expect(
    clippy::too_many_arguments,
    reason = "group deletion threads keeper verification, reviewed identities, lock store, cache, and recorded changes"
)]
fn delete_all(
    files: &[&DupeFileInfo],
    keep_path: &Path,
    expected_keep_identity: RegularFileIdentity,
    reviewed_identities: &HashMap<PathBuf, RegularFileIdentity>,
    delete_file: &dyn Fn(&Path) -> std::io::Result<()>,
    lock_store: Option<&ActiveLockStore>,
    mut scan_cache: Option<&mut cli_tools_media::scan_cache::ScanCache>,
    changes: &mut Vec<PathChange>,
) -> anyhow::Result<()> {
    for file in files {
        verify_keeper_identity(keep_path, expected_keep_identity)?;
        delete_duplicate(
            &file.path,
            reviewed_identities,
            delete_file,
            lock_store,
            scan_cache.as_deref_mut(),
            changes,
        );
    }
    Ok(())
}

/// Delete one duplicate file after verifying its reviewed regular-file identity under the active lock.
fn delete_duplicate(
    path: &Path,
    reviewed_identities: &HashMap<PathBuf, RegularFileIdentity>,
    delete_file: &dyn Fn(&Path) -> std::io::Result<()>,
    lock_store: Option<&ActiveLockStore>,
    scan_cache: Option<&mut cli_tools_media::scan_cache::ScanCache>,
    changes: &mut Vec<PathChange>,
) -> bool {
    let _delete_guard = match acquire_lock(lock_store, &[path.to_path_buf()], "delete", path) {
        LockAttempt::Proceed(guard) => guard,
        LockAttempt::Locked => return false,
    };
    let Some(&expected_identity) = reviewed_identities.get(path) else {
        print_yellow!(
            "Skipping {}: regular-file identity could not be verified from review",
            path.display()
        );
        return false;
    };
    // Network paths are deleted directly since trash doesn't work there
    if cli_tools_common::is_network_path(path) {
        println!("{}: {}", colored::Colorize::red("Delete"), path.display());
    } else {
        println!("{}: {}", colored::Colorize::yellow("Trash"), path.display());
    }
    if let Err(error) = cli_tools_common::dispose_verified_regular_file_with(path, expected_identity, delete_file) {
        print_yellow!("Failed to delete {}: {error}", path.display());
        return false;
    }
    changes.push(PathChange::removed_file(path));
    if let Some(cache) = scan_cache {
        let _ = cache.remove_cached_path(path);
    }
    true
}

/// Acquire a cross-tool active lock for `paths`, skipping on contention or lock-store errors.
fn acquire_lock(
    lock_store: Option<&ActiveLockStore>,
    paths: &[PathBuf],
    operation: &str,
    display_path: &Path,
) -> LockAttempt {
    match try_acquire_optional(lock_store, paths, operation) {
        Ok(OptionalAcquireOutcome::Disabled) => LockAttempt::Proceed(None),
        Ok(OptionalAcquireOutcome::Acquired(guard)) => LockAttempt::Proceed(Some(guard)),
        Ok(OptionalAcquireOutcome::AlreadyLocked(holder)) => {
            print_yellow!(
                "Skipping locked file (held by {} pid {}): {}",
                holder.tool,
                holder.pid,
                display_path.display()
            );
            LockAttempt::Locked
        }
        Err(error) => {
            cli_tools_common::print_error!(
                "Skipping {} because active lock could not be acquired: {error:#}",
                display_path.display()
            );
            LockAttempt::Locked
        }
    }
}

/// Check whether two paths name the same location, resolving case and links.
///
/// Hard links to the same data are separate names, so they do not count as the same location.
fn same_location(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Return whether any ancestor directory component of `path` is named `Duplicates`.
fn is_in_duplicates_directory(path: &Path) -> bool {
    path.parent().is_some_and(|parent| {
        parent.components().any(|component| {
            component
                .as_os_str()
                .to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case("Duplicates"))
        })
    })
}

/// Composite quality rank for one duplicate candidate.
fn rank_file(file: &DupeFileInfo, info: Option<&VideoInfo>) -> (u64, u8, u64, u64, u8, u8) {
    let (filename_res, filename_codec) = score_file(file);
    info.map_or_else(
        || {
            (
                u64::from(filename_res),
                filename_codec,
                0,
                0,
                filename_res,
                filename_codec,
            )
        },
        |info| {
            let pixels = info
                .resolution
                .map_or_else(|| u64::from(filename_res), |res| res.pixel_count());
            let codec_rank = info.codec.as_deref().map_or(filename_codec, codec_quality_rank);
            let bitrate = info.bitrate_kbps.unwrap_or(0);
            let size = info.size_bytes.unwrap_or(0);
            (pixels, codec_rank, bitrate, size, filename_res, filename_codec)
        },
    )
}

/// Rank codecs for duplicate selection: modern HEVC/AV1 > H.264/AVC > other/unknown.
fn codec_quality_rank(codec: &str) -> u8 {
    match codec.to_ascii_lowercase().as_str() {
        "av1" | "hevc" | "h265" | "x265" => 2,
        "h264" | "avc" | "x264" | "vp9" => 1,
        _ => 0,
    }
}

/// Score a file based on resolution and codec labels when video metadata is unavailable.
fn score_file(file: &DupeFileInfo) -> (u8, u8) {
    let filename_lower = file.filename.to_lowercase();

    let resolution_score = if filename_lower.contains("2160p") || filename_lower.contains(".4k") {
        4
    } else if filename_lower.contains("1440p") {
        3
    } else if filename_lower.contains("1080p") {
        2
    } else {
        u8::from(filename_lower.contains("720p"))
    };

    let codec_score = if filename_lower.contains("x265")
        || filename_lower.contains("hevc")
        || filename_lower.contains("h265")
        || filename_lower.contains("av1")
    {
        2
    } else {
        u8::from(filename_lower.contains("x264") || filename_lower.contains("h264"))
    };

    (resolution_score, codec_score)
}

#[cfg(test)]
mod test_tui_state {
    use super::*;

    #[test]
    fn selection_stays_within_bounds() {
        let mut state = TuiState::new();

        state.select_next(2);
        state.select_next(2);
        assert_eq!(state.selected, 1);

        state.select_prev();
        state.select_prev();
        assert_eq!(state.selected, 0);
    }

    #[test]
    fn editing_updates_buffer_and_cursor() {
        let mut state = TuiState::new();
        state.start_editing("name");
        state.insert_char('X');
        state.move_cursor_right();
        state.delete_char_forward();

        assert_eq!(state.edit_buffer, "Xnme");
        assert_eq!(state.cursor_pos, 2);

        state.stop_editing();
        assert!(!state.editing);
        assert_eq!(state.edit_buffer, "");
        assert_eq!(state.cursor_pos, 0);
    }
}

#[cfg(test)]
mod test_file_scoring {
    use std::path::PathBuf;

    use super::*;

    fn make_file(filename: &str) -> DupeFileInfo {
        DupeFileInfo::new(PathBuf::from(filename), "mp4".to_string())
    }

    #[test]
    fn prefers_higher_resolution_then_x265() {
        let lower_resolution = make_file("movie.720p.x265.mp4");
        let high_resolution_x264 = make_file("movie.1080p.x264.mp4");
        let high_resolution_x265 = make_file("movie.1080p.x265.mp4");
        let files = vec![&lower_resolution, &high_resolution_x264, &high_resolution_x265];

        assert_eq!(find_best_file_index(&files), 2);
    }

    #[test]
    fn empty_file_list_defaults_to_first_index() {
        assert_eq!(find_best_file_index(&[]), 0);
    }

    #[test]
    fn prefers_probed_metadata_over_misleading_filename_labels() {
        let low_actual = make_file("movie.2160p.x265.mp4");
        let high_actual = make_file("movie_plain.mp4");
        let mut metadata = HashMap::new();
        metadata.insert(
            low_actual.path.clone(),
            VideoInfo {
                resolution: Some(cli_tools_media::Resolution::new(1280, 720)),
                codec: Some("h264".to_string()),
                bitrate_kbps: Some(2000),
                size_bytes: Some(100_000),
                ..Default::default()
            },
        );
        metadata.insert(
            high_actual.path.clone(),
            VideoInfo {
                resolution: Some(cli_tools_media::Resolution::new(3840, 2160)),
                codec: Some("hevc".to_string()),
                bitrate_kbps: Some(15_000),
                size_bytes: Some(500_000),
                ..Default::default()
            },
        );

        let files = vec![&low_actual, &high_actual];
        assert_eq!(find_best_file_index_with_metadata(&files, &metadata), 1);
    }
}

#[cfg(test)]
mod tui_test_helpers {
    use super::*;

    /// File info for a path, with the extension taken from the name.
    pub fn file(path: &str) -> DupeFileInfo {
        let extension = std::path::Path::new(path)
            .extension()
            .map_or_default(|value| value.to_string_lossy().to_lowercase());
        DupeFileInfo::new(PathBuf::from(path), extension)
    }

    /// Video info with the given dimensions, duration, and codec.
    pub fn video_info(width: u32, height: u32, codec: &str) -> VideoInfo {
        VideoInfo {
            size_bytes: Some(1024 * 1024),
            resolution: Some(cli_tools_media::Resolution::new(width, height)),
            duration: Some(120.0),
            codec: Some(codec.to_string()),
            bitrate_kbps: Some(4000),
            ..Default::default()
        }
    }

    /// Render the interface into a test buffer and return it as one string per row.
    pub fn render(
        files: &[&DupeFileInfo],
        state: &TuiState,
        metadata: &HashMap<PathBuf, VideoInfo>,
        width: u16,
        height: u16,
    ) -> Vec<String> {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(width, height))
            .expect("the test terminal should be created");
        let mut list_state = ListState::default();
        terminal
            .draw(|frame| render_ui(frame, "group-key", files, state, &mut list_state, 1, 3, metadata))
            .expect("the interface should render");
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|row| {
                (0..buffer.area.width)
                    .map(|column| buffer.cell((column, row)).map_or(" ", ratatui::buffer::Cell::symbol))
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }
}

#[cfg(test)]
mod test_format_file_detail_lines {
    use super::tui_test_helpers::*;
    use super::*;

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
    use super::tui_test_helpers::*;
    use super::*;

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

#[cfg(test)]
mod test_apply_actions {
    use super::tui_test_helpers::*;
    use super::*;

    /// Temporary directory holding one file per given name.
    fn group_in(directory: &std::path::Path, names: &[&str]) -> DuplicateGroup {
        let files = names
            .iter()
            .map(|name| {
                let path = directory.join(name);
                std::fs::write(&path, b"content").expect("file should be written");
                file(&path.to_string_lossy())
            })
            .collect();
        DuplicateGroup::new("movie".to_string(), files)
    }

    #[test]
    fn skip_and_quit_actions_do_nothing() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_in(directory.path(), &["movie.mp4"]);
        let actions = vec![
            GroupAction {
                group_index: 0,
                action: DuplicateAction::Skip,
            },
            GroupAction {
                group_index: 0,
                action: DuplicateAction::Quit,
            },
        ];

        apply_actions(&[group], &actions, &HashMap::new()).expect("skipped groups should succeed");

        assert!(directory.path().join("movie.mp4").is_file(), "nothing should change");
    }

    #[test]
    fn rename_only_renames_the_selected_file() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_in(directory.path(), &["movie.mp4"]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::RenameOnly {
                rename_index: 0,
                new_name: "better.name".to_string(),
            },
        }];

        apply_actions(&[group], &actions, &HashMap::new()).expect("the rename should succeed");

        assert!(directory.path().join("better.name.mp4").is_file());
        assert!(!directory.path().join("movie.mp4").exists());
    }

    #[test]
    fn a_rename_to_the_same_name_is_a_no_op() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_in(directory.path(), &["movie.mp4"]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::RenameOnly {
                rename_index: 0,
                new_name: "movie".to_string(),
            },
        }];

        apply_actions(&[group], &actions, &HashMap::new()).expect("the rename should succeed");

        assert!(directory.path().join("movie.mp4").is_file());
    }

    #[test]
    fn keeping_the_only_file_renames_it_without_deleting_anything() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_in(directory.path(), &["movie.mp4"]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("kept".to_string()),
            },
        }];

        let identities = capture_reviewed_identities(std::slice::from_ref(&group));
        apply_actions(&[group], &actions, &identities).expect("the rename should succeed");

        assert!(directory.path().join("kept.mp4").is_file());
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("directory should be readable")
                .count(),
            1
        );
    }

    #[test]
    fn keeping_the_only_file_without_a_new_name_changes_nothing() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_in(directory.path(), &["movie.mp4"]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
        }];

        let identities = capture_reviewed_identities(std::slice::from_ref(&group));
        apply_actions(&[group], &actions, &identities).expect("the action should succeed");

        assert!(directory.path().join("movie.mp4").is_file());
    }

    #[test]
    fn a_group_index_outside_the_list_is_an_error() {
        let actions = vec![GroupAction {
            group_index: 7,
            action: DuplicateAction::RenameOnly {
                rename_index: 0,
                new_name: "name".to_string(),
            },
        }];

        let error = apply_actions(&[], &actions, &HashMap::new()).expect_err("an unknown group should fail");

        assert!(error.to_string().contains("out of bounds"), "{error}");
    }

    #[test]
    fn a_file_index_outside_the_group_is_an_error() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_in(directory.path(), &["movie.mp4"]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::RenameOnly {
                rename_index: 5,
                new_name: "name".to_string(),
            },
        }];

        let error = apply_actions(&[group], &actions, &HashMap::new()).expect_err("an unknown file should fail");

        assert!(error.to_string().contains("unavailable"), "{error}");
    }

    /// Group of files written with the given contents.
    fn group_with_contents(directory: &std::path::Path, files: &[(&str, &str)]) -> DuplicateGroup {
        let files = files
            .iter()
            .map(|(name, content)| {
                let path = directory.join(name);
                std::fs::write(&path, content).expect("file should be written");
                file(&path.to_string_lossy())
            })
            .collect();
        DuplicateGroup::new("movie".to_string(), files)
    }

    /// Delete files directly so tests never touch the system trash.
    fn remove_file(path: &std::path::Path) -> std::io::Result<()> {
        std::fs::remove_file(path)
    }

    /// Read a file in the directory, or `None` when it does not exist.
    fn read(directory: &std::path::Path, name: &str) -> Option<String> {
        std::fs::read_to_string(directory.join(name)).ok()
    }

    #[test]
    fn missing_keeper_does_not_delete_remaining_copies() {
        let tree = cli_tools_common::test_support::TempTree::new();
        let group = group_with_contents(tree.path(), &[("a.mp4", "VIDEO"), ("b.mp4", "VIDEO")]);
        let actions = [GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
        }];
        std::fs::remove_file(tree.join("a.mp4")).unwrap();

        let result = apply_actions_with(&[group], &actions, &remove_file, &mut Vec::new());

        assert_eq!(tree.files(), ["b.mp4"], "the remaining copy should not be deleted");
        assert_eq!(tree.read("b.mp4"), "VIDEO");
        assert!(result.unwrap_err().to_string().contains("a.mp4"));
    }

    #[test]
    fn directory_replacing_keeper_does_not_delete_rename_target() {
        let tree = cli_tools_common::test_support::TempTree::new();
        let group = group_with_contents(tree.path(), &[("a.mp4", "VIDEO"), ("b.mp4", "VIDEO")]);
        let actions = [GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("b".to_string()),
            },
        }];
        std::fs::remove_file(tree.join("a.mp4")).unwrap();
        tree.dir("a.mp4");

        let result = apply_actions_with(&[group], &actions, &remove_file, &mut Vec::new());

        assert_eq!(tree.files(), ["b.mp4"], "the rename target should not be deleted");
        assert_eq!(tree.read("b.mp4"), "VIDEO");
        assert!(tree.join("a.mp4").is_dir());
        assert!(result.unwrap_err().to_string().contains("a.mp4"));
    }

    #[test]
    fn keep_and_rename_onto_another_group_member_keeps_the_kept_content() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_with_contents(directory.path(), &[("Movie.1080p.mkv", "KEEP"), ("Movie.mkv", "OTHER")]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("Movie".to_string()),
            },
        }];

        apply_actions_with(&[group], &actions, &remove_file, &mut Vec::new()).expect("the action should succeed");

        assert_eq!(read(directory.path(), "Movie.mkv").as_deref(), Some("KEEP"));
        assert_eq!(read(directory.path(), "Movie.1080p.mkv"), None);
    }

    #[test]
    fn keep_and_rename_onto_an_unrelated_file_keeps_that_file() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        std::fs::write(directory.path().join("c.mp4"), "UNRELATED").expect("file should be written");
        let group = group_with_contents(directory.path(), &[("a.mp4", "A"), ("b.mp4", "B")]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("c".to_string()),
            },
        }];

        apply_actions_with(&[group], &actions, &remove_file, &mut Vec::new()).expect("the action should succeed");

        assert_eq!(read(directory.path(), "c.mp4").as_deref(), Some("UNRELATED"));
        assert_eq!(read(directory.path(), "a.mp4").as_deref(), Some("A"));
        assert_eq!(read(directory.path(), "b.mp4"), None);
    }

    #[test]
    fn keep_with_rename_reports_the_rename_and_the_deletions() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_with_contents(
            directory.path(),
            &[
                ("Movie.1080p.mkv", "KEEP"),
                ("Movie.720p.mkv", "OTHER"),
                ("Movie.mp4", "THIRD"),
            ],
        );
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("Movie".to_string()),
            },
        }];
        let mut changes = Vec::new();

        apply_actions_with(&[group], &actions, &remove_file, &mut changes).expect("the action should succeed");

        assert_eq!(
            changes,
            vec![
                PathChange::moved_file(
                    directory.path().join("Movie.1080p.mkv"),
                    directory.path().join("Movie.mkv")
                ),
                PathChange::removed_file(directory.path().join("Movie.720p.mkv")),
                PathChange::removed_file(directory.path().join("Movie.mp4")),
            ]
        );
    }

    #[test]
    fn rename_only_reports_the_rename() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_with_contents(directory.path(), &[("a.mp4", "A"), ("b.mp4", "B")]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::RenameOnly {
                rename_index: 0,
                new_name: "c".to_string(),
            },
        }];
        let mut changes = Vec::new();

        apply_actions_with(&[group], &actions, &remove_file, &mut changes).expect("the action should succeed");

        assert_eq!(
            changes,
            vec![PathChange::moved_file(
                directory.path().join("a.mp4"),
                directory.path().join("c.mp4")
            )]
        );
    }

    #[test]
    fn skipped_renames_and_failed_deletions_are_not_reported() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_with_contents(directory.path(), &[("a.mp4", "A"), ("b.mp4", "B")]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::RenameOnly {
                rename_index: 0,
                new_name: "b".to_string(),
            },
        }];
        let mut changes = Vec::new();
        let fail_delete = |_: &std::path::Path| -> std::io::Result<()> { Err(std::io::Error::other("refused")) };

        apply_actions_with(std::slice::from_ref(&group), &actions, &remove_file, &mut changes)
            .expect("the action should succeed");
        let keep = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
        }];
        apply_actions_with(&[group], &keep, &fail_delete, &mut changes).expect("the action should succeed");

        assert_eq!(changes, Vec::new());
    }

    #[test]
    fn build_renamed_path_rejects_path_traversal_and_handles_empty_extension() {
        let original = Path::new("/videos/show/clip.mp4");
        assert!(build_renamed_path(original, "../escape", "mp4").is_err());
        assert!(build_renamed_path(original, "sub/clip", "mp4").is_err());
        assert!(build_renamed_path(original, "..", "mp4").is_err());
        assert!(build_renamed_path(original, "  ", "mp4").is_err());
        assert_eq!(
            build_renamed_path(Path::new("/videos/clip"), "renamed", "").expect("empty ext"),
            PathBuf::from("/videos/renamed")
        );
    }

    #[test]
    fn build_renamed_path_rejects_names_windows_cannot_create() {
        let original = Path::new("/videos/show/clip.mp4");
        for stem in ["a:b", "what?", "star*", "nul"] {
            assert_eq!(
                build_renamed_path(original, stem, "mp4").is_err(),
                cfg!(windows),
                "{stem}"
            );
        }
        assert_eq!(
            build_renamed_path(Path::new("/videos/clip"), "name.", "").is_err(),
            cfg!(windows)
        );
        assert_eq!(
            build_renamed_path(original, "name.", "mp4").expect("the extension follows the dot"),
            PathBuf::from("/videos/show/name..mp4")
        );
    }

    #[test]
    fn rename_only_onto_an_existing_file_keeps_both_files() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_with_contents(directory.path(), &[("a.mp4", "A"), ("b.mp4", "B")]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::RenameOnly {
                rename_index: 0,
                new_name: "b".to_string(),
            },
        }];

        apply_actions_with(&[group], &actions, &remove_file, &mut Vec::new()).expect("the action should succeed");

        assert_eq!(read(directory.path(), "a.mp4").as_deref(), Some("A"));
        assert_eq!(read(directory.path(), "b.mp4").as_deref(), Some("B"));
    }
}

#[cfg(test)]
mod test_tui_locking {
    use std::cell::Cell;

    use cli_tools_db::locks::ActiveLockStore;

    use super::*;

    #[test]
    fn delete_duplicate_holds_active_lock_during_deletion() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let db_path = directory.path().join("cli-tools.db");
        let kept = directory.path().join("keep.1080p.mp4");
        let victim = directory.path().join("victim.720p.mp4");
        std::fs::write(&kept, b"keep").unwrap();
        std::fs::write(&victim, b"victim").unwrap();

        let dupefind_store = ActiveLockStore::open_at(db_path.clone(), "dupefind").unwrap();
        let observer_store = ActiveLockStore::open_at(db_path, "vconvert").unwrap();

        let files = [
            DupeFileInfo::new(kept, "mp4".to_string()),
            DupeFileInfo::new(victim.clone(), "mp4".to_string()),
        ];
        let identities = capture_reviewed_identities(&[DuplicateGroup::new("movie".to_string(), files.to_vec())]);
        let sorted_files: Vec<&DupeFileInfo> = files.iter().collect();
        let lock_held_during_delete = Cell::new(false);
        let delete_fn = |path: &Path| -> std::io::Result<()> {
            let locked = observer_store
                .is_locked_by_other(&victim)
                .ok()
                .flatten()
                .is_some_and(|holder| holder.tool == "dupefind");
            lock_held_during_delete.set(locked);
            std::fs::remove_file(path)
        };
        let mut changes = Vec::new();

        apply_single_group_action(
            &sorted_files,
            &DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
            &identities,
            &delete_fn,
            Some(&dupefind_store),
            None,
            &mut changes,
        )
        .expect("keep action should succeed");

        assert!(
            lock_held_during_delete.get(),
            "dupefind must hold an active lock on the file while deleting it"
        );
        assert!(
            observer_store.is_locked_by_other(&victim).unwrap().is_none(),
            "active lock must be released after deletion finishes"
        );
    }

    #[test]
    fn keep_with_rename_onto_occupant_holds_lock_without_self_blocking() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let db_path = directory.path().join("cli-tools.db");
        let kept = directory.path().join("a.mp4");
        let occupant = directory.path().join("b.mp4");
        std::fs::write(&kept, b"A").unwrap();
        std::fs::write(&occupant, b"B").unwrap();

        let dupefind_store = ActiveLockStore::open_at(db_path.clone(), "dupefind").unwrap();
        let observer_store = ActiveLockStore::open_at(db_path, "vconvert").unwrap();

        let files = [
            DupeFileInfo::new(kept.clone(), "mp4".to_string()),
            DupeFileInfo::new(occupant.clone(), "mp4".to_string()),
        ];
        let identities = capture_reviewed_identities(&[DuplicateGroup::new("movie".to_string(), files.to_vec())]);
        let sorted_files: Vec<&DupeFileInfo> = files.iter().collect();
        let kept_locked_during_delete = Cell::new(false);
        let occupant_locked_during_delete = Cell::new(false);
        let delete_fn = |path: &Path| -> std::io::Result<()> {
            kept_locked_during_delete.set(observer_store.is_locked_by_other(&kept).unwrap().is_some());
            occupant_locked_during_delete.set(observer_store.is_locked_by_other(&occupant).unwrap().is_some());
            std::fs::remove_file(path)
        };
        let mut changes = Vec::new();

        apply_single_group_action(
            &sorted_files,
            &DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("b".to_string()),
            },
            &identities,
            &delete_fn,
            Some(&dupefind_store),
            None,
            &mut changes,
        )
        .expect("keep with rename onto occupant should succeed");

        assert!(
            kept_locked_during_delete.get() && occupant_locked_during_delete.get(),
            "both source and occupant must be locked during rename-onto-occupant"
        );
        assert!(!kept.exists());
        assert_eq!(std::fs::read(&occupant).unwrap(), b"A");
        assert!(observer_store.is_locked_by_other(&occupant).unwrap().is_none());
    }
}

#[cfg(test)]
mod test_identity_guarded_disposal {
    use std::cell::Cell;
    use std::time::{Duration, SystemTime};

    use cli_tools_common::test_support::TempTree;

    use super::*;

    fn keep_first_action() -> Vec<GroupAction> {
        vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
        }]
    }

    #[test]
    fn refuses_to_delete_when_duplicate_is_replaced_by_directory() {
        let tree = TempTree::new();
        let kept = tree.file_with("a.mp4", "keeper");
        let victim = tree.file_with("b.mp4", "victim");
        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                DupeFileInfo::new(kept, "mp4".to_string()),
                DupeFileInfo::new(victim.clone(), "mp4".to_string()),
            ],
        );
        let identities = capture_reviewed_identities(std::slice::from_ref(&group));

        std::fs::remove_file(&victim).unwrap();
        std::fs::create_dir(&victim).unwrap();
        std::fs::write(victim.join("important.txt"), "keep").unwrap();

        let disposer_called = Cell::new(false);
        let disposer = |_: &Path| -> std::io::Result<()> {
            disposer_called.set(true);
            Ok(())
        };
        let mut changes = Vec::new();

        apply_actions_with_identities(&[group], &keep_first_action(), &identities, &disposer, &mut changes).unwrap();

        assert!(!disposer_called.get(), "disposer must not be called for a directory");
        assert_eq!(changes, Vec::<PathChange>::new(), "no removal may be queued");
        assert_eq!(std::fs::read_to_string(victim.join("important.txt")).unwrap(), "keep");
    }

    #[test]
    fn refuses_to_delete_when_duplicate_is_replaced_by_same_size_same_mtime_file_or_modified() {
        let tree = TempTree::new();
        let kept = tree.file_with("a.mp4", "keeper");
        let victim = tree.file_with("b.mp4", "123456");
        let fixed_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(&victim)
            .unwrap()
            .set_modified(fixed_time)
            .unwrap();
        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                DupeFileInfo::new(kept, "mp4".to_string()),
                DupeFileInfo::new(victim.clone(), "mp4".to_string()),
            ],
        );
        let identities = capture_reviewed_identities(std::slice::from_ref(&group));

        let replacement = tree.file_with("replacement.mp4", "654321");
        std::fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(fixed_time)
            .unwrap();
        std::fs::remove_file(&victim).unwrap();
        std::fs::rename(&replacement, &victim).unwrap();

        let disposer_called = Cell::new(false);
        let disposer = |_: &Path| -> std::io::Result<()> {
            disposer_called.set(true);
            Ok(())
        };
        let mut changes = Vec::new();
        apply_actions_with_identities(
            std::slice::from_ref(&group),
            &keep_first_action(),
            &identities,
            &disposer,
            &mut changes,
        )
        .unwrap();

        assert!(!disposer_called.get());
        assert_eq!(changes, Vec::<PathChange>::new());
        assert_eq!(tree.read("b.mp4"), "654321");

        // Re-capture identity, then modify the file in place (same inode, new size).
        let updated_identities = capture_reviewed_identities(std::slice::from_ref(&group));
        std::fs::write(&victim, "longer in-place update").unwrap();
        apply_actions_with_identities(
            &[group],
            &keep_first_action(),
            &updated_identities,
            &disposer,
            &mut changes,
        )
        .unwrap();

        assert!(!disposer_called.get());
        assert_eq!(changes, Vec::<PathChange>::new());
        assert_eq!(tree.read("b.mp4"), "longer in-place update");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_to_delete_when_duplicate_is_replaced_by_symlink_or_missing_identity() {
        let tree = TempTree::new();
        let kept = tree.file_with("a.mp4", "keeper");
        let victim = tree.file_with("b.mp4", "victim");
        let target = tree.file_with("other.mp4", "target");
        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                DupeFileInfo::new(kept, "mp4".to_string()),
                DupeFileInfo::new(victim.clone(), "mp4".to_string()),
            ],
        );
        let identities = capture_reviewed_identities(std::slice::from_ref(&group));

        std::fs::remove_file(&victim).unwrap();
        std::os::unix::fs::symlink(&target, &victim).unwrap();

        let disposer_called = Cell::new(false);
        let disposer = |_: &Path| -> std::io::Result<()> {
            disposer_called.set(true);
            Ok(())
        };
        let mut changes = Vec::new();
        apply_actions_with_identities(
            std::slice::from_ref(&group),
            &keep_first_action(),
            &identities,
            &disposer,
            &mut changes,
        )
        .unwrap();

        assert!(!disposer_called.get());
        assert_eq!(changes, Vec::<PathChange>::new());
        assert!(std::fs::symlink_metadata(&victim).unwrap().file_type().is_symlink());

        // Missing victim identity must fail closed even when the keeper is verified and victim is a regular file.
        std::fs::remove_file(&victim).unwrap();
        std::fs::write(&victim, "fresh regular").unwrap();
        let keeper_only: HashMap<PathBuf, RegularFileIdentity> = identities
            .iter()
            .filter(|(path, _)| *path != &victim)
            .map(|(path, identity)| (path.clone(), *identity))
            .collect();
        apply_actions_with_identities(
            std::slice::from_ref(&group),
            &keep_first_action(),
            &keeper_only,
            &disposer,
            &mut changes,
        )
        .unwrap();
        assert!(!disposer_called.get());
        assert_eq!(changes, Vec::<PathChange>::new());
        assert_eq!(tree.read("b.mp4"), "fresh regular");

        // Missing keeper identity must also fail closed and return an error without touching victim.
        assert!(
            apply_actions_with_identities(&[group], &keep_first_action(), &HashMap::new(), &disposer, &mut changes)
                .is_err()
        );
        assert!(!disposer_called.get());
        assert_eq!(changes, Vec::<PathChange>::new());
        assert_eq!(tree.read("b.mp4"), "fresh regular");
    }

    #[test]
    fn deletes_unchanged_reviewed_regular_file_and_records_removal() {
        let tree = TempTree::new();
        let kept = tree.file_with("a.mp4", "keeper");
        let victim = tree.file_with("b.mp4", "victim");
        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                DupeFileInfo::new(kept, "mp4".to_string()),
                DupeFileInfo::new(victim.clone(), "mp4".to_string()),
            ],
        );
        let identities = capture_reviewed_identities(std::slice::from_ref(&group));
        let mut changes = Vec::new();

        apply_actions_with_identities(
            &[group],
            &keep_first_action(),
            &identities,
            &|staged| std::fs::remove_file(staged),
            &mut changes,
        )
        .unwrap();

        assert!(!victim.exists());
        assert_eq!(changes, vec![PathChange::removed_file(&victim)]);
    }

    #[test]
    fn interactive_lock_fails_closed_on_store_errors_and_skips_deletion() {
        let tree = TempTree::new();
        let kept = tree.file_with("a.mp4", "keeper");
        let victim = tree.file_with("b.mp4", "victim");
        let db_path = tree.join("locks.redb");
        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                DupeFileInfo::new(kept, "mp4".to_string()),
                DupeFileInfo::new(victim.clone(), "mp4".to_string()),
            ],
        );
        let identities = capture_reviewed_identities(std::slice::from_ref(&group));
        let sorted_files: Vec<&DupeFileInfo> = group.files.iter().sorted_by_key(|file| &file.path).collect();

        assert!(matches!(
            acquire_lock(None, std::slice::from_ref(&victim), "delete", &victim),
            LockAttempt::Proceed(None)
        ));

        let store = ActiveLockStore::open_at(db_path.clone(), "dupefind").unwrap();
        assert!(matches!(
            acquire_lock(Some(&store), std::slice::from_ref(&victim), "delete", &victim),
            LockAttempt::Proceed(Some(_))
        ));

        let other = ActiveLockStore::open_at(db_path.clone(), "vconvert").unwrap();
        let busy = other.try_acquire(std::slice::from_ref(&victim), "convert").unwrap();
        assert!(matches!(
            acquire_lock(Some(&store), std::slice::from_ref(&victim), "delete", &victim),
            LockAttempt::Locked
        ));
        drop(busy);

        let failing = ActiveLockStore::open_at(db_path, "dupefind")
            .unwrap()
            .with_injected_acquire_failure("simulated redb write failure");
        let mut changes = Vec::new();
        apply_single_group_action(
            &sorted_files,
            &DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
            &identities,
            &|staged| std::fs::remove_file(staged),
            Some(&failing),
            None,
            &mut changes,
        )
        .unwrap();

        assert!(victim.is_file(), "victim must survive when lock acquisition fails");
        assert!(
            changes.is_empty(),
            "no path change may be recorded when lock acquisition fails"
        );
    }

    #[test]
    fn keep_skips_when_keeper_is_locked_and_aborts_when_keeper_changes_or_vanishes() {
        let tree = TempTree::new();
        let keeper = tree.file_with("a.mp4", "old keeper");
        let backup = tree.file_with("b.mp4", "backup copy");
        let extra = tree.file_with("c.mp4", "third copy");
        let db_path = tree.join("locks.redb");

        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                DupeFileInfo::new(keeper.clone(), "mp4".to_string()),
                DupeFileInfo::new(backup.clone(), "mp4".to_string()),
                DupeFileInfo::new(extra.clone(), "mp4".to_string()),
            ],
        );
        let identities = capture_reviewed_identities(std::slice::from_ref(&group));
        let sorted_files: Vec<&DupeFileInfo> = group.files.iter().sorted_by_key(|file| &file.path).collect();

        // Held keeper lease by another tool skips the entire group without deleting backups.
        let other_tool = ActiveLockStore::open_at(db_path.clone(), "vconvert").unwrap();
        let keeper_lease = other_tool
            .try_acquire(std::slice::from_ref(&keeper), "convert")
            .unwrap();
        let dupe_store = ActiveLockStore::open_at(db_path, "dupefind").unwrap();
        let mut changes = Vec::new();
        apply_single_group_action(
            &sorted_files,
            &DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
            &identities,
            &|staged| std::fs::remove_file(staged),
            Some(&dupe_store),
            None,
            &mut changes,
        )
        .unwrap();
        assert!(backup.is_file(), "held keeper lease must protect backup copies");
        assert!(extra.is_file(), "held keeper lease must protect extra copies");
        assert_eq!(changes, Vec::<PathChange>::new());
        drop(keeper_lease);

        // Replacing the keeper with a same-size, same-mtime regular file must abort before deleting backups.
        let original_mtime = std::fs::metadata(&keeper).unwrap().modified().unwrap();
        let temp_replacement = tree.file_with("a.mp4.new", "new keeper");
        std::fs::File::options()
            .write(true)
            .open(&temp_replacement)
            .unwrap()
            .set_modified(original_mtime)
            .unwrap();
        std::fs::rename(&temp_replacement, &keeper).unwrap();

        let replaced_err = apply_single_group_action(
            &sorted_files,
            &DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
            &identities,
            &|staged| std::fs::remove_file(staged),
            Some(&dupe_store),
            None,
            &mut changes,
        )
        .expect_err("replaced keeper must fail closed");
        assert!(
            replaced_err.to_string().contains("changed since review"),
            "{replaced_err:#}"
        );
        assert!(backup.is_file(), "backup must survive when keeper was replaced");
        assert!(extra.is_file(), "extra copy must survive when keeper was replaced");
        assert_eq!(changes, Vec::<PathChange>::new());

        // Missing keeper must abort without touching backups.
        std::fs::remove_file(&keeper).unwrap();
        assert!(
            apply_single_group_action(
                &sorted_files,
                &DuplicateAction::Keep {
                    keep_index: 0,
                    new_name: None,
                },
                &identities,
                &|staged| std::fs::remove_file(staged),
                Some(&dupe_store),
                None,
                &mut changes,
            )
            .is_err()
        );
        assert!(backup.is_file());
        assert!(extra.is_file());
    }

    #[test]
    fn keep_with_rename_rejects_replaced_keeper_and_succeeds_for_unchanged_keeper() {
        let tree = TempTree::new();
        let keeper = tree.file_with("a.mp4", "old keeper");
        let backup = tree.file_with("b.mp4", "backup copy");
        let extra = tree.file_with("c.mp4", "third copy");
        let db_path = tree.join("locks.redb");

        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                DupeFileInfo::new(keeper.clone(), "mp4".to_string()),
                DupeFileInfo::new(backup, "mp4".to_string()),
                DupeFileInfo::new(extra.clone(), "mp4".to_string()),
            ],
        );
        let stale_identities = capture_reviewed_identities(std::slice::from_ref(&group));
        let sorted_files: Vec<&DupeFileInfo> = group.files.iter().sorted_by_key(|file| &file.path).collect();
        let dupe_store = ActiveLockStore::open_at(db_path, "dupefind").unwrap();
        let mut changes = Vec::new();

        let temp_replacement = tree.file_with("a.mp4.new", "fresh keeper");
        std::fs::rename(&temp_replacement, &keeper).unwrap();

        let rename_err = apply_single_group_action(
            &sorted_files,
            &DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("b".to_string()),
            },
            &stale_identities,
            &|staged| std::fs::remove_file(staged),
            Some(&dupe_store),
            None,
            &mut changes,
        )
        .expect_err("keep-with-rename must fail closed when keeper was replaced");
        assert!(
            rename_err.to_string().contains("changed since review"),
            "{rename_err:#}"
        );
        assert_eq!(tree.read("b.mp4"), "backup copy");
        assert!(extra.is_file());
        assert_eq!(changes, Vec::<PathChange>::new());

        // Normal success case with an active lock store and rename onto occupant's name.
        let fresh_identities = capture_reviewed_identities(std::slice::from_ref(&group));
        apply_single_group_action(
            &sorted_files,
            &DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("b".to_string()),
            },
            &fresh_identities,
            &|staged| std::fs::remove_file(staged),
            Some(&dupe_store),
            None,
            &mut changes,
        )
        .unwrap();
        assert!(!keeper.exists());
        assert_eq!(tree.read("b.mp4"), "fresh keeper");
        assert!(!extra.exists());
        assert_eq!(changes.len(), 3);
    }
}

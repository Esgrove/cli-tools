//! Selection and inline filename editing state of the interactive view, and the decided group actions.

use crossterm::event::KeyCode;

use cli_tools_dupefind::DupeFileInfo;

use super::actions::build_renamed_path;

/// State for the interactive TUI
pub(super) struct TuiState {
    /// Current selection index in the file list
    pub(super) selected: usize,
    /// Whether we're in rename mode
    pub(super) editing: bool,
    /// Whether editing is rename-only (keep all files)
    pub(super) rename_only: bool,
    /// The new filename being edited
    pub(super) edit_buffer: String,
    /// Cursor position in edit buffer
    pub(super) cursor_pos: usize,
    /// Whether to show confirmation dialog
    pub(super) confirming: bool,
    /// Whether the help overlay is shown.
    pub(super) show_help: bool,
    /// Outcome of the last open or reveal, shown until the next key press.
    pub(super) message: Option<StatusMessage>,
}

/// A short note in the key hint line about the last open or reveal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StatusMessage {
    /// Text of the note.
    pub(super) text: String,
    /// The action failed.
    pub(super) is_error: bool,
}

/// Action to perform on a duplicate group
#[derive(Debug, Clone)]
pub(super) enum DuplicateAction {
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

/// Desktop action on the selected file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Launch {
    Open,
    Reveal,
}

impl TuiState {
    /// Create initial TUI state with the first entry selected.
    pub(super) const fn new() -> Self {
        Self {
            selected: 0,
            editing: false,
            rename_only: false,
            edit_buffer: String::new(),
            cursor_pos: 0,
            confirming: false,
            show_help: false,
            message: None,
        }
    }

    /// Show the outcome of opening or revealing `file` in the key hint line.
    pub(super) fn report_launch(&mut self, launch: Launch, file: &DupeFileInfo, result: std::io::Result<()>) {
        self.message = Some(match result {
            Ok(()) => StatusMessage {
                text: format!("{} {}", launch.past_tense(), file.filename),
                is_error: false,
            },
            Err(error) => StatusMessage {
                text: format!("Could not {} {}: {error}", launch.verb(), file.filename),
                is_error: true,
            },
        });
    }

    /// Move selection down by one row without exceeding the item count.
    pub(super) const fn select_next(&mut self, max: usize) {
        if self.selected < max.saturating_sub(1) {
            self.selected += 1;
        }
    }

    /// Move selection up by one row, clamping at zero.
    pub(super) const fn select_prev(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    /// Enter inline filename editing mode with `initial` as the buffer contents.
    pub(super) fn start_editing(&mut self, initial: &str) {
        self.editing = true;
        self.edit_buffer = initial.to_string();
        self.cursor_pos = 0;
    }

    /// Exit inline editing mode and reset the edit buffer and cursor.
    pub(super) fn stop_editing(&mut self) {
        self.editing = false;
        self.rename_only = false;
        self.edit_buffer.clear();
        self.cursor_pos = 0;
    }

    /// Move the edit cursor left by one UTF-8 character.
    pub(super) fn move_cursor_left(&mut self) {
        if self.cursor_pos > 0 {
            self.cursor_pos = self.edit_buffer.floor_char_boundary(self.cursor_pos - 1);
        }
    }

    /// Move the edit cursor right by one UTF-8 character.
    pub(super) fn move_cursor_right(&mut self) {
        if self.cursor_pos < self.edit_buffer.len() {
            self.cursor_pos = self.edit_buffer.ceil_char_boundary(self.cursor_pos + 1);
        }
    }

    /// Insert `character` at the current cursor byte offset and advance the cursor.
    pub(super) fn insert_char(&mut self, character: char) {
        self.edit_buffer.insert(self.cursor_pos, character);
        self.cursor_pos += character.len_utf8();
    }

    /// Delete the character immediately before the edit cursor.
    pub(super) fn delete_char(&mut self) {
        if self.cursor_pos > 0 {
            let previous_position = self.edit_buffer.floor_char_boundary(self.cursor_pos - 1);
            self.edit_buffer.replace_range(previous_position..self.cursor_pos, "");
            self.cursor_pos = previous_position;
        }
    }

    /// Delete the character at the current edit cursor position.
    pub(super) fn delete_char_forward(&mut self) {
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

impl Launch {
    /// The action as a verb.
    const fn verb(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Reveal => "reveal",
        }
    }

    /// The finished action.
    const fn past_tense(self) -> &'static str {
        match self {
            Self::Open => "Opened",
            Self::Reveal => "Revealed",
        }
    }
}

/// Handle a key press while the inline rename editor is active.
pub(super) fn handle_editing_key(
    code: KeyCode,
    state: &mut TuiState,
    files: &[&DupeFileInfo],
) -> Option<DuplicateAction> {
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

#[cfg(test)]
mod test_report_launch {
    use super::*;
    use crate::tui::test_helpers::file;

    #[test]
    fn success_and_failure_are_reported_with_the_file_name() {
        let info = file("/videos/movie.mp4");
        let mut state = TuiState::new();

        state.report_launch(Launch::Open, &info, Ok(()));
        assert_eq!(
            state.message,
            Some(StatusMessage {
                text: "Opened movie.mp4".to_string(),
                is_error: false,
            })
        );

        state.report_launch(Launch::Reveal, &info, Err(std::io::Error::other("no file manager")));
        assert_eq!(
            state.message,
            Some(StatusMessage {
                text: "Could not reveal movie.mp4: no file manager".to_string(),
                is_error: true,
            })
        );
    }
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

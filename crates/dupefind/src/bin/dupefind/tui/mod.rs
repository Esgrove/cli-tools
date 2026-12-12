//! Interactive terminal interface for reviewing and resolving duplicate groups.
//!
//! Holds the entry point, the terminal guard, and the event loop over the groups.

mod actions;
mod ranking;
mod render;
mod state;
#[cfg(test)]
mod test_helpers;

pub use self::ranking::find_best_file_index_with_metadata;

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Context;
use crossterm::ExecutableCommand;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use itertools::Itertools;
use ratatui::prelude::*;
use ratatui::widgets::ListState;

use cli_tools_dupefind::{DupeFileInfo, DuplicateGroup};
use cli_tools_media::video_info::VideoInfo;

use self::actions::{GroupAction, apply_actions, capture_reviewed_identities};
use self::render::render_ui;
use self::state::{DuplicateAction, TuiState, handle_editing_key};

/// RAII guard that leaves the alternate screen and disables raw mode on drop.
struct TerminalGuard {
    active: bool,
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

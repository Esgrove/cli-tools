//! Interactive terminal interface for reviewing and resolving duplicate groups.
//!
//! Holds the entry point, the terminal guard, and the event loop over the groups.

mod actions;
mod ranking;
mod render;
mod session;
mod state;
#[cfg(test)]
mod test_helpers;
mod theme;

pub use self::ranking::find_best_file_index_with_metadata;
pub use self::session::{InteractiveOptions, content_classes};
pub use self::theme::ThemeMode;

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Context;
use crossterm::ExecutableCommand;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use ratatui::prelude::*;
use ratatui::widgets::TableState;

use cli_tools_dupefind::DuplicateGroup;
use cli_tools_media::video_info::VideoInfo;

use self::actions::{GroupAction, apply_actions, capture_reviewed_identities};
use self::render::render_ui;
use self::session::{GroupStatus, GroupView, ReviewSession};
use self::state::{DuplicateAction, Launch, TuiState, handle_editing_key};
use self::theme::TuiTheme;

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
pub fn run_interactive(
    duplicates: &[DuplicateGroup],
    metadata: &HashMap<PathBuf, VideoInfo>,
    options: &InteractiveOptions,
) -> anyhow::Result<()> {
    let reviewed_identities = capture_reviewed_identities(duplicates);
    let mut session = ReviewSession::new(duplicates, metadata, options, TuiTheme::from_environment(options.theme));
    let mut guard = TerminalGuard::enter()?;

    let backend = CrosstermBackend::new(std::io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let actions = interactive_loop(&mut terminal, duplicates, &mut session)?;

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
    session: &mut ReviewSession,
) -> anyhow::Result<Vec<GroupAction>> {
    let mut actions: Vec<GroupAction> = Vec::new();

    for (group_index, group) in duplicates.iter().enumerate() {
        let view = GroupView::new(group_index, group, session.metadata);
        let action = handle_duplicate_group(terminal, session, &view)?;
        let status = match &action {
            DuplicateAction::Quit => break,
            DuplicateAction::Skip => GroupStatus::Skipped,
            DuplicateAction::Keep { new_name: None, .. } => GroupStatus::Kept,
            DuplicateAction::Keep { new_name: Some(_), .. } | DuplicateAction::RenameOnly { .. } => {
                GroupStatus::Renamed
            }
        };
        session.set_status(group_index, status);
        if status != GroupStatus::Skipped {
            actions.push(GroupAction { group_index, action });
        }
    }

    Ok(actions)
}

/// Handle a single duplicate group interactively
fn handle_duplicate_group(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    session: &ReviewSession,
    group: &GroupView,
) -> anyhow::Result<DuplicateAction> {
    let files = group.files.as_slice();
    if files.is_empty() {
        return Ok(DuplicateAction::Skip);
    }
    let mut state = TuiState::new();
    state.selected = group.best_index;
    let mut table_state = TableState::default();

    loop {
        terminal.draw(|frame| render_ui(frame, session, group, &state, &mut table_state))?;

        if let Event::Key(key_event) = event::read()? {
            if key_event.kind != KeyEventKind::Press {
                continue;
            }
            if key_event.modifiers.contains(KeyModifiers::CONTROL) && matches!(key_event.code, KeyCode::Char('c' | 'C'))
            {
                return Ok(DuplicateAction::Quit);
            }

            state.message = None;
            if state.show_help {
                state.show_help = false;
            } else if state.editing {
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
                    KeyCode::Up | KeyCode::Char('k') => state.select_prev(),
                    KeyCode::Down | KeyCode::Char('j') => state.select_next(files.len()),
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
                    KeyCode::Char('o') => {
                        let selected_file = files.get(state.selected).context("Selected file is unavailable")?;
                        state.report_launch(
                            Launch::Open,
                            selected_file,
                            cli_tools_common::open_path(&selected_file.path),
                        );
                    }
                    KeyCode::Char('e') => {
                        let selected_file = files.get(state.selected).context("Selected file is unavailable")?;
                        state.report_launch(
                            Launch::Reveal,
                            selected_file,
                            cli_tools_common::reveal_path(&selected_file.path),
                        );
                    }
                    KeyCode::Char('?') => state.show_help = true,
                    _ => {}
                }
            }
        }
    }
}

//! Commands for all jobs of the list, in the menu of the window.

use cli_tools_filemove::{JobCommand, JobState};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::{Context, WeakEntity};

use crate::app::AppView;
use crate::closing::{OpenSettings, Quit};
use crate::job_row::JobRow;

/// The commands in the order of the menu.
const COMMANDS: [AllJobs; 3] = [AllJobs::Pause, AllJobs::Continue, AllJobs::RemoveFinished];

/// Which entries of the menu do something, since the menu outlives the drawn rows.
#[derive(Debug, Clone, Copy)]
pub struct MainMenu([bool; COMMANDS.len()]);

/// A command for every job whose state allows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AllJobs {
    /// Hold the waiting and the running jobs still.
    Pause,
    /// Continue the jobs that did not finish.
    Continue,
    /// Take the finished jobs off the list, and keep those that can continue.
    RemoveFinished,
}

impl MainMenu {
    /// Look at what the jobs allow.
    pub fn new(rows: &[JobRow]) -> Self {
        Self(COMMANDS.map(|command| rows.iter().any(|row| command.is_for(row))))
    }

    /// Fill the menu of the window.
    pub fn fill(self, menu: PopupMenu, view: &WeakEntity<AppView>) -> PopupMenu {
        COMMANDS
            .into_iter()
            .zip(self.0)
            .fold(menu, |menu, (command, is_useful)| {
                let view = view.clone();
                menu.item(
                    PopupMenuItem::new(command.label())
                        .disabled(!is_useful)
                        .on_click(move |_, _, cx| {
                            // The view is gone only when the window closes.
                            let _ = view.update(cx, |view, cx| view.run_for_all(command, cx));
                        }),
                )
            })
            .separator()
            .menu("Settings", Box::new(OpenSettings))
            .separator()
            .menu("Quit", Box::new(Quit))
    }
}

impl AllJobs {
    /// The text of the menu entry.
    const fn label(self) -> &'static str {
        match self {
            Self::Pause => "Pause all",
            Self::Continue => "Continue all",
            Self::RemoveFinished => "Remove finished",
        }
    }

    /// What each job is told.
    const fn command(self) -> JobCommand {
        match self {
            Self::Pause => JobCommand::Pause,
            Self::Continue => JobCommand::Resume,
            Self::RemoveFinished => JobCommand::Remove,
        }
    }

    /// Whether the command is for a job.
    fn is_for(self, row: &JobRow) -> bool {
        match self {
            Self::Pause => row.can_pause(),
            Self::Continue => row.can_resume(),
            Self::RemoveFinished => row.status.state == JobState::Finished,
        }
    }
}

impl AppView {
    /// Run a command for every job that allows it, and show the last problem.
    fn run_for_all(&mut self, command: AllJobs, cx: &mut Context<Self>) {
        let mut jobs: Vec<_> = self
            .rows
            .iter()
            .filter(|row| command.is_for(row))
            .map(JobRow::id)
            .collect();
        if command == AllJobs::Pause {
            // A waiting job that gives way to one above it could start when that one is paused.
            jobs.reverse();
        }
        let results = jobs
            .into_iter()
            .map(|id| self.session.queue.command(id, command.command()))
            .collect::<Vec<_>>();
        let result = results.into_iter().rfind(Result::is_err).unwrap_or(Ok(()));
        self.show_result(result, cx);
    }
}

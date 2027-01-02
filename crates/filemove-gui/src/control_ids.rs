//! Ids of the controls, shared by the views and the tests that drive them.
//!
//! The controls of a row are told apart by the number of their job, see [`of_job`].

use cli_tools_filemove::{DriveType, JobId};
use gpui_kit::ElementId;

/// The row of a job.
pub const JOB_ROW: &str = "job-row";

/// The handle that a waiting job is dragged by.
pub const HANDLE: &str = "job-handle";

/// Opens the menu of a job.
pub const MENU: &str = "job-menu";

/// Holds a job still.
pub const PAUSE: &str = "job-pause";

/// Continues a job.
pub const RESUME: &str = "job-resume";

/// Stops a job for good.
pub const STOP: &str = "job-stop";

/// Takes a job that ended off the list.
pub const REMOVE: &str = "job-remove";

/// Submits the failed files of a job again.
pub const RETRY: &str = "job-retry";

/// Chooses how a job is verified.
pub const VERIFY: &str = "job-verify";

/// Chooses what a job does with existing files.
pub const CONFLICT: &str = "job-conflict";

/// Chooses whether a job may ask.
pub const UNATTENDED: &str = "job-unattended";

/// Skips a file whose target exists.
pub const ANSWER_SKIP: &str = "answer-skip";

/// Gives a file whose target exists another name.
pub const ANSWER_RENAME: &str = "answer-rename";

/// Replaces an existing target that is older.
pub const ANSWER_OLDER: &str = "answer-older";

/// Replaces an existing target.
pub const ANSWER_OVERWRITE: &str = "answer-overwrite";

/// Makes the answer count for the whole job.
pub const APPLY_TO_ALL: &str = "answer-apply-to-all";

/// Opens and closes the file list of a job.
pub const FILES: &str = "job-files";

/// Shows only the files with a problem.
pub const ONLY_PROBLEMS: &str = "files-only-problems";

/// Copies the files with a problem as text.
pub const COPY_PROBLEMS: &str = "files-copy-problems";

/// The tooltip with a text that is cut off.
pub const WHOLE_TEXT: &str = "whole-text";

/// Leaves a file out of a job, followed by its row.
pub const REMOVE_FILE: &str = "file-remove";

/// Asks where the chosen files are copied.
pub const COPY_SELECTION: &str = "selection-copy";

/// Asks where the chosen files are moved.
pub const MOVE_SELECTION: &str = "selection-move";

/// Forgets the chosen files.
pub const CLEAR_SELECTION: &str = "selection-clear";

/// Says how to add files while there are no jobs.
pub const EMPTY_HINT: &str = "empty-hint";

/// Why a command was refused.
pub const ERROR_LINE: &str = "error-line";

/// Takes the message about a refused command away.
pub const DISMISS_ERROR: &str = "error-dismiss";

/// Opens the menu of the window.
pub const MAIN_MENU: &str = "main-menu";

/// Stops the last files and quits.
pub const QUIT_NOW: &str = "quit-now";

/// What the close button does.
pub const CLOSE_BUTTON: &str = "settings-close-button";

/// How much of Explorer goes through filemove.
#[cfg(windows)]
pub const EXPLORER: &str = "settings-explorer";

/// The key that leaves an operation to Explorer.
#[cfg(windows)]
pub const BYPASS_KEY: &str = "settings-bypass-key";

/// Opens the settings.
pub const SETTINGS: &str = "settings";

/// How new transfers are verified.
pub const VERIFICATION: &str = "settings-verification";

/// What new transfers do with existing files.
pub const EXISTING_FILES: &str = "settings-existing-files";

/// Whether new transfers never ask.
pub const NEVER_ASK: &str = "settings-never-ask";

/// Whether new transfers copy alternate data streams.
pub const STREAMS: &str = "settings-streams";

/// How many jobs run at once.
pub const MAX_JOBS: &str = "settings-max-jobs";

/// The type of the drives that nothing is known about.
pub const DEFAULT_DRIVE_TYPE: &str = "settings-default-drive-type";

/// The type of a drive, followed by its place.
pub const DRIVE_TYPE: &str = "settings-drive-type";

/// The id of a control in the row of a job.
#[must_use]
pub fn of_job(control: &'static str, id: JobId) -> ElementId {
    (control, id.0).into()
}

/// The id of a cell in the open file list.
#[must_use]
pub fn file_cell(row: usize, column: usize) -> ElementId {
    ElementId::from((ElementId::from(("file-cell", row)), column.to_string()))
}

/// The id of a limit of a drive type, by its place among the limits.
#[must_use]
pub fn limit_control(drive_type: DriveType, place: usize) -> ElementId {
    ElementId::from((ElementId::from(("settings-limit", place)), drive_type.to_string()))
}

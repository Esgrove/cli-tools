//! Ids of the controls, shared by the views and the tests that drive them.
//!
//! The controls of a row are told apart by the number of their job, see [`of_job`].

use cli_tools_filemove::JobId;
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

/// Turns the verification of a job on or off.
pub const VERIFY: &str = "job-verify";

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

/// Leaves a file out of a job, followed by its row.
pub const REMOVE_FILE: &str = "file-remove";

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

//! Ids of the controls, shared by the views and the tests that drive them.
//!
//! The controls of a row are told apart by the number of their job, see [`of_job`].

use cli_tools_filemove::JobId;
use gpui_kit::ElementId;

/// The row of a job.
pub const JOB_ROW: &str = "job-row";

/// The id of a control in the row of a job.
#[must_use]
pub fn of_job(control: &'static str, id: JobId) -> ElementId {
    (control, id.0).into()
}

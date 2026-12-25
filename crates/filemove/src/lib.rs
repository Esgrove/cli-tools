//! Engine that copies and moves files in parallel, verifies them, and recovers from errors.
//!
//! A [`TransferJob`] describes what is copied or moved and where it goes.
//! Nothing here reads command line arguments or prints.

pub mod job;
pub mod options;

pub use job::{FileOutcome, FileResult, JobId, JobSource, JobState, Operation, TransferJob};
pub use options::{ConflictPolicy, TransferOptions, VerifyMode};

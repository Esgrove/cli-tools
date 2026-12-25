//! Engine that copies and moves files in parallel, verifies them, and recovers from errors.
//!
//! A [`TransferJob`] describes what is copied or moved and where it goes.
//! [`Planner`] expands it into files, and [`conflict`] decides about targets that already exist.
//! Nothing here reads command line arguments or prints.

pub mod conflict;
pub mod job;
pub mod options;
pub mod planner;

pub use conflict::{Conflict, ConflictAnswer, ConflictFile, ConflictResolver, SkipConflicts};
pub use job::{FileOutcome, FileResult, JobId, JobSource, JobState, Operation, TransferJob};
pub use options::{ConflictPolicy, TransferOptions, VerifyMode};
pub use planner::{PlanItem, PlannedDirectory, PlannedFile, Planner, is_rename_only};

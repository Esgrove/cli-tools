//! Engine that copies and moves files in parallel, verifies them, and recovers from errors.
//!
//! A [`TransferJob`] describes what is copied or moved and where it goes.
//! [`Planner`] expands it into files, and [`conflict`] decides about targets that already exist.
//! [`transfer`] moves one file at a time and never removes a source before its copy is complete and verified.
//! Nothing here reads command line arguments or prints.

pub mod conflict;
pub mod control;
pub mod job;
pub mod options;
pub mod planner;
pub mod retry;
pub mod transfer;

pub use conflict::{Conflict, ConflictAnswer, ConflictFile, ConflictResolver, SkipConflicts};
pub use control::{JobControl, StopMode};
pub use job::{FileOutcome, FileResult, JobId, JobSource, JobState, Operation, TransferJob};
pub use options::{ConflictPolicy, TransferOptions, VerifyMode};
pub use planner::{PlanItem, PlannedDirectory, PlannedFile, Planner, is_rename_only};
pub use retry::RetryPolicy;
pub use transfer::{JobLocks, SystemBackend, TransferBackend};

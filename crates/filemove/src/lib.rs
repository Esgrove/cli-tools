//! Engine that copies and moves files in parallel, verifies them, and recovers from errors.
//!
//! A [`TransferJob`] describes what is copied or moved and where it goes.
//! [`Planner`] expands it into files, and [`conflict`] decides about targets that already exist.
//! [`transfer`] moves one file at a time and never removes a source before its copy is complete and verified.
//! [`run_job`] does all of it on worker threads and reports to a [`TransferObserver`].
//! [`DriveMap`] finds the drives of a job, and the [`Scheduler`] decides from them which job may start.
//! The [`Journal`] stores the queue, so jobs continue after a crash.
//! A [`JobQueue`] owns all of these for a program that runs many jobs,
//! a [`QueueHost`] takes requests of other processes for it, and a [`QueueClient`] sends them.
//! Nothing here reads command line arguments or prints.

pub mod client;
#[cfg(windows)]
pub mod clipboard;
pub mod config;
pub mod config_file;
pub mod conflict;
pub mod control;
pub mod drives;
#[cfg(windows)]
pub mod explorer;
pub mod file_list;
pub mod host;
pub mod index_sync;
pub mod job;
pub mod journal;
pub mod observer;
pub mod options;
pub mod pipeline;
pub mod planner;
pub mod protocol;
pub mod queue;
pub mod retry;
pub mod scheduler;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod transfer;

pub use client::QueueClient;
pub use conflict::{Conflict, ConflictAnswer, ConflictFile, ConflictResolver, SkipConflicts};
pub use control::{JobControl, StopMode};
pub use drives::{DriveConfig, DriveInfo, DriveMap, DriveType, JobDrives, TypeOrigin};
pub use host::{QueueHost, QueueServer};
pub use index_sync::IndexSync;
pub use job::{FileOutcome, FileResult, JobId, JobSource, JobState, Operation, TransferJob};
pub use journal::{Journal, JournaledJob};
pub use observer::{JobProgress, JobSnapshot, TransferEvent, TransferObserver};
pub use options::{ConflictPolicy, TransferOptions, VerifyMode};
pub use pipeline::{FileRecorder, JobEnvironment, JobSummary, RunSettings, run_job};
pub use planner::{PlanItem, PlannedDirectory, PlannedFile, Planner, is_rename_only};
pub use protocol::{QueueRequest, QueueResponse, WindowRequest};
pub use queue::{
    FilesInFlight, JobCommand, JobFile, JobFileState, JobMessage, JobMessageKind, JobQueue, JobStatus, QueueSetup,
};
pub use retry::RetryPolicy;
pub use scheduler::{QueueMove, Scheduler, WaitReason};
pub use transfer::{JobLocks, SystemBackend, TransferBackend};

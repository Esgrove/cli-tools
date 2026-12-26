//! What a job reports while it runs: events for a [`TransferObserver`], and counters in [`JobProgress`].
//!
//! A front end that draws at its own pace reads a [`JobSnapshot`] whenever it wants to,
//! and one that follows every file implements the observer.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use cli_tools_common::PathChange;
use serde::{Deserialize, Serialize};

use crate::job::{FileOutcome, FileResult};

/// Receives the steps of a job, from several threads at once.
///
/// Every method does nothing by default, and `()` reports nothing.
pub trait TransferObserver: Send + Sync {
    /// Something happened.
    fn on_event(&self, _event: TransferEvent<'_>) {}

    /// This many more bytes of a file were copied.
    fn on_progress(&self, _file: FileNumber, _bytes: u64) {}
}

/// Number of a file in its job, in the order the files were planned.
pub type FileNumber = u64;

/// Counters of a running job that any thread can read.
#[derive(Debug, Default)]
pub struct JobProgress {
    /// Number of files planned so far.
    files_total: AtomicU64,
    /// Size of the files planned so far.
    bytes_total: AtomicU64,
    /// Whether the totals are final.
    is_planned: AtomicBool,
    /// Number of files that need nothing more.
    files_done: AtomicU64,
    /// Number of files that failed.
    files_failed: AtomicU64,
    /// Number of files that were skipped.
    files_skipped: AtomicU64,
    /// Number of copies that were compared with their source.
    files_verified: AtomicU64,
    /// Bytes of the files that are done, and of the ones in flight as far as they are copied.
    bytes_done: AtomicU64,
    /// Bytes that were really written, for the speed.
    bytes_copied: AtomicU64,
    /// Whether the most recent step was a verification.
    is_verifying: AtomicBool,
    /// The file that started last.
    current: Mutex<Option<PathBuf>>,
}

/// The progress of a job at one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSnapshot {
    /// Number of files planned so far.
    pub files_total: u64,
    /// Size of the files planned so far.
    pub bytes_total: u64,
    /// Whether the totals are final.
    pub is_planned: bool,
    /// Number of files that need nothing more, whatever became of them.
    pub files_done: u64,
    /// Number of files that failed.
    pub files_failed: u64,
    /// Number of files that were skipped.
    pub files_skipped: u64,
    /// Number of copies that were compared with their source.
    pub files_verified: u64,
    /// Bytes that need nothing more, including the files that were skipped or renamed.
    pub bytes_done: u64,
    /// Bytes that were really written, for the speed.
    pub bytes_copied: u64,
    /// Whether the most recent step was a verification.
    pub is_verifying: bool,
    /// The file that started last.
    pub current: Option<PathBuf>,
}

/// One step of a job.
#[derive(Debug)]
pub enum TransferEvent<'a> {
    /// Every source was walked, and the totals are final.
    Planned {
        /// Number of files in the job.
        files: u64,
        /// Size of the files in bytes.
        bytes: u64,
    },
    /// The files that are left need more space than the target drive has.
    LowSpace {
        /// Bytes that are still to be written.
        needed: u64,
        /// Free bytes on the target drive.
        available: u64,
    },
    /// A file is being transferred.
    FileStarted {
        /// Number of the file.
        file: FileNumber,
        /// Path of the source.
        source: &'a Path,
        /// Planned path of the target.
        target: &'a Path,
        /// Size in bytes.
        size: u64,
    },
    /// The copy of a file starts over, so its reported bytes no longer count.
    FileRestarted(FileNumber),
    /// A copy is complete and is being compared with its source.
    FileVerifying(FileNumber),
    /// A step of a file failed and is repeated after the delay.
    FileRetrying {
        /// Number of the file.
        file: FileNumber,
        /// What failed.
        error: &'a io::Error,
        /// Time until the next attempt.
        delay: Duration,
    },
    /// A file was handled.
    FileFinished {
        /// Number of the file.
        file: FileNumber,
        /// What happened to it.
        result: &'a FileResult,
    },
    /// A file in flight was stopped and is as it was before.
    FileStopped(FileNumber),
    /// A whole directory was renamed on its volume.
    DirectoryMoved {
        /// Path before the move.
        source: &'a Path,
        /// Path after the move.
        target: &'a Path,
    },
    /// A path changed, which the filefind index should follow.
    Changed(&'a PathChange),
    /// Something went wrong that did not stop any file.
    Warning(&'a str),
}

impl JobProgress {
    /// The progress of a job of which these files were handled.
    #[must_use]
    pub fn from_results(results: &[FileResult], is_planned: bool) -> Self {
        let progress = Self {
            is_planned: AtomicBool::new(is_planned),
            ..Self::default()
        };
        for result in results {
            progress.plan_file(result.size);
            progress.finish_file(result, 0);
        }
        progress
    }

    /// Read all counters.
    #[must_use]
    pub fn snapshot(&self) -> JobSnapshot {
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        JobSnapshot {
            files_total: read(&self.files_total),
            bytes_total: read(&self.bytes_total),
            is_planned: self.is_planned.load(Ordering::Relaxed),
            files_done: read(&self.files_done),
            files_failed: read(&self.files_failed),
            files_skipped: read(&self.files_skipped),
            files_verified: read(&self.files_verified),
            bytes_done: read(&self.bytes_done),
            bytes_copied: read(&self.bytes_copied),
            is_verifying: self.is_verifying.load(Ordering::Relaxed),
            current: self.current.lock().unwrap_or_else(PoisonError::into_inner).clone(),
        }
    }

    /// Count a planned file.
    pub(crate) fn plan_file(&self, size: u64) {
        self.files_total.fetch_add(1, Ordering::Relaxed);
        self.bytes_total.fetch_add(size, Ordering::Relaxed);
    }

    /// Mark the totals as final.
    pub(crate) fn finish_planning(&self) {
        self.is_planned.store(true, Ordering::Relaxed);
    }

    /// Remember the file that started.
    pub(crate) fn start_file(&self, path: &Path) {
        self.is_verifying.store(false, Ordering::Relaxed);
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = Some(path.to_path_buf());
    }

    /// Remember that a verification started.
    pub(crate) fn start_verifying(&self) {
        self.is_verifying.store(true, Ordering::Relaxed);
    }

    /// Count copied bytes.
    pub(crate) fn advance(&self, bytes: u64) {
        self.bytes_done.fetch_add(bytes, Ordering::Relaxed);
        self.bytes_copied.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Take back the bytes of a file that starts over or was stopped.
    pub(crate) fn take_back(&self, bytes: u64) {
        self.bytes_done.fetch_sub(bytes, Ordering::Relaxed);
    }

    /// Count a file that needs nothing more, of which `reported` bytes were counted already.
    pub(crate) fn finish_file(&self, result: &FileResult, reported: u64) {
        self.files_done.fetch_add(1, Ordering::Relaxed);
        // The counter wraps for a file that grew after it was planned, which gives the planned size again.
        self.bytes_done
            .fetch_add(result.size.wrapping_sub(reported), Ordering::Relaxed);
        let counter = match &result.outcome {
            FileOutcome::Copied { verified: true } => &self.files_verified,
            FileOutcome::Skipped(_) => &self.files_skipped,
            FileOutcome::Failed(_) => &self.files_failed,
            FileOutcome::Copied { verified: false } | FileOutcome::Renamed => return,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

impl TransferObserver for () {}

#[cfg(test)]
mod test_job_progress {
    use super::*;

    #[test]
    fn results_of_an_earlier_run_are_counted() {
        let results = [
            result(10, FileOutcome::Copied { verified: true }),
            result(20, FileOutcome::Failed("lost".to_string())),
        ];
        let snapshot = JobProgress::from_results(&results, true).snapshot();
        assert_eq!((snapshot.files_total, snapshot.files_done), (2, 2));
        assert_eq!((snapshot.files_verified, snapshot.files_failed), (1, 1));
        assert_eq!((snapshot.bytes_total, snapshot.bytes_done), (30, 30));
        assert_eq!(snapshot.bytes_copied, 0);
        assert!(snapshot.is_planned);
    }

    fn result(size: u64, outcome: FileOutcome) -> FileResult {
        FileResult {
            source: PathBuf::from("from"),
            target: PathBuf::from("to"),
            size,
            outcome,
        }
    }

    #[test]
    fn every_outcome_counts_the_whole_file_as_done() {
        let progress = JobProgress::default();
        for size in [10, 20, 30, 40, 50] {
            progress.plan_file(size);
        }
        progress.finish_planning();
        progress.start_file(Path::new("from"));
        progress.advance(10);
        progress.finish_file(&result(10, FileOutcome::Copied { verified: true }), 10);
        progress.finish_file(&result(20, FileOutcome::Skipped(String::new())), 0);
        progress.advance(7);
        progress.finish_file(&result(30, FileOutcome::Failed(String::new())), 7);
        progress.finish_file(&result(40, FileOutcome::Renamed), 0);
        // The file grew by five bytes while the job ran.
        progress.advance(55);
        progress.start_verifying();
        progress.finish_file(&result(50, FileOutcome::Copied { verified: false }), 55);

        assert_eq!(
            progress.snapshot(),
            JobSnapshot {
                files_total: 5,
                bytes_total: 150,
                is_planned: true,
                files_done: 5,
                files_failed: 1,
                files_skipped: 1,
                files_verified: 1,
                bytes_done: 150,
                bytes_copied: 72,
                is_verifying: true,
                current: Some(PathBuf::from("from")),
            }
        );
    }

    #[test]
    fn a_restarted_file_gives_its_bytes_back() {
        let progress = JobProgress::default();
        progress.advance(5);
        progress.take_back(5);
        progress.advance(8);
        let snapshot = progress.snapshot();
        assert_eq!((snapshot.bytes_done, snapshot.bytes_copied), (8, 13));
    }
}

//! The files of a job as others see them: what was started, and what became of it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

use crate::job::{FileOutcome, FileResult};
use crate::observer::FileNumber;

/// One file of a job that was started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobFile {
    /// Absolute path of the source.
    pub source: PathBuf,
    /// Absolute path of the target.
    pub target: PathBuf,
    /// Size in bytes.
    pub size: u64,
    /// What happens to it.
    pub state: JobFileState,
}

/// The files of a job, in the order they were started.
#[derive(Debug, Default)]
pub(super) struct JobFiles {
    /// The files and where they are.
    pub(super) list: Mutex<FileList>,
    /// Grows with every change.
    pub(super) revision: AtomicU64,
}

/// Contents of [`JobFiles`].
#[derive(Debug, Default)]
pub(super) struct FileList {
    /// The files.
    pub(super) files: Vec<JobFile>,
    /// Places of the files of the current run.
    pub(super) places: HashMap<FileNumber, usize>,
}

/// What happens to a file of a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobFileState {
    /// Its bytes are being copied.
    Copying,
    /// Its copy is being compared with the source.
    Verifying,
    /// A step failed for this reason, and is tried again soon.
    Retrying(String),
    /// It was stopped before it was complete, and is as it was before.
    Stopped,
    /// It needs nothing more.
    Done(FileOutcome),
}

impl From<FileResult> for JobFile {
    fn from(result: FileResult) -> Self {
        Self {
            source: result.source,
            target: result.target,
            size: result.size,
            state: JobFileState::Done(result.outcome),
        }
    }
}

impl JobFiles {
    /// The files that an earlier process handled.
    pub(super) fn from_results(results: Vec<FileResult>) -> Self {
        let files = results.into_iter().map(JobFile::from).collect();
        Self {
            list: Mutex::new(FileList {
                files,
                places: HashMap::new(),
            }),
            revision: AtomicU64::new(0),
        }
    }

    /// Forget the files that the next run handles again.
    pub(super) fn begin_run(&self) {
        self.change(|list| {
            list.places.clear();
            list.files
                .retain(|file| matches!(&file.state, JobFileState::Done(outcome) if !is_failure(outcome)));
        });
    }

    /// Add a file that starts.
    pub(super) fn add(&self, number: FileNumber, file: JobFile) {
        self.change(|list| {
            list.places.insert(number, list.files.len());
            list.files.push(file);
        });
    }

    /// Change the state of a file that was started.
    pub(super) fn set_state(&self, number: FileNumber, state: JobFileState) {
        self.change(|list| {
            let place = list.places.get(&number).copied();
            if let Some(file) = place.and_then(|place| list.files.get_mut(place)) {
                file.state = state;
            }
        });
    }

    /// Note the result of a file, which may never have started.
    pub(super) fn finish(&self, number: FileNumber, result: &FileResult) {
        self.change(|list| {
            let file = JobFile::from(result.clone());
            let place = list.places.get(&number).copied();
            match place.and_then(|place| list.files.get_mut(place)) {
                Some(started) => *started = file,
                None => list.files.push(file),
            }
        });
    }

    /// Add a result that belongs to no planned file, such as a directory that moved whole.
    pub(super) fn add_result(&self, result: &FileResult) {
        self.change(|list| list.files.push(JobFile::from(result.clone())));
    }

    /// The results of the files that are done.
    pub(super) fn results(&self) -> Vec<FileResult> {
        let list = self.lock();
        let done = list.files.iter().filter_map(|file| match &file.state {
            JobFileState::Done(outcome) => Some(FileResult {
                source: file.source.clone(),
                target: file.target.clone(),
                size: file.size,
                outcome: outcome.clone(),
            }),
            _ => None,
        });
        done.collect()
    }

    /// Lock the list. A panic in another thread does not make it unusable.
    pub(super) fn lock(&self) -> MutexGuard<'_, FileList> {
        self.list.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Change the list.
    fn change(&self, change: impl FnOnce(&mut FileList)) {
        change(&mut self.lock());
        self.revision.fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether a file failed.
pub(super) const fn is_failure(outcome: &FileOutcome) -> bool {
    matches!(outcome, FileOutcome::Failed(_))
}

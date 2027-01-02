//! What the queue does with the events and the questions of a running job.

use std::sync::PoisonError;
use std::time::Duration;

use cli_tools_common::format_size;

use super::job_files::{JobFile, JobFileState};
use super::{JobMessage, JobRun, Shared};
use crate::conflict::{Conflict, ConflictAnswer, ConflictResolver};
use crate::job::{FileOutcome, FileResult};
use crate::observer::{TransferEvent, TransferObserver};
use crate::options::ConflictPolicy;

/// Longest time a question waits before it looks at the options of its job again.
const QUESTION_INTERVAL: Duration = Duration::from_millis(500);

/// Follows a run and asks its questions.
pub(super) struct RunObserver<'a> {
    /// The queue.
    pub(super) shared: &'a Shared,
    /// The run.
    pub(super) run: &'a JobRun,
}

impl RunObserver<'_> {
    /// Show a problem of the whole job.
    pub(super) fn show(&self, message: JobMessage) {
        let mut state = self.shared.lock();
        if let Ok(job) = state.job(self.run.id) {
            job.message = Some(message);
        }
        self.shared.notify(&mut state);
    }
}

impl TransferObserver for RunObserver<'_> {
    fn on_event(&self, event: TransferEvent<'_>) {
        let files = &self.run.files;
        match event {
            TransferEvent::FileStarted {
                file,
                source,
                target,
                size,
            } => {
                let started = JobFile {
                    source: source.to_path_buf(),
                    target: target.to_path_buf(),
                    size,
                    state: JobFileState::Copying,
                };
                files.add(file, started);
            }
            TransferEvent::FileRestarted(file) => files.set_state(file, JobFileState::Copying),
            TransferEvent::FileVerifying(file) => files.set_state(file, JobFileState::Verifying),
            TransferEvent::FileStopped(file) => files.set_state(file, JobFileState::Stopped),
            TransferEvent::FileFinished { file, result } => {
                // The files of earlier runs are reported again, but are still in the list.
                let is_earlier = self
                    .run
                    .earlier
                    .as_ref()
                    .is_some_and(|earlier| earlier.contains(&result.source));
                if !is_earlier {
                    files.finish(file, result);
                }
            }
            TransferEvent::Changed(change) => {
                if let Some(index) = &*self.shared.index.lock().unwrap_or_else(PoisonError::into_inner) {
                    index.push(change.clone());
                }
            }
            TransferEvent::LowSpace { needed, available } => self.show(JobMessage::warning(format!(
                "The target drive has {} free, but up to {} may be needed",
                format_size(available),
                format_size(needed)
            ))),
            TransferEvent::FileRetrying { file, error, .. } => {
                files.set_state(file, JobFileState::Retrying(error.to_string()));
            }
            TransferEvent::Warning(message) => self.show(JobMessage::warning(message)),
            TransferEvent::DirectoryMoved { source, target } => files.add_result(&FileResult {
                source: source.to_path_buf(),
                target: target.to_path_buf(),
                size: 0,
                outcome: FileOutcome::Renamed,
            }),
            TransferEvent::Planned { .. } => {}
        }
    }
}

impl ConflictResolver for RunObserver<'_> {
    fn resolve(&self, conflict: &Conflict) -> Option<ConflictAnswer> {
        let mut state = self.shared.lock();
        state.job(self.run.id).ok()?.conflict = Some(conflict.clone());
        self.shared.notify(&mut state);
        let answer = loop {
            if self.run.control.stop_mode().is_some() {
                break None;
            }
            // The options can change while the question is open.
            let policy = self.run.control.options().effective_conflict();
            if policy != ConflictPolicy::Ask {
                break Some(ConflictAnswer {
                    policy,
                    apply_to_all: false,
                });
            }
            if let Some(answer) = state.job(self.run.id).ok()?.answer.take() {
                break Some(answer);
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, QUESTION_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        };
        if let Ok(job) = state.job(self.run.id) {
            job.conflict = None;
            job.answer = None;
        }
        self.shared.notify(&mut state);
        drop(state);
        answer
    }
}

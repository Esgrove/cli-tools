//! Cleaning up after a crash when the job does not run again.
//!
//! A job that continues cleans up by itself before it starts.
//! One that is stopped or removed instead is cleaned up on a thread of its own, since a share can take long to answer.
//! Runs on the same drives wait for it, so it never finds the copies of a run that starts later.
//! The copies of jobs that already run, here or in another process, are protected by the locks on their targets,
//! which every cleanup asks for before it removes a copy.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::thread;

use super::job_files::JobFiles;
use super::{JobMessage, JobRun, QueueState, Shared};
use crate::job::{FileOutcome, FileResult, JobId, Operation};
use crate::journal::{CrashCleanup, InterruptedFile, clean_up_after_crash};
use crate::pipeline::FileRecorder;

/// A cleanup that has not ended yet.
pub(super) struct PendingCleanup {
    /// The job that it cleans up after.
    pub(super) id: JobId,
    /// The drives and shares that it changes.
    drives: HashSet<OsString>,
    /// Whether the job leaves the list afterwards.
    pub(super) is_removal: bool,
}

impl PendingCleanup {
    /// A cleanup that changes files at these paths.
    pub(super) fn new<'a>(id: JobId, paths: impl IntoIterator<Item = &'a Path>) -> Self {
        Self {
            id,
            drives: paths.into_iter().map(drive_of).collect(),
            is_removal: false,
        }
    }

    /// Whether a run has to wait for the cleanup.
    fn holds(&self, run: &JobRun) -> bool {
        let sources = run.job.sources.iter().map(|source| source.path.as_path());
        let mut paths = sources.chain([run.job.target.as_path()]);
        self.id == run.id || paths.any(|path| self.drives.contains(&drive_of(path)))
    }
}

impl Shared {
    /// Wait until no cleanup can touch the files of a run.
    pub(super) fn wait_for_cleanups(&self, run: &JobRun) {
        drop(
            self.changed
                .wait_while(self.lock(), |state| {
                    state.cleanups.iter().any(|cleanup| cleanup.holds(run))
                })
                .unwrap_or_else(PoisonError::into_inner),
        );
    }

    /// Note that the last run of a move finished these sources, although the crash came before it could store that.
    ///
    /// The next run would report them as missing otherwise.
    pub(super) fn note_moved(
        &self,
        id: JobId,
        operation: Operation,
        files: &JobFiles,
        earlier: &mut Option<Arc<HashSet<PathBuf>>>,
        moved: &[InterruptedFile],
    ) {
        // A copy never removes a source, so somebody else did.
        if operation != Operation::Move || moved.is_empty() {
            return;
        }
        let results: Vec<FileResult> = moved
            .iter()
            .map(|file| FileResult {
                source: file.source.clone(),
                target: file.target.clone(),
                size: fs::metadata(&file.target)
                    .ok()
                    .filter(fs::Metadata::is_file)
                    .map_or(0, |metadata| metadata.len()),
                outcome: FileOutcome::Renamed,
            })
            .collect();
        for result in &results {
            files.add_result(result);
        }
        Arc::make_mut(earlier.get_or_insert_default()).extend(moved.iter().map(|file| file.source.clone()));
        self.write_journal(move |journal| {
            journal.recorder(id).finished(&results);
            Ok(())
        });
    }

    /// Show what a cleanup kept, or take the job off the list when that was asked for.
    pub(super) fn finish_cleanup(&self, id: JobId, cleanup: &CrashCleanup) {
        let mut state = self.lock();
        if let Ok(job) = state.job(id) {
            self.note_moved(id, job.job.operation, &job.files, &mut job.earlier, &cleanup.moved);
        }
        let is_removal = state
            .cleanups
            .iter()
            .any(|cleanup| cleanup.id == id && cleanup.is_removal);
        state.cleanups.retain(|cleanup| cleanup.id != id);
        if let Some(message) = describe_kept(&cleanup.kept) {
            // The job stays on the list then, since nothing else names the copies.
            if let Ok(job) = state.job(id) {
                job.message = Some(JobMessage::error(message));
            }
        } else if is_removal {
            self.forget(&mut state, id);
        }
        self.notify(&mut state);
    }

    /// Clean up after the files of a job that were in flight when a crash ended it, if there are any.
    pub(super) fn clean_up(this: &Arc<Self>, state: &mut QueueState, id: JobId) {
        let Ok(job) = state.job(id) else {
            return;
        };
        let files = std::mem::take(&mut job.interrupted);
        if files.is_empty() {
            return;
        }
        let paths = files
            .iter()
            .flat_map(|file| [file.source.as_path(), file.target.as_path()]);
        state.cleanups.push(PendingCleanup::new(id, paths));
        let shared = Arc::clone(this);
        thread::spawn(move || {
            // A panic must not leave the cleanup pending, since runs wait for it.
            let cleanup = catch_unwind(AssertUnwindSafe(|| {
                clean_up_after_crash(&files, &shared.locks.usage_check())
            }))
            .unwrap_or_default();
            shared.finish_cleanup(id, &cleanup);
        });
    }

    /// Take a job off the list, after its cleanup if it needs one.
    ///
    /// The journal keeps it until then, so the next process finds it again if this one ends too early.
    pub(super) fn remove(this: &Arc<Self>, state: &mut QueueState, id: JobId) {
        Self::clean_up(this, state, id);
        match state.cleanups.iter_mut().find(|cleanup| cleanup.id == id) {
            Some(cleanup) => cleanup.is_removal = true,
            None => this.forget(state, id),
        }
    }

    /// Take a job off the list and out of the journal.
    fn forget(&self, state: &mut QueueState, id: JobId) {
        state.jobs.retain(|job| job.id != id);
        self.write_journal(move |journal| journal.remove(id));
    }
}

/// Name the copies that a cleanup kept, or return `None` when there are none.
pub(super) fn describe_kept(kept: &[PathBuf]) -> Option<String> {
    if kept.is_empty() {
        return None;
    }
    let paths: Vec<String> = kept.iter().map(|path| path.display().to_string()).collect();
    Some(format!(
        "The source of an interrupted file is gone, so its copy was kept: {}",
        paths.join(", ")
    ))
}

/// The drive letter or the share of a path, without asking the drive.
fn drive_of(path: &Path) -> OsString {
    path.components()
        .next()
        .map_or_default(|drive| drive.as_os_str().to_ascii_lowercase())
}

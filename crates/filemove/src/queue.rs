//! The queue of one process: its jobs, the threads that run them, and the commands that change them.
//!
//! A [`JobQueue`] is what a window or a pipe server talks to.
//! It asks the [`Scheduler`] after every change which jobs may start, and runs each one on its own thread.
//! Its methods return at once and touch no file system, so a window can call them from its event handlers.
//! Only [`JobQueue::submit`] waits until the job is stored.

#![expect(
    clippy::significant_drop_tightening,
    reason = "the journal has to get the changes in the order the state had them, so they are sent under its lock"
)]

mod cleanup;
mod job_files;
mod job_message;
mod journal_writer;
mod run_observer;

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use cleanup::{PendingCleanup, describe_kept};
pub use job_files::{JobFile, JobFileState};
use job_files::{JobFiles, is_failure};
pub use job_message::{JobMessage, JobMessageKind};
use journal_writer::JournalWriter;
use run_observer::RunObserver;

use crate::config::FilemoveConfig;
use crate::conflict::{Conflict, ConflictAnswer};
use crate::control::{JobControl, StopMode};
use crate::drives::{DriveMap, JobDrives};
use crate::index_sync::IndexSync;
use crate::job::{FileOutcome, FileResult, JobId, JobState, Operation, TransferJob};
use crate::journal::{InterruptedFile, Journal, JournaledJob, clean_up_after_crash};
use crate::observer::{JobProgress, JobSnapshot};
use crate::options::TransferOptions;
use crate::pipeline::{FileRecorder, JobEnvironment, JobSummary, run_job};
use crate::planner::{PlanItem, PlannedFile, Planner};
use crate::scheduler::{QueueMove, Scheduler, WaitReason};
use crate::transfer::{JobLocks, TransferBackend};

/// What a queue needs from its process.
pub struct QueueSetup {
    /// Settings of the user.
    pub config: FilemoveConfig,
    /// The file operations.
    pub backend: Arc<dyn TransferBackend>,
    /// Keeps other tools away from the files.
    pub locks: JobLocks,
    /// Stores the jobs, or `None` to forget them when the process ends.
    pub journal: Option<Journal>,
    /// Passes changed paths to the filefind index.
    pub index: IndexSync,
}

/// A handle to the queue. Clones share it.
#[derive(Clone)]
pub struct JobQueue {
    /// What the handles and the threads share.
    shared: Arc<Shared>,
}

/// One job as others see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobStatus {
    /// Its number.
    pub id: JobId,
    /// Whether it copies or moves.
    pub operation: Operation,
    /// The first file or directory that it transfers.
    pub source: PathBuf,
    /// Number of files and directories that it was given.
    pub source_count: usize,
    /// The directory that receives them.
    pub target: PathBuf,
    /// How the files are transferred.
    pub options: TransferOptions,
    /// Where it is in its life.
    pub state: JobState,
    /// How far it is.
    pub progress: JobSnapshot,
    /// Why it does not start, when it is waiting.
    pub wait: Option<WaitReason>,
    /// The question that it waits for.
    pub conflict: Option<Conflict>,
    /// The latest problem that concerns the whole job.
    pub message: Option<JobMessage>,
}

/// The files that are being transferred.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FilesInFlight {
    /// Number of files.
    pub files: usize,
    /// Bytes of them that are still to be copied.
    pub bytes: u64,
}

/// What the handles and the threads of a queue share.
struct Shared {
    /// Settings of the user, with the drives that follow from them.
    settings: Mutex<QueueSettings>,
    /// The file operations.
    backend: Arc<dyn TransferBackend>,
    /// Keeps other tools away from the files.
    locks: JobLocks,
    /// Passes changed paths to the filefind index, until the queue is closed.
    index: Mutex<Option<IndexSync>>,
    /// Stores the jobs.
    journal: Option<JournalWriter>,
    /// The jobs.
    state: Mutex<QueueState>,
    /// Wakes everything that waits for a change of the state.
    changed: Condvar,
}

/// The settings that new runs use.
#[derive(Clone)]
struct QueueSettings {
    /// Settings of the user.
    config: Arc<FilemoveConfig>,
    /// Finds the drives of the jobs.
    drives: Arc<DriveMap>,
}

/// The jobs and their order.
struct QueueState {
    /// Every job that was not removed, in the order it is shown.
    jobs: Vec<QueuedJob>,
    /// Decides which job starts.
    scheduler: Scheduler,
    /// Number of the next job.
    next_id: u64,
    /// Grows with every change except the progress of the files.
    revision: u64,
    /// Number of jobs with a thread.
    running: usize,
    /// How the queue was asked to stop, if it was.
    stop: Option<StopMode>,
    /// What is being cleaned up after a crash, for jobs that do not run.
    cleanups: Vec<PendingCleanup>,
}

/// One job.
struct QueuedJob {
    /// Its number.
    id: JobId,
    /// What it transfers.
    job: Arc<TransferJob>,
    /// Where it is in its life.
    state: JobState,
    /// Whether it has a thread.
    is_active: bool,
    /// Whether the user cancelled it, which a stopping queue does not.
    is_cancelled: bool,
    /// Its drives, once they are found.
    drives: Option<JobDrives>,
    /// Controls the current run.
    control: Arc<JobControl>,
    /// Counts the current or the last run.
    progress: Arc<JobProgress>,
    /// The files that were started so far.
    files: Arc<JobFiles>,
    /// What earlier runs did, or `None` before the first one.
    earlier: Option<Arc<HashSet<PathBuf>>>,
    /// The files that were in flight when a crash ended an earlier run.
    interrupted: Vec<InterruptedFile>,
    /// The question that it waits for.
    conflict: Option<Conflict>,
    /// The answer that its thread did not take yet.
    answer: Option<ConflictAnswer>,
    /// The latest problem that concerns the whole job.
    message: Option<JobMessage>,
}

/// What the thread of one run takes from its job.
struct JobRun {
    /// Its number.
    id: JobId,
    /// What it transfers.
    job: Arc<TransferJob>,
    /// Its drives.
    drives: JobDrives,
    /// Controls the run.
    control: Arc<JobControl>,
    /// Counts the run.
    progress: Arc<JobProgress>,
    /// The files that were started so far.
    files: Arc<JobFiles>,
    /// What earlier runs did.
    earlier: Option<Arc<HashSet<PathBuf>>>,
    /// The files that were in flight when a crash ended an earlier run.
    interrupted: Vec<InterruptedFile>,
}

/// What to do with a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobCommand {
    /// Hold it still, or keep it from starting.
    Pause,
    /// Continue it, also after it was cancelled or failed.
    Resume,
    /// Stop it for good. The files in flight leave nothing behind and keep their sources.
    Cancel,
    /// Start it now, whatever its drives are doing.
    Start,
    /// Take a job that ended off the list.
    Remove,
    /// Change its place among the waiting jobs.
    Reorder(QueueMove),
    /// Change its options, for the files that start next.
    SetOptions(TransferOptions),
    /// Leave this source file out of a job that has not started.
    Exclude(PathBuf),
    /// Answer its question about this source.
    Answer(PathBuf, ConflictAnswer),
}

impl JobQueue {
    /// Create the queue, and continue the jobs that the journal holds.
    ///
    /// Jobs that ended without a problem are not shown again.
    ///
    /// # Errors
    /// Returns an error if the journal cannot be read.
    pub fn new(setup: QueueSetup) -> Result<Self> {
        let stored = setup.journal.as_ref().map(Journal::load).transpose()?;
        let drive_config = setup.config.drive_config();
        let max_jobs = drive_config.max_jobs;
        let shared = Arc::new(Shared {
            settings: Mutex::new(QueueSettings {
                config: Arc::new(setup.config),
                drives: Arc::new(DriveMap::new(drive_config)),
            }),
            backend: setup.backend,
            locks: setup.locks,
            index: Mutex::new(Some(setup.index)),
            journal: setup.journal.map(JournalWriter::new),
            state: Mutex::new(QueueState {
                jobs: Vec::new(),
                scheduler: Scheduler::new(max_jobs),
                next_id: 1,
                revision: 0,
                running: 0,
                stop: None,
                cleanups: Vec::new(),
            }),
            changed: Condvar::new(),
        });
        let mut waiting = Vec::new();
        let mut state = shared.lock();
        for stored in stored.into_iter().flatten() {
            state.next_id = state.next_id.max(stored.id.0 + 1);
            if stored.state == JobState::Finished && !stored.finished.iter().any(is_problem) {
                let id = stored.id;
                shared.write_journal(move |journal| journal.remove(id));
                continue;
            }
            let job = QueuedJob::from(stored);
            if !job.state.is_final() {
                state.scheduler.add(job.id, None);
                state.scheduler.set_held(job.id, job.state == JobState::Paused);
                waiting.push(job.id);
            }
            let (id, state_of_job) = (job.id, job.state);
            state.jobs.push(job);
            if state_of_job == JobState::Cancelled {
                // The process may have ended before the cleanup did.
                Shared::clean_up(&shared, &mut state, id);
            }
        }
        drop(state);
        for id in waiting {
            shared.find_drives(id);
        }
        Ok(Self { shared })
    }

    /// Add a job at the end of the queue, and return its number once it is stored.
    ///
    /// # Errors
    /// Returns an error if the job is not valid, cannot be stored, or the queue is stopping.
    pub fn submit(&self, job: TransferJob) -> Result<JobId> {
        job.validate()?;
        let job = Arc::new(job);
        let (id, stored) = {
            let mut state = self.shared.lock();
            anyhow::ensure!(state.stop.is_none(), "The queue is stopping");
            let id = JobId(state.next_id);
            state.next_id += 1;
            state.jobs.push(QueuedJob::new(id, Arc::clone(&job)));
            state.scheduler.add(id, None);
            let stored = self.shared.journal.as_ref().map(|writer| {
                let (sender, receiver) = channel();
                writer.send(move |journal| {
                    let _ = sender.send(journal.add(id, &job));
                });
                receiver
            });
            self.shared.notify(&mut state);
            (id, stored)
        };
        if let Some(Ok(Err(error))) = stored.map(|stored| stored.recv()) {
            let mut state = self.shared.lock();
            state.scheduler.remove(id);
            state.jobs.retain(|job| job.id != id);
            self.shared.notify(&mut state);
            return Err(error);
        }
        self.shared.find_drives(id);
        Ok(id)
    }

    /// The settings that the queue uses.
    #[must_use]
    pub fn config(&self) -> Arc<FilemoveConfig> {
        self.shared.settings().config
    }

    /// Use other settings from now on.
    ///
    /// The running jobs keep the drive limits they started with, and every job keeps its own options.
    /// The sizes of the file operations belong to the backend, so they only change with a new queue.
    pub fn set_config(&self, config: FilemoveConfig) {
        let drive_config = config.drive_config();
        let max_jobs = drive_config.max_jobs;
        let is_same = drive_config == *self.shared.settings().drives.config();
        {
            let mut settings = self.shared.settings.lock().unwrap_or_else(PoisonError::into_inner);
            settings.config = Arc::new(config);
            if !is_same {
                settings.drives = Arc::new(DriveMap::new(drive_config));
            }
        }
        if is_same {
            return;
        }
        let waiting: Vec<JobId> = {
            let mut state = self.shared.lock();
            state.scheduler.set_max_jobs(max_jobs);
            Shared::start_ready(&self.shared, &mut state);
            let waiting = state.jobs.iter().filter(|job| !job.is_active && !job.state.is_final());
            waiting.map(|job| job.id).collect()
        };
        for id in waiting {
            self.shared.find_drives(id);
        }
    }

    /// Submit the failed files of a job as a new job.
    ///
    /// # Errors
    /// Returns an error if there is no such job or none of its files failed.
    pub fn retry_failed(&self, id: JobId) -> Result<JobId> {
        let (job, files) = {
            let mut state = self.shared.lock();
            let job = state.job(id)?;
            (Arc::clone(&job.job), Arc::clone(&job.files))
        };
        let retry = job.retry_failed(&files.results());
        self.submit(retry.with_context(|| format!("No file of job {id} failed"))?)
    }

    /// Change a job.
    ///
    /// # Errors
    /// Returns an error if there is no such job or its state does not allow the command.
    pub fn command(&self, id: JobId, command: JobCommand) -> Result<()> {
        let mut guard = self.shared.lock();
        let state = &mut *guard;
        match command {
            JobCommand::Pause => self.shared.pause(state, id),
            JobCommand::Resume => self.shared.resume(state, id),
            JobCommand::Cancel => Shared::cancel(&self.shared, state, id),
            JobCommand::Start => {
                state.job(id)?;
                anyhow::ensure!(state.scheduler.force(id), "Job {id} is not waiting");
                state.job(id)?.state = JobState::Waiting;
                self.shared
                    .write_journal(move |journal| journal.set_state(id, JobState::Waiting));
                Ok(())
            }
            JobCommand::Remove => {
                anyhow::ensure!(state.job(id)?.state.is_final(), "Job {id} has not ended");
                Shared::remove(&self.shared, state, id);
                Ok(())
            }
            JobCommand::Reorder(queue_move) => {
                state.job(id)?;
                if state.scheduler.reorder(id, queue_move) {
                    state.follow_scheduler();
                    self.shared.store_order(state);
                }
                Ok(())
            }
            JobCommand::SetOptions(options) => {
                let job = state.job(id)?;
                anyhow::ensure!(!job.state.is_final(), "Job {id} has ended");
                Arc::make_mut(&mut job.job).options = options;
                job.control.set_options(options);
                let changed = Arc::clone(&job.job);
                self.shared.write_journal(move |journal| journal.set_job(id, &changed));
                Ok(())
            }
            JobCommand::Exclude(source) => {
                let job = state.job(id)?;
                anyhow::ensure!(!job.is_active && !job.state.is_final(), "Job {id} has started");
                Arc::make_mut(&mut job.job).excluded.insert(source);
                let changed = Arc::clone(&job.job);
                self.shared.write_journal(move |journal| journal.set_job(id, &changed));
                Ok(())
            }
            JobCommand::Answer(source, answer) => {
                let job = state.job(id)?;
                let is_asked = job
                    .conflict
                    .as_ref()
                    .is_some_and(|conflict| conflict.source.path == source);
                anyhow::ensure!(is_asked, "Job {id} does not ask about {}", source.display());
                job.answer = Some(answer);
                Ok(())
            }
        }?;
        Shared::start_ready(&self.shared, state);
        drop(guard);
        Ok(())
    }

    /// Every job in the order of the queue.
    #[must_use]
    pub fn jobs(&self) -> Vec<JobStatus> {
        let state = self.shared.lock();
        let mut reasons = state.scheduler.wait_reasons();
        state
            .jobs
            .iter()
            .map(|job| job.status(reasons.remove(&job.id)))
            .collect()
    }

    /// What a job transfers.
    ///
    /// # Errors
    /// Returns an error if there is no such job.
    pub fn transfer_job(&self, id: JobId) -> Result<Arc<TransferJob>> {
        Ok(Arc::clone(&self.shared.lock().job(id)?.job))
    }

    /// Number of files that a job started so far.
    ///
    /// # Errors
    /// Returns an error if there is no such job.
    pub fn file_count(&self, id: JobId) -> Result<usize> {
        Ok(self.files_of(id)?.lock().files.len())
    }

    /// Some of the files that a job started, in the order they started. The range may go past the end.
    ///
    /// # Errors
    /// Returns an error if there is no such job.
    pub fn files(&self, id: JobId, range: Range<usize>) -> Result<Vec<JobFile>> {
        let files = self.files_of(id)?;
        let list = files.lock();
        let end = range.end.min(list.files.len());
        Ok(list.files.get(range.start.min(end)..end).unwrap_or_default().to_vec())
    }

    /// The files of a job that failed or were skipped, in the order they started.
    ///
    /// # Errors
    /// Returns an error if there is no such job.
    pub fn problem_files(&self, id: JobId) -> Result<Vec<JobFile>> {
        let files = self.files_of(id)?;
        let list = files.lock();
        let problems = list.files.iter().filter(|file| {
            matches!(
                file.state,
                JobFileState::Done(FileOutcome::Failed(_) | FileOutcome::Skipped(_))
            )
        });
        Ok(problems.cloned().collect())
    }

    /// The files that a job transfers when it starts.
    ///
    /// This walks its sources, which can take long, so it does not belong on a thread that must not wait.
    ///
    /// # Errors
    /// Returns an error if there is no such job.
    pub fn planned_files(&self, id: JobId) -> Result<Vec<PlannedFile>> {
        let job = Arc::clone(&self.shared.lock().job(id)?.job);
        let mut planner = Planner::new(&job);
        let mut files = Vec::new();
        while let Some(item) = planner.next() {
            match item {
                PlanItem::File(file) => files.push(file),
                PlanItem::RenameDirectory(directory) => planner.expand(directory),
                PlanItem::CreateDirectory(_) | PlanItem::Unplanned(_) => {}
            }
        }
        Ok(files)
    }

    /// A number that grows whenever the file list of a job changes.
    ///
    /// # Errors
    /// Returns an error if there is no such job.
    pub fn files_revision(&self, id: JobId) -> Result<u64> {
        Ok(self.files_of(id)?.revision.load(Ordering::Relaxed))
    }

    /// Wait until something other than the progress differs from `revision`, and return the current revision.
    #[must_use]
    pub fn wait_for_change(&self, revision: u64, timeout: Duration) -> u64 {
        self.shared
            .changed
            .wait_timeout_while(self.shared.lock(), timeout, |state| state.revision == revision)
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .revision
    }

    /// Whether any job transfers files or is paused in the middle of them.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.shared.lock().running > 0
    }

    /// The files that are being transferred, which a drain finishes.
    #[must_use]
    pub fn in_flight(&self) -> FilesInFlight {
        let state = self.shared.lock();
        let mut in_flight = FilesInFlight::default();
        for job in state.jobs.iter().filter(|job| job.is_active) {
            let list = job.files.lock();
            let sizes = |is_wanted: fn(&JobFileState) -> bool| -> u64 {
                let files = list.files.iter().filter(|file| is_wanted(&file.state));
                files.map(|file| file.size).sum()
            };
            let is_moving = |state: &JobFileState| !matches!(state, JobFileState::Done(_) | JobFileState::Stopped);
            let done = sizes(|state| matches!(state, JobFileState::Done(_)));
            // The count covers the finished files whole, so the rest of it belongs to the files in flight.
            let copied = job.progress.snapshot().bytes_done.saturating_sub(done);
            in_flight.files += list.files.iter().filter(|file| is_moving(&file.state)).count();
            in_flight.bytes += sizes(is_moving).saturating_sub(copied);
        }
        in_flight
    }

    /// Start no more files. The jobs that are not complete stay in the journal and continue in the next process.
    ///
    /// Draining lets the files in flight finish, and cancelling stops them too, also after a drain.
    pub fn stop(&self, mode: StopMode) {
        let mut state = self.shared.lock();
        if state.stop != Some(StopMode::Cancel) {
            state.stop = Some(mode);
        }
        for job in state.jobs.iter().filter(|job| job.is_active) {
            match mode {
                StopMode::Drain => job.control.drain(),
                StopMode::Cancel => job.control.cancel(),
            }
        }
        self.shared.notify(&mut state);
    }

    /// Wait until no job runs, and return whether that happened in time.
    #[must_use]
    pub fn wait_until_idle(&self, timeout: Duration) -> bool {
        self.shared
            .changed
            .wait_timeout_while(self.shared.lock(), timeout, |state| state.running > 0)
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .running
            == 0
    }

    /// Pass on the last index changes and finish writing the journal.
    ///
    /// Call it at the end of the process, after [`Self::stop`] and [`Self::wait_until_idle`].
    pub fn close(&self) {
        let index = self.shared.index.lock().unwrap_or_else(PoisonError::into_inner).take();
        drop(index);
        if let Some(writer) = &self.shared.journal {
            writer.flush();
        }
    }

    /// The file list of a job.
    fn files_of(&self, id: JobId) -> Result<Arc<JobFiles>> {
        Ok(Arc::clone(&self.shared.lock().job(id)?.files))
    }
}

impl JobStatus {
    /// What the job is doing or waiting for, in a few words.
    #[must_use]
    pub fn describe_state(&self) -> String {
        if self.conflict.is_some() {
            return "Waiting for an answer".to_string();
        }
        match (self.state, self.wait) {
            (JobState::Waiting, Some(WaitReason::Job(id))) => return format!("Awaiting job {id}"),
            (JobState::Waiting, Some(WaitReason::Drives)) => "Finding its drives",
            (JobState::Waiting, _) => "In queue",
            (JobState::Running, _) if self.progress.is_verifying => "Verifying",
            (JobState::Running, _) => match self.operation {
                Operation::Copy => "Copying",
                Operation::Move => "Moving",
            },
            (JobState::Paused, _) => "Paused",
            (JobState::Finished, _) => "Finished",
            (JobState::Cancelled, _) => "Cancelled",
            (JobState::Failed, _) => "Failed",
        }
        .to_string()
    }

    /// The sources in a few words, the first one with its whole path.
    #[must_use]
    pub fn describe_sources(&self) -> String {
        match self.source_count.saturating_sub(1) {
            0 => self.source.display().to_string(),
            count => format!("{} and {count} more", self.source.display()),
        }
    }
}

impl Shared {
    /// The current settings.
    fn settings(&self) -> QueueSettings {
        self.settings.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Find the drives of a job on a thread of its own, since a share that is offline takes long to say so.
    fn find_drives(self: &Arc<Self>, id: JobId) {
        let shared = Arc::clone(self);
        thread::spawn(move || {
            let Some(job) = shared.lock().job(id).ok().map(|job| Arc::clone(&job.job)) else {
                return;
            };
            let found = shared.settings().drives.drives_of_job(&job);
            let mut state = shared.lock();
            match (state.job(id), found) {
                (Ok(job), Ok(drives)) => {
                    job.drives = Some(drives.clone());
                    state.scheduler.set_drives(id, drives);
                }
                // A job that runs already has the drives that it needs.
                (Ok(job), Err(error)) if !job.is_active && !job.state.is_final() => {
                    job.state = JobState::Failed;
                    let text = format!("The drives of the transfer cannot be reached: {error}");
                    job.message = Some(JobMessage::error(text));
                    state.scheduler.remove(id);
                    shared.write_journal(move |journal| journal.set_state(id, JobState::Failed));
                }
                _ => {}
            }
            Self::start_ready(&shared, &mut state);
        });
    }

    /// Hold a job.
    fn pause(&self, state: &mut QueueState, id: JobId) -> Result<()> {
        let job = state.job(id)?;
        anyhow::ensure!(!job.state.is_final(), "Job {id} has ended");
        job.state = JobState::Paused;
        if job.is_active {
            job.control.pause();
        } else {
            state.scheduler.set_held(id, true);
        }
        self.write_journal(move |journal| journal.set_state(id, JobState::Paused));
        Ok(())
    }

    /// Continue a job that is held or that ended early.
    fn resume(self: &Arc<Self>, state: &mut QueueState, id: JobId) -> Result<()> {
        let job = state.job(id)?;
        let resumed = match job.state {
            JobState::Paused if job.is_active => {
                job.control.resume();
                JobState::Running
            }
            JobState::Paused => {
                state.scheduler.set_held(id, false);
                JobState::Waiting
            }
            JobState::Cancelled | JobState::Failed => {
                state
                    .stop
                    .map_or(Ok(()), |_| Err(anyhow::anyhow!("The queue is stopping")))?;
                state.requeue(id);
                for cleanup in state.cleanups.iter_mut().filter(|cleanup| cleanup.id == id) {
                    cleanup.is_removal = false;
                }
                self.store_order(state);
                self.find_drives(id);
                JobState::Waiting
            }
            JobState::Finished => anyhow::bail!("Job {id} has finished"),
            unchanged @ (JobState::Waiting | JobState::Running) => unchanged,
        };
        state.job(id)?.state = resumed;
        self.write_journal(move |journal| journal.set_state(id, resumed));
        Ok(())
    }

    /// Store the order of the jobs.
    fn store_order(&self, state: &QueueState) {
        let order: Vec<JobId> = state.jobs.iter().map(|job| job.id).collect();
        self.write_journal(move |journal| journal.set_order(&order));
    }

    /// Change the journal in the background. Calls are carried out in their order.
    fn write_journal(&self, change: impl FnOnce(&Journal) -> Result<()> + Send + 'static) {
        if let Some(writer) = &self.journal {
            // Losing a change only means that a later start shows an older state.
            // The files of a job are recorded by its workers, which report their errors.
            writer.send(move |journal| drop(change(journal)));
        }
    }

    /// Tell everyone who waits that something changed.
    fn notify(&self, state: &mut QueueState) {
        state.revision += 1;
        self.changed.notify_all();
    }

    /// Lock the state. A panic in another thread does not make it unusable.
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stop a job for good.
    fn cancel(this: &Arc<Self>, state: &mut QueueState, id: JobId) -> Result<()> {
        let job = state.job(id)?;
        anyhow::ensure!(!job.state.is_final(), "Job {id} has ended");
        if job.is_active {
            // The job ends when its thread is done with it.
            job.is_cancelled = true;
            job.control.cancel();
            return Ok(());
        }
        job.state = JobState::Cancelled;
        state.scheduler.remove(id);
        this.write_journal(move |journal| journal.set_state(id, JobState::Cancelled));
        Self::clean_up(this, state, id);
        Ok(())
    }

    /// Start every job that may start, and tell everyone who waits that something changed.
    fn start_ready(this: &Arc<Self>, state: &mut QueueState) {
        if state.stop.is_none() {
            for id in state.scheduler.start_ready() {
                let Some(run) = state.start(id) else {
                    continue;
                };
                this.write_journal(move |journal| journal.set_state(id, JobState::Running));
                let shared = Arc::clone(this);
                thread::spawn(move || Self::run(&shared, run));
            }
        }
        this.notify(state);
    }

    /// Run a job until it ends or stops, and start the jobs that waited for it.
    fn run(this: &Arc<Self>, mut run: JobRun) {
        this.wait_for_cleanups(&run);
        // A cleanup that ended while the run waited may have noted files that the last run moved.
        if let Ok(job) = this.lock().job(run.id) {
            run.earlier.clone_from(&job.earlier);
        }
        let cleanup = clean_up_after_crash(&run.interrupted, &this.locks.usage_check());
        this.note_moved(run.id, run.job.operation, &run.files, &mut run.earlier, &cleanup.moved);
        let run = &run;
        let job = Self::settle_names(this, run);
        let settings = this
            .settings()
            .config
            .run_settings(run.drives.run_settings(&run.job.options));
        let recorder = this.journal.as_ref().map(|writer| writer.journal.recorder(run.id));
        let observer = RunObserver { shared: this, run };
        let summary = catch_unwind(AssertUnwindSafe(|| {
            run_job(
                &job,
                JobEnvironment {
                    control: &run.control,
                    progress: &run.progress,
                    observer: &observer,
                    resolver: &observer,
                    backend: this.backend.as_ref(),
                    locks: &this.locks,
                    recorder: recorder.as_ref().map(|recorder| recorder as &dyn FileRecorder),
                    settings: &settings,
                    earlier: run.earlier.as_deref(),
                },
            )
        }))
        .unwrap_or_else(|_| JobSummary {
            state: JobState::Failed,
            problems: Vec::new(),
            files_left: 0,
            error: Some("The transfer ended because of a bug".to_string()),
        });
        let message = describe_kept(&cleanup.kept)
            .or(summary.error)
            .or_else(|| recorder.and_then(|recorder| recorder.take_error()))
            .map(JobMessage::error);

        let mut state = this.lock();
        state.running -= 1;
        state.scheduler.remove(run.id);
        if let Ok(job) = state.job(run.id) {
            job.end(summary.state);
            job.message = message.or_else(|| job.message.take());
            let (id, end) = (run.id, job.state);
            this.write_journal(move |journal| journal.set_state(id, end));
        }
        Self::start_ready(this, &mut state);
    }

    /// Choose the names of sources that are copied into their own directory, and store them.
    ///
    /// A run that continues the job finds the same names then, instead of choosing others.
    fn settle_names(this: &Arc<Self>, run: &JobRun) -> Arc<TransferJob> {
        let Some(named) = run.job.with_free_names() else {
            return Arc::clone(&run.job);
        };
        let (job, stored) = {
            let mut state = this.lock();
            let Ok(queued) = state.job(run.id) else {
                return Arc::new(named);
            };
            let job = queued.take_names(&named);
            let (sender, stored) = channel();
            let (id, changed) = (run.id, Arc::clone(&job));
            this.write_journal(move |journal| {
                let _ = sender.send(journal.set_job(id, &changed));
                Ok(())
            });
            (job, stored)
        };
        // The names have to be stored before the first file gets one. Without a journal there is no answer.
        if let Ok(Err(error)) = stored.recv() {
            let text = format!("The transfer could not be stored: {error:#}");
            RunObserver { shared: this, run }.show(JobMessage::error(text));
        }
        job
    }
}

impl QueueState {
    /// Find a job.
    fn job(&mut self, id: JobId) -> Result<&mut QueuedJob> {
        self.jobs
            .iter_mut()
            .find(|job| job.id == id)
            .with_context(|| format!("There is no job {id}"))
    }

    /// Prepare the run of a job that the scheduler started.
    fn start(&mut self, id: JobId) -> Option<JobRun> {
        let run = self.job(id).ok()?.start();
        self.running += 1;
        Some(run)
    }

    /// Put a job that ended back into the queue, at its end.
    fn requeue(&mut self, id: JobId) {
        if let Some(place) = self.jobs.iter().position(|job| job.id == id) {
            let mut job = self.jobs.remove(place);
            job.is_cancelled = false;
            job.message = None;
            job.drives = None;
            self.jobs.push(job);
            self.scheduler.add(id, None);
        }
    }

    /// Put the jobs into the order of the scheduler. The jobs that ended keep their places.
    fn follow_scheduler(&mut self) {
        let order = self.scheduler.order();
        let places: Vec<usize> = (0..self.jobs.len())
            .filter(|place| self.jobs.get(*place).is_some_and(|job| order.contains(&job.id)))
            .collect();
        let ranks: HashMap<JobId, usize> = order.into_iter().zip(places).collect();
        let mut ordered: Vec<(usize, QueuedJob)> = std::mem::take(&mut self.jobs)
            .into_iter()
            .enumerate()
            .map(|(place, job)| (ranks.get(&job.id).copied().unwrap_or(place), job))
            .collect();
        ordered.sort_by_key(|(place, _)| *place);
        self.jobs = ordered.into_iter().map(|(_, job)| job).collect();
    }
}

impl QueuedJob {
    /// A job that waits for its first run.
    fn new(id: JobId, job: Arc<TransferJob>) -> Self {
        Self {
            id,
            state: JobState::Waiting,
            is_active: false,
            is_cancelled: false,
            drives: None,
            control: Arc::new(JobControl::new(job.options)),
            progress: Arc::default(),
            files: Arc::default(),
            earlier: None,
            interrupted: Vec::new(),
            conflict: None,
            answer: None,
            message: None,
            job,
        }
    }

    /// The job as others see it.
    fn status(&self, wait: Option<WaitReason>) -> JobStatus {
        JobStatus {
            id: self.id,
            operation: self.job.operation,
            source: self.job.sources.first().map_or_default(|source| source.path.clone()),
            source_count: self.job.sources.len(),
            target: self.job.target.clone(),
            options: self.job.options,
            state: self.state,
            progress: self.progress.snapshot(),
            wait: wait.filter(|_| self.state == JobState::Waiting),
            conflict: self.conflict.clone().filter(|_| self.answer.is_none()),
            message: self.message.clone(),
        }
    }

    /// Begin a run.
    fn start(&mut self) -> JobRun {
        self.state = JobState::Running;
        self.is_active = true;
        self.control = Arc::new(JobControl::new(self.job.options));
        self.progress = Arc::default();
        self.files.begin_run();
        JobRun {
            id: self.id,
            job: Arc::clone(&self.job),
            drives: self.drives.clone().unwrap_or_default(),
            control: Arc::clone(&self.control),
            progress: Arc::clone(&self.progress),
            files: Arc::clone(&self.files),
            earlier: self.earlier.clone(),
            interrupted: std::mem::take(&mut self.interrupted),
        }
    }

    /// Take the names that a run chose for its files, and return the job with them.
    ///
    /// Everything else stays as it is now, since the job can change while the run chooses.
    fn take_names(&mut self, named: &TransferJob) -> Arc<TransferJob> {
        Arc::make_mut(&mut self.job).sources.clone_from(&named.sources);
        Arc::clone(&self.job)
    }

    /// Note how a run ended, and what the next one can leave out.
    fn end(&mut self, state: JobState) {
        self.state = match state {
            JobState::Finished | JobState::Failed => state,
            _ if self.is_cancelled => JobState::Cancelled,
            // The queue stops, and the job continues in the next process.
            _ if self.state == JobState::Paused => JobState::Paused,
            _ => JobState::Waiting,
        };
        self.is_active = false;
        self.conflict = None;
        self.answer = None;
        self.earlier = Some(Arc::new(completed_sources(&self.files.results())));
    }
}

impl From<JournaledJob> for QueuedJob {
    fn from(stored: JournaledJob) -> Self {
        // A job that never started needs no look at the targets that may already be complete.
        let was_started =
            stored.state != JobState::Waiting || !stored.finished.is_empty() || !stored.interrupted.is_empty();
        Self {
            state: match stored.state {
                JobState::Running => JobState::Waiting,
                state => state,
            },
            earlier: was_started.then(|| Arc::new(stored.completed_sources())),
            progress: Arc::new(JobProgress::from_results(
                &stored.finished,
                stored.state == JobState::Finished,
            )),
            files: Arc::new(JobFiles::from_results(stored.finished)),
            interrupted: stored.interrupted,
            ..Self::new(stored.id, Arc::new(stored.job))
        }
    }
}

/// The sources that a further run leaves out.
fn completed_sources(results: &[FileResult]) -> HashSet<PathBuf> {
    results
        .iter()
        .filter(|result| !is_failure(&result.outcome))
        .map(|result| result.source.clone())
        .collect()
}

/// Whether a file was not transferred.
const fn is_problem(result: &FileResult) -> bool {
    matches!(result.outcome, FileOutcome::Failed(_) | FileOutcome::Skipped(_))
}

#[cfg(test)]
mod test_job_queue {
    use std::fs;
    use std::num::NonZeroUsize;
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Instant;

    use cli_tools_common::test_support::TempTree;
    use cli_tools_common::{PathChange, physical_drive};
    use cli_tools_db::locks::{AcquireOutcome, ActiveLockStore};

    use super::*;
    use crate::drives::DriveType;
    use crate::job::JobSource;
    use crate::journal::CrashCleanup;
    use crate::options::ConflictPolicy;
    use crate::test_support::{Gate, HookedBackend, WakeLog};

    const WAIT: Duration = Duration::from_secs(20);

    /// A queue on temporary files that runs one job at a time.
    struct Setup {
        tree: TempTree,
        queue: JobQueue,
        gate: Arc<Gate>,
        changes: mpsc::Receiver<Vec<PathChange>>,
    }

    impl Setup {
        /// Create a queue whose copies wait for the gate.
        fn new() -> Self {
            Self::on(Self::sources())
        }

        /// Three folders with three files each.
        fn sources() -> TempTree {
            let tree = TempTree::new();
            for job in ["a", "b", "c"] {
                for file in ["1", "2", "3"] {
                    tree.file_with(&format!("{job}/{file}.txt"), format!("{job}{file}"));
                }
            }
            tree
        }

        /// Create a queue on the files and the journal of an earlier one.
        fn on(tree: TempTree) -> Self {
            Self::holding(tree, |_| true)
        }

        /// Create a queue in which the copies of some sources wait for the gate.
        fn holding(tree: TempTree, is_held: impl Fn(&Path) -> bool + Send + Sync + 'static) -> Self {
            let gate = Arc::new(Gate::default());
            let hook_gate = Arc::clone(&gate);
            let (sender, changes) = mpsc::channel();
            // The drive of the tests allows several jobs, so only the limit of the queue holds one back.
            let drives = physical_drive(tree.path()).unwrap().names;
            let queue = JobQueue::new(QueueSetup {
                config: FilemoveConfig {
                    drives: drives.into_iter().map(|name| (name, DriveType::Nvme)).collect(),
                    max_jobs: NonZeroUsize::new(1),
                    threads: NonZeroUsize::new(1),
                    ..FilemoveConfig::default()
                },
                backend: Arc::new(HookedBackend::new(move |source| {
                    if is_held(source) {
                        hook_gate.pass();
                    }
                    Ok(())
                })),
                // Locks and the journal are in one database, as in the real queue.
                locks: JobLocks::new(Some(
                    ActiveLockStore::open_at(tree.join("journal.redb"), "test").unwrap(),
                )),
                journal: Some(Journal::open_at(&tree.join("journal.redb")).unwrap()),
                index: IndexSync::new(Duration::ZERO, move |batch| {
                    let _ = sender.send(batch.to_vec());
                }),
            })
            .unwrap();
            Self {
                tree,
                queue,
                gate,
                changes,
            }
        }

        /// End the queue as a process does, and start the next one on the same files.
        fn restart(self) -> Self {
            assert!(self.queue.wait_until_idle(WAIT));
            self.queue.close();
            let Self { tree, queue, .. } = self;
            // The journal can be opened again once the threads of the old queue let go of it.
            let shared = Arc::downgrade(&queue.shared);
            drop(queue);
            let start = Instant::now();
            while shared.strong_count() > 0 && start.elapsed() < WAIT {
                thread::sleep(Duration::from_millis(1));
            }
            Self::on(tree)
        }

        fn job(&self, source: &str) -> TransferJob {
            let options = TransferOptions {
                threads: NonZeroUsize::new(1),
                ..TransferOptions::default()
            };
            TransferJob::new(
                Operation::Copy,
                [self.tree.join(source)],
                &self.tree.join("to"),
                options,
            )
            .unwrap()
        }

        fn submit(&self, source: &str) -> JobId {
            self.queue.submit(self.job(source)).unwrap()
        }

        fn status(&self, id: JobId) -> JobStatus {
            self.queue.jobs().into_iter().find(|job| job.id == id).unwrap()
        }

        /// Wait until the queue looks as expected.
        fn wait_for(&self, what: &str, is_expected: impl Fn(&[JobStatus]) -> bool) {
            let start = Instant::now();
            let mut revision = 0;
            loop {
                let jobs = self.queue.jobs();
                if is_expected(&jobs) {
                    return;
                }
                assert!(start.elapsed() < WAIT, "not {what}: {jobs:#?}");
                revision = self.queue.wait_for_change(revision, Duration::from_millis(20));
            }
        }

        fn wait_for_state(&self, id: JobId, state: JobState) {
            self.wait_for(&format!("{state:?}"), |jobs| {
                jobs.iter().any(|job| job.id == id && job.state == state)
            });
        }

        /// Wait until a job copies its first file, which waits for the gate.
        fn wait_for_copy(&self, id: JobId) {
            let start = Instant::now();
            while self.queue.file_count(id).unwrap() == 0 {
                assert!(start.elapsed() < WAIT, "no file started");
                thread::sleep(Duration::from_millis(1));
            }
        }

        /// The files below the target.
        fn copied(&self) -> Vec<String> {
            self.tree
                .files()
                .into_iter()
                .filter(|file| file.starts_with("to/"))
                .collect()
        }
    }

    fn ids(jobs: &[JobStatus]) -> Vec<u64> {
        jobs.iter().map(|job| job.id.0).collect()
    }

    #[test]
    fn a_problem_that_stops_no_file_is_a_warning() {
        let tree = TempTree::new();
        let source = tree.file_with("from/one.txt", "one");
        let backend = HookedBackend::new(|_| Ok(())).with_wake_log(WakeLog::refusing());
        let queue = JobQueue::new(QueueSetup {
            config: FilemoveConfig::default(),
            backend: Arc::new(backend),
            locks: JobLocks::new(None),
            journal: None,
            index: IndexSync::new(Duration::ZERO, |_| {}),
        })
        .unwrap();
        let job = TransferJob::new(Operation::Copy, [source], &tree.join("to"), TransferOptions::default());
        queue.submit(job.unwrap()).unwrap();
        let start = Instant::now();
        while !queue.jobs()[0].state.is_final() {
            assert!(start.elapsed() < WAIT, "the job did not end");
            thread::sleep(Duration::from_millis(1));
        }
        let job = queue.jobs().remove(0);
        assert_eq!((job.state, job.progress.files_failed), (JobState::Finished, 0));
        let message = job.message.unwrap();
        assert_eq!(message.kind, JobMessageKind::Warning);
        assert!(message.text.contains("go to sleep"), "{}", message.text);
    }

    #[test]
    fn jobs_run_after_each_other_and_report_what_they_did() {
        let setup = Setup::new();
        let first = setup.submit("a");
        // The second job would start first if its drives were found sooner.
        setup.wait_for_copy(first);
        let second = setup.submit("b");
        setup.wait_for("waiting for the first job", |jobs| {
            jobs[0].state == JobState::Running && jobs[1].wait == Some(WaitReason::JobLimit)
        });
        assert!(setup.queue.is_busy());
        setup.gate.open();
        setup.wait_for_state(second, JobState::Finished);

        let status = setup.status(first);
        assert_eq!(status.state, JobState::Finished);
        assert_eq!((status.progress.files_done, status.progress.files_verified), (3, 3));
        assert_eq!((status.source, status.source_count), (setup.tree.join("a"), 1));
        assert_eq!(setup.copied().len(), 6);
        let files = setup.queue.files(first, 1..9).unwrap();
        assert_eq!(files.len(), 2);
        assert!(
            files
                .iter()
                .all(|file| file.state == JobFileState::Done(FileOutcome::Copied { verified: true }))
        );
        assert!(setup.queue.files_revision(first).unwrap() >= 6);

        assert!(setup.queue.wait_until_idle(WAIT));
        setup.queue.close();
        let changes: Vec<PathChange> = setup.changes.iter().flatten().collect();
        assert_eq!(changes.iter().filter(|change| !change.is_directory()).count(), 6);
    }

    #[test]
    fn a_job_with_many_files_leaves_the_database_to_others() {
        let setup = Setup::new();
        setup.gate.open();
        for number in 0..500 {
            setup.tree.file(&format!("many/{number}.txt"));
        }
        let mut job = setup.job("many");
        job.options.threads = NonZeroUsize::new(4);
        let first = setup.queue.submit(job).unwrap();
        let second = setup.submit("a");
        setup.wait_for_state(first, JobState::Finished);
        setup.wait_for_state(second, JobState::Finished);
    }

    #[test]
    fn a_job_that_is_not_valid_is_refused() {
        let setup = Setup::new();
        let mut job = setup.job("a");
        job.sources[0].relative_target = PathBuf::from("../outside");
        setup.queue.submit(job).unwrap_err();
        assert_eq!(setup.queue.jobs(), []);
        let unknown = setup.queue.command(JobId(7), JobCommand::Pause).unwrap_err();
        assert_eq!(unknown.to_string(), "There is no job 7");
    }

    #[test]
    fn a_running_job_is_paused_and_continued() {
        let setup = Setup::new();
        let id = setup.submit("a");
        setup.wait_for_copy(id);
        setup.queue.command(id, JobCommand::Pause).unwrap();
        assert_eq!(setup.status(id).state, JobState::Paused);
        setup.gate.open();
        assert!(!setup.queue.wait_until_idle(Duration::from_millis(50)));
        assert!(!setup.tree.exists("to/a/1.txt"));
        setup.queue.command(id, JobCommand::Resume).unwrap();
        setup.wait_for_state(id, JobState::Finished);
        assert_eq!(setup.copied().len(), 3);
        setup.queue.command(id, JobCommand::Pause).unwrap_err();
        setup.queue.command(id, JobCommand::Resume).unwrap_err();
    }

    #[test]
    fn a_file_is_left_out_of_a_waiting_job() {
        let setup = Setup::new();
        let first = setup.submit("a");
        setup.wait_for_copy(first);
        let second = setup.submit("b");
        let left_out = setup.tree.join("b/2.txt");
        let planned = |id| -> Vec<PathBuf> {
            let files = setup.queue.planned_files(id).unwrap();
            files.into_iter().map(|file| file.source).collect()
        };
        assert_eq!(planned(second).len(), 3);
        setup
            .queue
            .command(second, JobCommand::Exclude(left_out.clone()))
            .unwrap();
        assert_eq!(
            planned(second),
            [setup.tree.join("b/1.txt"), setup.tree.join("b/3.txt")]
        );
        setup.queue.command(first, JobCommand::Exclude(left_out)).unwrap_err();
        setup.gate.open();
        setup.wait_for_state(second, JobState::Finished);
        assert!(!setup.tree.exists("to/b/2.txt"));
        assert_eq!(setup.queue.file_count(second).unwrap(), 2);
        assert_eq!(setup.queue.problem_files(second).unwrap(), []);
    }

    #[test]
    fn a_changed_job_limit_applies_to_waiting_jobs() {
        let setup = Setup::new();
        let first = setup.submit("a");
        setup.wait_for_copy(first);
        let second = setup.submit("b");
        setup.wait_for("waiting for the limit", |jobs| {
            jobs[1].wait == Some(WaitReason::JobLimit)
        });
        let config = FilemoveConfig {
            max_jobs: NonZeroUsize::new(2),
            ..setup.queue.config().as_ref().clone()
        };
        setup.queue.set_config(config.clone());
        assert_eq!(*setup.queue.config(), config);
        // It starts, unless both jobs need a drive that allows only one of them.
        setup.wait_for("free to start", |jobs| {
            !matches!(jobs[1].wait, Some(WaitReason::JobLimit | WaitReason::Drives))
        });
        setup.gate.open();
        setup.wait_for_state(first, JobState::Finished);
        setup.wait_for_state(second, JobState::Finished);
    }

    #[test]
    fn files_in_flight_are_counted() {
        let setup = Setup::new();
        assert_eq!(setup.queue.in_flight(), FilesInFlight::default());
        let id = setup.submit("a");
        setup.wait_for_copy(id);
        // Every file of the fixture has two bytes, and one thread copies them.
        assert_eq!(setup.queue.in_flight(), FilesInFlight { files: 1, bytes: 2 });
        setup.gate.open();
        setup.wait_for_state(id, JobState::Finished);
        assert!(setup.queue.wait_until_idle(WAIT));
        assert_eq!(setup.queue.in_flight(), FilesInFlight::default());
    }

    #[test]
    fn a_waiting_job_is_held_and_started() {
        let setup = Setup::new();
        let first = setup.submit("a");
        setup.wait_for_copy(first);
        let second = setup.submit("b");
        setup.queue.command(second, JobCommand::Pause).unwrap();
        assert_eq!(setup.status(second).state, JobState::Paused);
        assert_eq!(setup.status(second).wait, None);
        setup.queue.command(second, JobCommand::Start).unwrap();
        setup.wait_for_state(second, JobState::Running);
        setup.queue.command(second, JobCommand::Start).unwrap_err();
        setup.gate.open();
        setup.wait_for_state(second, JobState::Finished);
    }

    #[test]
    fn a_cancelled_job_leaves_nothing_behind_and_can_be_continued() {
        let setup = Setup::new();
        let first = setup.submit("a");
        setup.wait_for_copy(first);
        let second = setup.submit("b");
        setup.queue.command(second, JobCommand::Cancel).unwrap();
        assert_eq!(setup.status(second).state, JobState::Cancelled);
        setup.queue.command(first, JobCommand::Cancel).unwrap();
        setup.gate.open();
        setup.wait_for_state(first, JobState::Cancelled);
        assert_eq!(setup.copied(), Vec::<String>::new());
        setup.queue.command(first, JobCommand::Cancel).unwrap_err();

        setup.queue.command(first, JobCommand::Resume).unwrap();
        assert_eq!(ids(&setup.queue.jobs()), [2, 1]);
        setup.wait_for_state(first, JobState::Finished);
        assert_eq!(setup.copied().len(), 3);
        assert_eq!(setup.queue.file_count(first).unwrap(), 3);

        setup.queue.command(second, JobCommand::Remove).unwrap();
        assert_eq!(ids(&setup.queue.jobs()), [1]);
    }

    #[test]
    fn waiting_jobs_are_reordered_and_the_order_is_kept() {
        let setup = Setup::new();
        let first = setup.submit("a");
        setup.wait_for_copy(first);
        setup.submit("b");
        let third = setup.submit("c");
        setup.queue.command(third, JobCommand::Reorder(QueueMove::Top)).unwrap();
        assert_eq!(ids(&setup.queue.jobs()), [1, 3, 2]);
        setup.queue.command(first, JobCommand::Remove).unwrap_err();

        setup.queue.stop(StopMode::Cancel);
        setup.gate.open();
        let setup = setup.restart();
        assert_eq!(ids(&setup.queue.jobs()), [1, 3, 2]);
    }

    #[test]
    fn a_drained_queue_continues_in_the_next_process() {
        let setup = Setup::new();
        let first = setup.submit("a");
        setup.wait_for_copy(first);
        let second = setup.submit("b");
        setup.queue.stop(StopMode::Drain);
        setup.queue.submit(setup.job("c")).unwrap_err();
        setup.gate.open();
        assert!(setup.queue.wait_until_idle(WAIT));
        // The file in flight was finished, and no other one was started.
        assert_eq!(setup.copied(), ["to/a/1.txt"]);
        assert_eq!(setup.status(first).state, JobState::Waiting);

        let setup = setup.restart();
        setup.gate.open();
        // The second job may come first here, since it does not wait while the drives of the first are found.
        setup.wait_for_state(first, JobState::Finished);
        setup.wait_for_state(second, JobState::Finished);
        assert_eq!(setup.copied().len(), 6);
        assert_eq!(setup.queue.file_count(first).unwrap(), 3);

        let setup = setup.restart();
        assert_eq!(setup.queue.jobs(), []);
        assert_eq!(setup.submit("c"), JobId(3));
        setup.queue.stop(StopMode::Cancel);
        setup.gate.open();
    }

    #[test]
    fn a_move_of_several_folders_continues_without_failures() {
        for is_restarted in [true, false] {
            let setup = Setup::holding(Setup::sources(), |source| source.ends_with("b/1.txt"));
            let job = TransferJob {
                operation: Operation::Move,
                ..setup.job("a")
            };
            let job = TransferJob {
                sources: ["a", "b"]
                    .into_iter()
                    .filter_map(|source| JobSource::new(setup.tree.join(source)))
                    .collect(),
                ..job
            };
            let id = setup.queue.submit(job).unwrap();
            setup.wait_for("at the second folder", |jobs| jobs[0].progress.files_done == 3);

            let setup = if is_restarted {
                setup.queue.stop(StopMode::Drain);
                setup.gate.open();
                setup.restart()
            } else {
                setup.queue.command(id, JobCommand::Cancel).unwrap();
                setup.gate.open();
                setup.wait_for_state(id, JobState::Cancelled);
                setup.queue.command(id, JobCommand::Resume).unwrap();
                setup
            };
            setup.gate.open();
            setup.wait_for_state(id, JobState::Finished);

            assert_eq!(setup.queue.problem_files(id).unwrap(), [], "{is_restarted}");
            assert_eq!(setup.copied().len(), 6, "{is_restarted}");
            assert!(!setup.tree.exists("a") && !setup.tree.exists("b"), "{is_restarted}");
        }
    }

    #[test]
    fn a_folder_copied_beside_itself_keeps_its_new_name_after_a_restart() {
        let setup = Setup::new();
        let mut job = setup.job("a");
        job.target = setup.tree.path().to_path_buf();
        let id = setup.queue.submit(job).unwrap();
        setup.wait_for_copy(id);
        setup.queue.stop(StopMode::Drain);
        setup.gate.open();

        let setup = setup.restart();
        setup.gate.open();
        setup.wait_for_state(id, JobState::Finished);

        let copies: Vec<String> = setup
            .tree
            .files()
            .into_iter()
            .filter(|file| file.starts_with("a ("))
            .collect();
        assert_eq!(copies, ["a (2)/1.txt", "a (2)/2.txt", "a (2)/3.txt"]);
    }

    #[test]
    fn a_chosen_name_keeps_options_that_changed_meanwhile() {
        let tree = Setup::sources();
        let source = tree.join("a/1.txt");
        let options = TransferOptions::default();
        let job = TransferJob::new(Operation::Copy, [source], &tree.join("a"), options).unwrap();
        let mut queued = QueuedJob::new(JobId(1), Arc::new(job));
        let run = queued.start();
        let changed = TransferOptions {
            unattended: !options.unattended,
            ..options
        };
        Arc::make_mut(&mut queued.job).options = changed;

        let job = queued.take_names(&run.job.with_free_names().unwrap());

        assert_eq!(job.sources[0].relative_target, Path::new("1 (2).txt"));
        assert_eq!(job.options, changed);
        assert_eq!(queued.job, job);
    }

    #[test]
    fn the_name_of_a_copy_beside_its_source_is_stored() {
        let setup = Setup::new();
        let mut job = setup.job("a/1.txt");
        job.target = setup.tree.join("a");
        let id = setup.queue.submit(job).unwrap();
        // The copy waits for the gate, so its name is stored before the file is written.
        setup.wait_for_copy(id);
        let journaled = || {
            let writer = setup.queue.shared.journal.as_ref().unwrap();
            writer.journal.load().unwrap().remove(0).job
        };
        assert_eq!(journaled().sources[0].relative_target, Path::new("1 (2).txt"));

        setup.gate.open();
        setup.wait_for_state(id, JobState::Finished);
        assert!(setup.tree.exists("a/1 (2).txt"));
        assert_eq!(journaled().sources[0].relative_target, Path::new("1 (2).txt"));
    }

    /// A queue whose only job was in this state when its process crashed.
    ///
    /// It was moving `a/2.txt`, whose source was waiting for its removal, and copying `a/3.txt`.
    /// With `is_lost` it was also copying a file whose source is gone now.
    fn crashed(state: JobState, is_lost: bool) -> (Setup, JobId) {
        let setup = Setup::new();
        let id = setup.submit("a");
        setup.wait_for_copy(id);
        // A paused job does not start again by itself.
        setup.queue.command(id, JobCommand::Pause).unwrap();
        setup.queue.stop(StopMode::Cancel);
        setup.gate.open();
        assert!(setup.queue.wait_until_idle(WAIT));
        setup.queue.close();

        let tree = &setup.tree;
        let mut names = vec!["a/2.txt", "a/3.txt"];
        fs::create_dir(tree.join("a/.2.txt.dispose-tmp")).unwrap();
        fs::rename(tree.join("a/2.txt"), tree.join("a/.2.txt.dispose-tmp/2.txt")).unwrap();
        tree.file("to/a/3.txt.copy-tmp");
        if is_lost {
            tree.file("to/a/lost.txt.copy-tmp");
            names.push("a/lost.txt");
        }
        let files: Vec<PlannedFile> = names
            .into_iter()
            .map(|name| PlannedFile {
                source: tree.join(name),
                target: tree.join("to").join(name),
                size: 1,
                modified: None,
                can_rename: false,
                duplicate: false,
            })
            .collect();
        let journal = Journal::open_at(&tree.join("journal.redb")).unwrap();
        journal.recorder(id).starting(&files.iter().collect::<Vec<_>>());
        journal.set_state(id, state).unwrap();
        drop(journal);
        let setup = setup.restart();
        setup.gate.open();
        (setup, id)
    }

    /// Wait until the leftovers of [`crashed`] are gone and the source is back.
    fn wait_for_cleanup(setup: &Setup) {
        setup.wait_for("cleaned up", |_| {
            setup.tree.exists("a/2.txt")
                && !setup.tree.exists("a/.2.txt.dispose-tmp")
                && !setup.tree.exists("to/a/3.txt.copy-tmp")
        });
    }

    #[test]
    fn stopping_a_crashed_job_cleans_up() {
        let (setup, id) = crashed(JobState::Paused, true);
        assert!(setup.tree.exists("to/a/3.txt.copy-tmp"));
        setup.queue.command(id, JobCommand::Cancel).unwrap();
        wait_for_cleanup(&setup);
        setup.wait_for("naming the kept copy", |jobs| {
            jobs[0].message.as_ref().is_some_and(|message| {
                message.kind == JobMessageKind::Error && message.text.contains("lost.txt.copy-tmp")
            })
        });
        assert!(setup.tree.exists("to/a/lost.txt.copy-tmp"));
        assert_eq!(setup.status(id).state, JobState::Cancelled);

        setup.queue.command(id, JobCommand::Remove).unwrap();
        assert_eq!(setup.queue.jobs(), []);
        assert_eq!(setup.restart().queue.jobs(), []);
    }

    #[test]
    fn a_crashed_job_is_cleaned_up_before_it_is_removed() {
        for is_lost in [false, true] {
            let (setup, id) = crashed(JobState::Failed, is_lost);
            assert!(setup.tree.exists("to/a/3.txt.copy-tmp"));
            setup.queue.command(id, JobCommand::Remove).unwrap();
            wait_for_cleanup(&setup);
            if is_lost {
                // The job stays once more, since nothing else can name the copy.
                setup.wait_for("naming the kept copy", |jobs| {
                    jobs.first().is_some_and(|job| job.message.is_some())
                });
                setup.queue.command(id, JobCommand::Remove).unwrap();
            }
            setup.wait_for("removed", <[_]>::is_empty);
            assert_eq!(setup.restart().queue.jobs(), []);
        }
    }

    #[test]
    fn a_crashed_job_leaves_a_copy_that_is_locked() {
        let (setup, id) = crashed(JobState::Paused, false);
        let other = ActiveLockStore::open_at(setup.tree.join("journal.redb"), "other").unwrap();
        let target = setup.tree.join("to/a/3.txt");
        let AcquireOutcome::Acquired(_guard) = other.try_acquire(&[target], "copy").unwrap() else {
            unreachable!("nothing else holds the file");
        };

        setup.queue.command(id, JobCommand::Resume).unwrap();
        setup.wait_for_state(id, JobState::Finished);

        assert!(setup.tree.exists("to/a/3.txt.copy-tmp"));
        let problems = setup.queue.problem_files(id).unwrap();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].source, setup.tree.join("a/3.txt"));
        assert!(setup.tree.exists("a/3.txt"));
    }

    #[test]
    fn a_job_that_was_stopped_before_its_cleanup_is_cleaned_up_by_the_next_process() {
        let (setup, id) = crashed(JobState::Cancelled, false);
        wait_for_cleanup(&setup);
        assert_eq!(setup.status(id).state, JobState::Cancelled);
    }

    #[test]
    fn a_crashed_job_can_be_stopped_and_continued_at_once() {
        for is_removed in [false, true] {
            let (setup, id) = crashed(JobState::Paused, false);
            setup.queue.command(id, JobCommand::Cancel).unwrap();
            if is_removed {
                // Continuing takes the removal back, unless the cleanup was faster.
                setup.queue.command(id, JobCommand::Remove).unwrap();
            }
            if setup.queue.command(id, JobCommand::Resume).is_err() {
                assert!(is_removed);
                continue;
            }
            setup.wait_for_state(id, JobState::Finished);
            assert_eq!(setup.copied(), ["to/a/1.txt", "to/a/2.txt", "to/a/3.txt"]);
            assert_eq!(setup.queue.problem_files(id).unwrap(), []);
            wait_for_cleanup(&setup);
        }
    }

    #[test]
    fn jobs_on_the_drives_of_a_cleanup_wait_for_it() {
        let setup = Setup::new();
        setup.gate.open();
        // A cleanup of another job that does not end by itself.
        let other = JobId(99);
        let pending = PendingCleanup::new(other, [setup.tree.path()]);
        setup.queue.shared.lock().cleanups.push(pending);
        let id = setup.submit("a");
        setup.wait_for_state(id, JobState::Running);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(setup.queue.file_count(id).unwrap(), 0);

        setup.queue.shared.finish_cleanup(other, &CrashCleanup::default());
        setup.wait_for_state(id, JobState::Finished);
        assert_eq!(setup.copied().len(), 3);
    }

    #[test]
    fn jobs_on_other_drives_do_not_wait_for_a_cleanup() {
        let setup = Setup::new();
        setup.gate.open();
        let pending = PendingCleanup::new(JobId(99), [Path::new(r"\\missing-server\share\folder")]);
        setup.queue.shared.lock().cleanups.push(pending);
        let id = setup.submit("a");
        // Every path has the same root on other platforms.
        if cfg!(windows) {
            setup.wait_for_state(id, JobState::Finished);
        }
    }

    #[test]
    fn a_missing_source_is_still_shown_by_the_next_process() {
        let setup = Setup::new();
        setup.gate.open();
        let mut job = setup.job("a");
        job.sources.push(JobSource::new(setup.tree.join("gone")).unwrap());
        let id = setup.queue.submit(job).unwrap();
        setup.wait_for_state(id, JobState::Finished);
        let problems = setup.queue.problem_files(id).unwrap();
        assert_eq!(problems.len(), 1);

        let setup = setup.restart();
        assert_eq!(setup.queue.problem_files(id).unwrap(), problems);
    }

    /// Run a move whose process crashed while `started` was on its way, after `change` was made to the files.
    fn continue_move(sources: &[&str], started: &str, change: impl FnOnce(&TempTree)) -> (Setup, Vec<JobFile>) {
        continue_job(Operation::Move, sources, started, change)
    }

    /// Run a job whose process crashed while `started` was on its way, after `change` was made to the files.
    fn continue_job(
        operation: Operation,
        sources: &[&str],
        started: &str,
        change: impl FnOnce(&TempTree),
    ) -> (Setup, Vec<JobFile>) {
        let tree = Setup::sources();
        let target = tree.dir("to");
        let options = TransferOptions::default();
        let paths = sources.iter().map(|source| tree.join(source));
        let job = TransferJob::new(operation, paths, &target, options).unwrap();
        let id = JobId(1);
        let journal = Journal::open_at(&tree.join("journal.redb")).unwrap();
        journal.add(id, &job).unwrap();
        journal.recorder(id).starting(&[&PlannedFile {
            source: tree.join(started),
            target: target.join(Path::new(started).file_name().unwrap()),
            size: 2,
            modified: None,
            can_rename: true,
            duplicate: false,
        }]);
        journal.set_state(id, JobState::Running).unwrap();
        drop(journal);
        change(&tree);

        let setup = Setup::on(tree);
        setup.gate.open();
        setup.wait_for_state(id, JobState::Finished);
        let problems = setup.queue.problem_files(id).unwrap();
        (setup, problems)
    }

    #[test]
    fn a_file_that_was_moved_just_before_a_crash_is_done() {
        let (setup, problems) = continue_move(&["a/1.txt", "a/2.txt"], "a/1.txt", |tree| {
            fs::rename(tree.join("a/1.txt"), tree.join("to/1.txt")).unwrap();
        });
        assert_eq!(problems, []);
        assert_eq!(setup.copied(), ["to/1.txt", "to/2.txt"]);
        assert_eq!(setup.queue.file_count(JobId(1)).unwrap(), 2);
        assert_eq!(setup.restart().queue.jobs(), []);
    }

    #[test]
    fn a_folder_that_was_moved_just_before_a_crash_is_done() {
        let (setup, problems) = continue_move(&["a", "b"], "a", |tree| {
            fs::rename(tree.join("a"), tree.join("to/a")).unwrap();
        });
        assert_eq!(problems, []);
        assert_eq!(setup.copied().len(), 6);
    }

    #[test]
    fn a_source_that_is_missing_for_another_reason_is_a_failure() {
        // Nothing arrived at the target.
        let (_, problems) = continue_move(&["a/1.txt"], "a/1.txt", |tree| {
            fs::remove_file(tree.join("a/1.txt")).unwrap();
        });
        assert_eq!(problems.len(), 1);
        // The whole folder is away, as on a drive that is offline.
        let (_, problems) = continue_move(&["a/1.txt"], "a/1.txt", |tree| {
            tree.file_with("to/1.txt", "a1");
            fs::rename(tree.join("a"), tree.join("offline")).unwrap();
        });
        assert_eq!(problems.len(), 1);
    }

    #[test]
    fn a_source_that_left_during_a_copy_is_a_failure() {
        let (_, problems) = continue_job(Operation::Copy, &["a/1.txt"], "a/1.txt", |tree| {
            fs::rename(tree.join("a/1.txt"), tree.join("to/1.txt")).unwrap();
        });
        assert_eq!(problems.len(), 1);
    }

    #[test]
    fn a_moved_file_is_done_when_the_job_is_stopped_and_continued() {
        let setup = Setup::new();
        let (job, id) = (setup.job("a"), JobId(1));
        let job = TransferJob {
            operation: Operation::Move,
            sources: ["a/1.txt", "a/2.txt"]
                .into_iter()
                .filter_map(|source| JobSource::new(setup.tree.join(source)))
                .collect(),
            ..job
        };
        let journal = Journal::open_at(&setup.tree.join("journal.redb")).unwrap();
        journal.add(id, &job).unwrap();
        journal.recorder(id).starting(&[&PlannedFile {
            source: setup.tree.join("a/1.txt"),
            target: setup.tree.join("to/1.txt"),
            size: 2,
            modified: None,
            can_rename: true,
            duplicate: false,
        }]);
        journal.set_state(id, JobState::Paused).unwrap();
        drop(journal);
        setup.tree.dir("to");
        fs::rename(setup.tree.join("a/1.txt"), setup.tree.join("to/1.txt")).unwrap();

        let setup = setup.restart();
        setup.gate.open();
        setup.queue.command(id, JobCommand::Cancel).unwrap();
        setup.queue.command(id, JobCommand::Resume).unwrap();
        setup.wait_for_state(id, JobState::Finished);
        assert_eq!(setup.queue.problem_files(id).unwrap(), []);
        assert_eq!(setup.copied(), ["to/1.txt", "to/2.txt"]);
    }

    #[test]
    fn a_kept_copy_is_named_in_the_message() {
        let setup = Setup::new();
        let id = setup.submit("a");
        setup.wait_for_copy(id);
        // The process ends without another word, and its source is gone when the next one starts.
        let journal = Journal::open_at(&setup.tree.join("journal.redb")).unwrap();
        let source = setup.tree.join("lost/x.txt");
        let target = setup.tree.join("to/x.txt");
        setup.tree.file("to/x.txt.copy-tmp");
        journal.recorder(id).starting(&[&PlannedFile {
            source,
            target,
            size: 1,
            modified: None,
            can_rename: false,
            duplicate: false,
        }]);
        drop(journal);
        setup.queue.stop(StopMode::Drain);
        setup.gate.open();

        let setup = setup.restart();
        setup.gate.open();
        setup.wait_for_state(id, JobState::Finished);
        assert!(setup.tree.exists("to/x.txt.copy-tmp"));
        assert!(setup.status(id).message.unwrap().text.contains("x.txt.copy-tmp"));
    }

    #[test]
    fn a_paused_job_stays_paused_in_the_next_process() {
        let setup = Setup::new();
        let id = setup.submit("a");
        setup.wait_for_copy(id);
        setup.queue.command(id, JobCommand::Pause).unwrap();
        setup.queue.stop(StopMode::Cancel);
        setup.gate.open();
        assert!(setup.queue.wait_until_idle(WAIT));
        assert_eq!(setup.copied(), Vec::<String>::new());

        let setup = setup.restart();
        setup.gate.open();
        assert!(setup.queue.wait_until_idle(Duration::ZERO));
        assert_eq!(setup.status(id).state, JobState::Paused);
        setup.queue.command(id, JobCommand::Resume).unwrap();
        setup.wait_for_state(id, JobState::Finished);
    }

    #[test]
    fn a_question_waits_for_its_answer() {
        let setup = Setup::new();
        setup.tree.file_with("to/a/1.txt", "older contents");
        setup.tree.file_with("to/a/2.txt", "other contents");
        setup.gate.open();
        let id = setup.submit("a");
        setup.wait_for("asking", |jobs| jobs[0].conflict.is_some());
        let conflict = setup.status(id).conflict.unwrap();
        assert_eq!(conflict.source.path, setup.tree.join("a/1.txt"));
        let answer = |source: PathBuf, policy| {
            let answer = ConflictAnswer {
                policy,
                apply_to_all: false,
            };
            setup.queue.command(id, JobCommand::Answer(source, answer))
        };
        answer(setup.tree.join("a/2.txt"), ConflictPolicy::Skip).unwrap_err();
        answer(conflict.source.path, ConflictPolicy::Overwrite).unwrap();
        setup.wait_for("asking again", |jobs| {
            let conflict = jobs[0].conflict.as_ref();
            conflict.is_some_and(|conflict| conflict.source.path.ends_with("2.txt"))
        });
        // Nobody is asked in an unattended job.
        let options = TransferOptions {
            unattended: true,
            ..setup.status(id).options
        };
        setup.queue.command(id, JobCommand::SetOptions(options)).unwrap();
        setup.wait_for_state(id, JobState::Finished);
        assert_eq!(setup.status(id).options, options);
        assert_eq!(setup.status(id).progress.files_skipped, 1);
        assert_eq!(std::fs::read_to_string(setup.tree.join("to/a/1.txt")).unwrap(), "a1");
        assert_eq!(
            std::fs::read_to_string(setup.tree.join("to/a/2.txt")).unwrap(),
            "other contents"
        );
    }

    #[test]
    fn an_open_question_is_asked_again_in_the_next_process() {
        let setup = Setup::new();
        setup.tree.file_with("to/a/1.txt", "other contents");
        setup.gate.open();
        let id = setup.submit("a");
        setup.wait_for("asking", |jobs| jobs[0].conflict.is_some());
        setup.queue.stop(StopMode::Drain);
        assert!(setup.queue.wait_until_idle(WAIT));
        assert_eq!(setup.status(id).conflict, None);

        let setup = setup.restart();
        setup.wait_for("asking again", |jobs| jobs[0].conflict.is_some());
        setup.queue.stop(StopMode::Cancel);
        setup.gate.open();
    }

    #[test]
    fn failed_files_are_retried_as_a_new_job() {
        let setup = Setup::new();
        setup.gate.open();
        setup.tree.dir("to/a/2.txt");
        let id = setup.submit("a");
        setup.wait_for_state(id, JobState::Finished);
        assert_eq!(setup.status(id).progress.files_failed, 1);

        // A job with a problem is still shown in the next process.
        let setup = setup.restart();
        setup.gate.open();
        assert_eq!(setup.status(id).state, JobState::Finished);
        assert_eq!(setup.status(id).progress.files_failed, 1);
        assert_eq!(setup.queue.file_count(id).unwrap(), 3);

        std::fs::remove_dir(setup.tree.join("to/a/2.txt")).unwrap();
        let retry = setup.queue.retry_failed(id).unwrap();
        setup.wait_for_state(retry, JobState::Finished);
        assert_eq!(setup.copied().len(), 3);
        setup.queue.retry_failed(retry).unwrap_err();
    }
}

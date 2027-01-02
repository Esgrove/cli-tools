//! Running one job on worker threads.
//!
//! The calling thread plans the job and creates directories while the workers already transfer files.
//! Small files go to a pool, since opening and closing them takes most of their time.
//! Large files go one at a time through a thread of their own that keeps both drives busy,
//! and a second thread verifies one of them while the next is copied.
//! Files are taken in batches, so locking and journaling them costs one database write for many files.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Condvar, Mutex, PoisonError, RwLock};
use std::thread;
use std::time::Duration;

use cli_tools_common::available_disk_space;

use self::directories::WalkedDirectories;
use crate::conflict::{ConflictGate, ConflictResolver};
use crate::control::{JobControl, StayAwake, StopMode};
use crate::job::{FileOutcome, FileResult, JobState, Operation, TransferJob};
use crate::observer::{FileNumber, JobProgress, TransferEvent, TransferObserver};
use crate::planner::{PlanItem, PlannedFile, Planner};
use crate::retry::RetryPolicy;
use crate::transfer::{
    DEFAULT_LARGE_FILE_SIZE, FileProgress, JobLocks, LockedBatch, StagedFile, StartedFile, TransferBackend,
    TransferContext, TransferredFile, finish_file, start_file,
};

mod directories;

/// Default number of threads for small files.
pub const DEFAULT_THREADS: NonZeroUsize = NonZeroUsize::new(4).expect("not zero");

/// Most small files that one worker takes at once.
const MAX_BATCH_SIZE: usize = 64;

/// How the threads of a job share its drives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSettings {
    /// Number of threads for small files.
    pub threads: NonZeroUsize,
    /// Files of at least this size are copied one at a time with overlapping reads and writes.
    pub large_file_size: u64,
    /// Verify a large file while the next one is copied, which only helps a drive that does not have to seek.
    pub overlap_verification: bool,
    /// Do not transfer small files while a large one is copied, for drives that have to seek.
    pub separate_large_files: bool,
    /// How transient errors are repeated.
    pub retry: RetryPolicy,
}

/// Everything a job needs besides its description.
#[derive(Clone, Copy)]
pub struct JobEnvironment<'a> {
    /// Pause, stop, and the current options.
    pub control: &'a JobControl,
    /// Counters of the job.
    pub progress: &'a JobProgress,
    /// Receives the steps.
    pub observer: &'a dyn TransferObserver,
    /// Answers conflicts.
    pub resolver: &'a dyn ConflictResolver,
    /// The file operations.
    pub backend: &'a dyn TransferBackend,
    /// Keeps other tools away from the files.
    pub locks: &'a JobLocks,
    /// Stores the state of the files, so the job continues after a crash.
    pub recorder: Option<&'a dyn FileRecorder>,
    /// How the threads share the drives.
    pub settings: &'a RunSettings,
    /// What an earlier run of the job already did, or `None` when this is the first one.
    pub earlier: Option<&'a HashSet<PathBuf>>,
}

/// The end of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSummary {
    /// `Finished`, `Cancelled`, `Failed`, or `Waiting` when the job was drained with files left.
    pub state: JobState,
    /// The files that failed or were skipped.
    pub problems: Vec<FileResult>,
    /// Number of planned files that were not handled.
    pub files_left: u64,
    /// Why the whole job failed.
    pub error: Option<String>,
}

/// Stores the state of the files of a job.
///
/// The methods handle their own errors, since losing the record of a file does not harm the file.
pub trait FileRecorder: Send + Sync {
    /// The files are about to be transferred.
    fn starting(&self, files: &[&PlannedFile]);

    /// The files need nothing more.
    fn finished(&self, results: &[FileResult]);

    /// A file or directory that was about to be transferred was not, and nothing is left of the attempt.
    fn abandoned(&self, source: &Path);
}

/// The state that the threads of one run share.
struct Run<'a> {
    /// The job.
    job: &'a TransferJob,
    /// What it needs.
    environment: JobEnvironment<'a>,
    /// What the files share.
    context: TransferContext<'a>,
    /// Small files that no worker took yet.
    small_files: WorkQueue,
    /// Large files that were not started yet.
    large_files: WorkQueue,
    /// Keeps small and large files apart when the settings ask for it.
    turns: RwLock<()>,
    /// The files that failed or were skipped.
    problems: Mutex<Vec<FileResult>>,
    /// Why the whole job failed.
    fatal: Mutex<Option<String>>,
}

/// A planned file with its number.
struct NumberedFile {
    /// Position in the plan.
    number: FileNumber,
    /// The file.
    file: PlannedFile,
}

/// Closes the queues of a run when it is dropped.
struct ClosesQueues<'a>(&'a Run<'a>);

/// Files that wait for a worker.
#[derive(Default)]
struct WorkQueue {
    /// The files, and whether more can come.
    state: Mutex<WorkState>,
    /// Wakes a worker when there is a file or no more can come.
    changed: Condvar,
}

/// Contents of a [`WorkQueue`].
#[derive(Default)]
struct WorkState {
    /// Files in the order they were planned.
    files: VecDeque<NumberedFile>,
    /// Whether no more files are added.
    is_closed: bool,
}

/// A large file that waits for its verification, with the locks that protect it.
struct UnverifiedFile {
    /// Position in the plan.
    number: FileNumber,
    /// The complete copy.
    staged: Box<StagedFile>,
    /// Bytes of the file that were counted.
    reported: u64,
    /// Released when the file is done.
    locks: LockedBatch,
}

/// Reports the progress of one file.
struct RunningFile<'a> {
    /// The observer and the counters.
    environment: JobEnvironment<'a>,
    /// Position in the plan.
    number: FileNumber,
    /// Bytes that were counted.
    reported: AtomicU64,
}

impl Default for RunSettings {
    fn default() -> Self {
        Self {
            threads: DEFAULT_THREADS,
            large_file_size: DEFAULT_LARGE_FILE_SIZE,
            overlap_verification: true,
            separate_large_files: false,
            retry: RetryPolicy::default(),
        }
    }
}

impl Run<'_> {
    /// Walk the sources, hand out their files, and return the directories that need more at the end.
    fn plan(&self, planner: &mut Planner<'_>) -> WalkedDirectories {
        let mut walked = WalkedDirectories::default();
        let mut next_number = 0;
        let mut problems = Vec::new();
        // The workers wait until both queues are closed, also when this thread panics.
        let _queues = ClosesQueues(self);
        while self.may_start() {
            let Some(item) = planner.next() else {
                self.finish_plan();
                break;
            };
            match item {
                PlanItem::RenameDirectory(directory) => {
                    if self.rename_directory(&directory) {
                        next_number += 1;
                    } else {
                        planner.expand(directory);
                    }
                }
                PlanItem::CreateDirectory(directory) => match self.create_directory(&directory) {
                    Ok(dated) => {
                        walked.dated.extend(dated);
                        if self.job.operation == Operation::Move {
                            walked.emptied.push(directory.source);
                        }
                    }
                    // The files of the directory fail by themselves, but an empty one leaves no other trace.
                    Err(error) => {
                        let outcome = FileOutcome::Failed(error.to_string());
                        problems.push(self.report_unplanned(next_number, directory.source, directory.target, outcome));
                        next_number += 1;
                    }
                },
                PlanItem::File(file) => {
                    self.hand_out(NumberedFile {
                        number: next_number,
                        file,
                    });
                    next_number += 1;
                }
                PlanItem::Unplanned(mut result) => {
                    // A source that an earlier run moved is not there any more.
                    let is_done = self.is_done_earlier(&result.source);
                    if is_done {
                        result.outcome = FileOutcome::Renamed;
                    }
                    let result = self.report_unplanned(next_number, result.source, result.target, result.outcome);
                    if !is_done {
                        problems.push(result);
                    }
                    next_number += 1;
                }
            }
        }
        // All at once, since every change of the journal waits for the drive.
        // A run that crashes before this finds the same problems again.
        if let Some(recorder) = self.environment.recorder
            && !problems.is_empty()
        {
            recorder.finished(&problems);
        }
        walked
    }

    /// Transfer small files until none are left.
    fn work_on_small_files(&self) {
        loop {
            let batch = self.small_files.take_batch(self.environment.settings.threads.get());
            if batch.is_empty() || !self.may_start() {
                return;
            }
            let files: Vec<&PlannedFile> = batch.iter().map(|numbered| &numbered.file).collect();
            let Some(locks) = self.lock(&batch) else {
                continue;
            };
            if let Some(recorder) = self.environment.recorder {
                recorder.starting(&files);
            }
            let mut results = Vec::with_capacity(batch.len());
            for (numbered, refused) in batch.iter().zip(&locks.refused) {
                if !self.may_start() {
                    break;
                }
                let _turn = self
                    .environment
                    .settings
                    .separate_large_files
                    .then(|| self.turns.read().unwrap_or_else(PoisonError::into_inner));
                results.extend(self.transfer_small_file(numbered, &locks, refused.as_ref()));
            }
            if let Some(recorder) = self.environment.recorder {
                recorder.finished(&results);
            }
        }
    }

    /// Transfer one small file from start to end, and return its result unless it was stopped.
    fn transfer_small_file(
        &self,
        numbered: &NumberedFile,
        locks: &LockedBatch,
        refused: Option<&String>,
    ) -> Option<FileResult> {
        let running = RunningFile::start(self.environment, numbered);
        if let Some(reason) = refused {
            let outcome = FileOutcome::Failed(reason.clone());
            return Some(self.finish(&running, TransferredFile::untouched(&numbered.file, outcome)));
        }
        let done = match start_file(&numbered.file, &self.context, locks, &running) {
            StartedFile::Done(done) => Some(done),
            StartedFile::Staged(staged) => finish_file(*staged, &self.context, locks, &running),
            StartedFile::Stopped => None,
        };
        if done.is_none() {
            running.stop();
        }
        done.map(|done| self.finish(&running, done))
    }

    /// Copy large files one after the other, and pass them on to be verified.
    fn work_on_large_files(&self, verify: SyncSender<UnverifiedFile>) {
        // Without overlap the files are verified here, and the other thread has nothing to do.
        let verify = self.environment.settings.overlap_verification.then_some(verify);
        while let Some(numbered) = self.large_files.take_one() {
            if !self.may_start() {
                return;
            }
            let batch = std::slice::from_ref(&numbered);
            let Some(locks) = self.lock(batch) else {
                continue;
            };
            if let Some(recorder) = self.environment.recorder {
                recorder.starting(&[&numbered.file]);
            }
            let _turn = self
                .environment
                .settings
                .separate_large_files
                .then(|| self.turns.write().unwrap_or_else(PoisonError::into_inner));
            let running = RunningFile::start(self.environment, &numbered);
            let started = if let Some(Some(reason)) = locks.refused.first() {
                let outcome = FileOutcome::Failed(reason.clone());
                StartedFile::Done(TransferredFile::untouched(&numbered.file, outcome))
            } else {
                start_file(&numbered.file, &self.context, &locks, &running)
            };
            match started {
                StartedFile::Done(done) => self.finish_and_record(&running, done),
                StartedFile::Stopped => running.stop(),
                StartedFile::Staged(staged) => {
                    let unverified = UnverifiedFile {
                        number: numbered.number,
                        staged,
                        reported: running.reported.into_inner(),
                        locks,
                    };
                    match &verify {
                        // The receiver only ends after this sender, so the file always arrives.
                        Some(verify) => drop(verify.send(unverified)),
                        None => self.verify_large_file(unverified),
                    }
                }
            }
        }
    }

    /// Verify and publish large files as they arrive.
    #[expect(clippy::needless_pass_by_value, reason = "the thread owns its end of the channel")]
    fn verify_large_files(&self, unverified: Receiver<UnverifiedFile>) {
        for file in &unverified {
            self.verify_large_file(file);
        }
    }

    /// Verify and publish one large file.
    fn verify_large_file(&self, unverified: UnverifiedFile) {
        let UnverifiedFile {
            number,
            staged,
            reported,
            locks,
        } = unverified;
        let running = RunningFile {
            environment: self.environment,
            number,
            reported: AtomicU64::new(reported),
        };
        match finish_file(*staged, &self.context, &locks, &running) {
            Some(done) => self.finish_and_record(&running, done),
            None => running.stop(),
        }
        drop(locks);
    }

    /// Report a file that needs nothing more, and store it.
    fn finish_and_record(&self, running: &RunningFile<'_>, done: TransferredFile) {
        let result = self.finish(running, done);
        if let Some(recorder) = self.environment.recorder {
            recorder.finished(&[result]);
        }
    }

    /// Report a file that needs nothing more.
    fn finish(&self, running: &RunningFile<'_>, done: TransferredFile) -> FileResult {
        let TransferredFile {
            result,
            changes,
            is_drive_full,
        } = done;
        if is_drive_full {
            self.fail("The target drive is full".to_string());
        }
        self.report(running.number, &result, running.reported.load(Ordering::Relaxed));
        for change in &changes {
            self.environment.observer.on_event(TransferEvent::Changed(change));
        }
        result
    }

    /// Count and announce the result of a file.
    fn report(&self, number: FileNumber, result: &FileResult, reported: u64) {
        self.environment.progress.finish_file(result, reported);
        self.environment
            .observer
            .on_event(TransferEvent::FileFinished { file: number, result });
        if matches!(result.outcome, FileOutcome::Failed(_) | FileOutcome::Skipped(_)) {
            self.problems
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(result.clone());
        }
    }

    /// Report a source that is not transferred, and return its result for the journal.
    fn report_unplanned(
        &self,
        number: FileNumber,
        source: PathBuf,
        target: PathBuf,
        outcome: FileOutcome,
    ) -> FileResult {
        self.environment.progress.plan_file(0);
        let result = FileResult {
            source,
            target,
            size: 0,
            outcome,
        };
        self.report(number, &result, 0);
        result
    }

    /// Pass a planned file to its workers, unless an earlier run finished it.
    fn hand_out(&self, numbered: NumberedFile) {
        let file = &numbered.file;
        self.environment.progress.plan_file(file.size);
        if self.is_done_earlier(&file.source) {
            let result = TransferredFile::untouched(file, FileOutcome::Copied { verified: false }).result;
            self.report(numbered.number, &result, 0);
        } else if file.size >= self.environment.settings.large_file_size && !file.can_rename {
            self.large_files.push(numbered);
        } else {
            self.small_files.push(numbered);
        }
    }

    /// Whether an earlier run of the job needs nothing more for this source.
    fn is_done_earlier(&self, source: &Path) -> bool {
        self.environment
            .earlier
            .is_some_and(|finished| finished.contains(source))
    }

    /// Announce the final totals, and warn when the target drive has too little space for the rest.
    fn finish_plan(&self) {
        let progress = self.environment.progress;
        progress.finish_planning();
        let snapshot = progress.snapshot();
        self.environment.observer.on_event(TransferEvent::Planned {
            files: snapshot.files_total,
            bytes: snapshot.bytes_total,
        });
        // Files that are renamed or replaced need less, so this is a warning and not a reason to stop.
        let needed = snapshot.bytes_total.saturating_sub(snapshot.bytes_done);
        let is_renaming = crate::planner::is_rename_only(self.job);
        if let Some(available) = available_disk_space(&self.job.target)
            && needed > available
            && !is_renaming
        {
            self.environment
                .observer
                .on_event(TransferEvent::LowSpace { needed, available });
        }
    }

    /// Lock a batch of files, or fail all of them when the lock database does not work.
    fn lock(&self, batch: &[NumberedFile]) -> Option<LockedBatch> {
        let files: Vec<PlannedFile> = batch.iter().map(|numbered| numbered.file.clone()).collect();
        match self.environment.locks.acquire(self.job.operation, &files) {
            Ok(locks) => Some(locks),
            Err(error) => {
                let refuse = |numbered: &NumberedFile| {
                    let outcome = FileOutcome::Failed(format!("The file could not be locked: {error:#}"));
                    let result = TransferredFile::untouched(&numbered.file, outcome).result;
                    self.report(numbered.number, &result, 0);
                    result
                };
                let results: Vec<FileResult> = batch.iter().map(refuse).collect();
                if let Some(recorder) = self.environment.recorder {
                    recorder.finished(&results);
                }
                None
            }
        }
    }

    /// Wait while the job is paused, and return whether another file may start.
    fn may_start(&self) -> bool {
        self.environment.control.may_start() && self.fatal.lock().unwrap_or_else(PoisonError::into_inner).is_none()
    }

    /// Stop the job, since no other file can succeed either.
    fn fail(&self, reason: String) {
        self.fatal
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(reason);
    }
}

impl Drop for ClosesQueues<'_> {
    fn drop(&mut self) {
        self.0.small_files.close();
        self.0.large_files.close();
    }
}

impl WorkQueue {
    /// Add a file.
    fn push(&self, file: NumberedFile) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .files
            .push_back(file);
        self.changed.notify_one();
    }

    /// Let the workers end once the queue is empty.
    fn close(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).is_closed = true;
        self.changed.notify_all();
    }

    /// Wait for files and take a fair share for one of `workers`, or nothing when no more can come.
    fn take_batch(&self, workers: usize) -> Vec<NumberedFile> {
        let mut state = self
            .changed
            .wait_while(self.state.lock().unwrap_or_else(PoisonError::into_inner), |state| {
                state.files.is_empty() && !state.is_closed
            })
            .unwrap_or_else(PoisonError::into_inner);
        // Taking only a part of the rest keeps every worker busy until the end.
        let share = state.files.len().div_ceil(workers * 2).min(MAX_BATCH_SIZE);
        state.files.drain(..share).collect()
    }

    /// Wait for one file, or nothing when no more can come.
    fn take_one(&self) -> Option<NumberedFile> {
        self.changed
            .wait_while(self.state.lock().unwrap_or_else(PoisonError::into_inner), |state| {
                state.files.is_empty() && !state.is_closed
            })
            .unwrap_or_else(PoisonError::into_inner)
            .files
            .pop_front()
    }
}

impl<'a> RunningFile<'a> {
    /// Report that a file starts.
    fn start(environment: JobEnvironment<'a>, numbered: &NumberedFile) -> Self {
        let file = &numbered.file;
        environment.progress.start_file(&file.source);
        environment.observer.on_event(TransferEvent::FileStarted {
            file: numbered.number,
            source: &file.source,
            target: &file.target,
            size: file.size,
        });
        Self {
            environment,
            number: numbered.number,
            reported: AtomicU64::new(0),
        }
    }

    /// Take back the counted bytes of a file that was stopped.
    fn stop(&self) {
        self.environment
            .progress
            .take_back(self.reported.swap(0, Ordering::Relaxed));
        self.environment
            .observer
            .on_event(TransferEvent::FileStopped(self.number));
    }
}

impl FileProgress for RunningFile<'_> {
    fn advance(&self, bytes: u64) {
        self.reported.fetch_add(bytes, Ordering::Relaxed);
        self.environment.progress.advance(bytes);
        self.environment.observer.on_progress(self.number, bytes);
    }

    fn restart(&self) {
        let reported = self.reported.swap(0, Ordering::Relaxed);
        if reported > 0 {
            self.environment.progress.take_back(reported);
            self.environment
                .observer
                .on_event(TransferEvent::FileRestarted(self.number));
        }
    }

    fn verifying(&self) {
        self.environment.progress.start_verifying();
        self.environment
            .observer
            .on_event(TransferEvent::FileVerifying(self.number));
    }

    fn retrying(&self, error: &io::Error, delay: Duration) {
        self.environment.observer.on_event(TransferEvent::FileRetrying {
            file: self.number,
            error,
            delay,
        });
    }
}

/// Transfer the files of a job, and return when all of them are handled or the job was stopped.
pub fn run_job(job: &TransferJob, environment: JobEnvironment<'_>) -> JobSummary {
    let mut planner = Planner::new(job);
    let reservations = planner.reservations();
    let conflicts = ConflictGate::new(environment.resolver);
    let run = Run {
        job,
        environment,
        context: TransferContext {
            operation: job.operation,
            control: environment.control,
            conflicts: &conflicts,
            reservations: &reservations,
            backend: environment.backend,
            retry: &environment.settings.retry,
            resumed: environment.earlier.is_some(),
        },
        small_files: WorkQueue::default(),
        large_files: WorkQueue::default(),
        turns: RwLock::new(()),
        problems: Mutex::default(),
        fatal: Mutex::default(),
    };
    let _awake = stay_awake(&environment);

    let walked = thread::scope(|scope| {
        let (verify, unverified) = sync_channel(1);
        for _ in 0..environment.settings.threads.get() {
            scope.spawn(|| run.work_on_small_files());
        }
        scope.spawn(|| run.work_on_large_files(verify));
        scope.spawn(|| run.verify_large_files(unverified));
        run.plan(&mut planner)
    });

    let snapshot = environment.progress.snapshot();
    let files_left = snapshot.files_total.saturating_sub(snapshot.files_done);
    let error = run.fatal.lock().unwrap_or_else(PoisonError::into_inner).take();
    let is_complete = files_left == 0 && snapshot.is_planned && error.is_none();
    run.remove_emptied(&walked.emptied, is_complete);
    run.apply_dates(walked.dated);
    let state = match environment.control.stop_mode() {
        _ if error.is_some() => JobState::Failed,
        Some(StopMode::Cancel) if !is_complete => JobState::Cancelled,
        Some(StopMode::Drain) if !is_complete => JobState::Waiting,
        _ => JobState::Finished,
    };
    JobSummary {
        state,
        problems: run.problems.into_inner().unwrap_or_else(PoisonError::into_inner),
        files_left,
        error,
    }
}

/// Keep the computer awake until the result is dropped, or warn that it may go to sleep.
fn stay_awake<'a>(environment: &JobEnvironment<'a>) -> Option<StayAwake<'a>> {
    let control = environment.control;
    environment
        .backend
        .wake_request()
        .and_then(|request| request.map(|request| control.stay_awake(request)).transpose())
        .unwrap_or_else(|error| {
            let warning = format!("The computer may go to sleep during the transfer: {error}");
            environment.observer.on_event(TransferEvent::Warning(&warning));
            None
        })
}

#[cfg(test)]
mod test_run_job {
    use std::fs;
    #[cfg(windows)]
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::SystemTime;

    use cli_tools_common::PathChange;
    use cli_tools_common::file_handling::set_directory_times;
    use cli_tools_common::test_support::TempTree;
    #[cfg(windows)]
    use cli_tools_common::test_support::{create_junction, hide};
    use cli_tools_db::locks::ActiveLockStore;
    use cli_tools_db::store;
    use redb::TableDefinition;
    #[cfg(windows)]
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE};

    use super::*;
    use crate::conflict::SkipConflicts;
    use crate::job::JobSource;
    use crate::options::{ConflictPolicy, TransferOptions};
    use crate::test_support::{HookedBackend, WakeLog};
    use crate::transfer::SystemBackend;

    /// Keeps the events as text.
    #[derive(Default)]
    struct Recorder {
        changes: Mutex<Vec<PathChange>>,
        bytes: AtomicU64,
        numbers: Mutex<Vec<FileNumber>>,
        planned: Mutex<Option<(u64, u64)>>,
        started: Mutex<Vec<PathBuf>>,
        stored_starts: Mutex<Vec<PathBuf>>,
        finished: Mutex<Vec<FileResult>>,
        warnings: Mutex<Vec<String>>,
    }

    /// Everything a test run needs, with a backend that never renames.
    struct Setup {
        control: JobControl,
        progress: JobProgress,
        recorder: Recorder,
        backend: HookedBackend,
        settings: RunSettings,
        earlier: Option<HashSet<PathBuf>>,
    }

    impl TransferObserver for Recorder {
        fn on_event(&self, event: TransferEvent<'_>) {
            match event {
                TransferEvent::Changed(change) => self.changes.lock().unwrap().push(change.clone()),
                TransferEvent::Planned { files, bytes } => *self.planned.lock().unwrap() = Some((files, bytes)),
                TransferEvent::FileStarted { source, .. } => self.started.lock().unwrap().push(source.to_path_buf()),
                TransferEvent::FileFinished { file, .. } => self.numbers.lock().unwrap().push(file),
                TransferEvent::Warning(warning) => self.warnings.lock().unwrap().push(warning.to_string()),
                _ => {}
            }
        }

        fn on_progress(&self, _: FileNumber, bytes: u64) {
            self.bytes.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    impl FileRecorder for Recorder {
        fn starting(&self, files: &[&PlannedFile]) {
            let sources = files.iter().map(|file| file.source.clone());
            self.stored_starts.lock().unwrap().extend(sources);
        }

        fn abandoned(&self, source: &Path) {
            self.stored_starts.lock().unwrap().retain(|started| started != source);
        }

        fn finished(&self, results: &[FileResult]) {
            self.finished.lock().unwrap().extend_from_slice(results);
        }
    }

    impl Setup {
        fn new(before_copy: impl Fn(&Path) -> io::Result<()> + Send + Sync + 'static) -> Self {
            Self {
                control: JobControl::new(TransferOptions::default()),
                progress: JobProgress::default(),
                recorder: Recorder::default(),
                backend: HookedBackend::new(before_copy),
                settings: RunSettings {
                    retry: RetryPolicy::never(),
                    ..RunSettings::default()
                },
                earlier: None,
            }
        }

        fn run_with(&self, job: &TransferJob, backend: &dyn TransferBackend) -> JobSummary {
            self.run_locked(job, backend, &JobLocks::new(None))
        }

        fn run_locked(&self, job: &TransferJob, backend: &dyn TransferBackend, locks: &JobLocks) -> JobSummary {
            run_job(
                job,
                JobEnvironment {
                    control: &self.control,
                    progress: &self.progress,
                    observer: &self.recorder,
                    resolver: &SkipConflicts,
                    backend,
                    locks,
                    recorder: Some(&self.recorder),
                    settings: &self.settings,
                    earlier: self.earlier.as_ref(),
                },
            )
        }

        fn run(&self, job: &TransferJob) -> JobSummary {
            self.run_with(job, &self.backend)
        }
    }

    /// A tree with 30 files in nested directories below `from`, and its files below `to`.
    fn tree_with_files() -> (TempTree, Vec<String>) {
        let tree = TempTree::new();
        let mut targets = Vec::new();
        for index in 0..30 {
            let name = format!("{}/deep/{index:02}.bin", index % 3);
            tree.file_with(&format!("from/{name}"), vec![1; index + 1]);
            targets.push(format!("to/from/{name}"));
        }
        targets.sort();
        (tree, targets)
    }

    fn job(tree: &TempTree, operation: Operation) -> TransferJob {
        TransferJob::new(
            operation,
            [tree.join("from")],
            &tree.join("to"),
            TransferOptions::default(),
        )
        .unwrap()
    }

    #[test]
    fn a_copied_tree_is_complete_and_the_totals_add_up() {
        let (tree, targets) = tree_with_files();
        let setup = Setup::new(|_| Ok(()));

        let summary = setup.run(&job(&tree, Operation::Copy));

        assert_eq!(
            summary,
            JobSummary {
                state: JobState::Finished,
                problems: Vec::new(),
                files_left: 0,
                error: None,
            }
        );
        let files = tree.files();
        assert_eq!(files.len(), 60);
        assert!(targets.iter().all(|target| files.contains(target)));
        let bytes = (1..=30).sum();
        let snapshot = setup.progress.snapshot();
        assert_eq!((snapshot.files_total, snapshot.files_done), (30, 30));
        assert_eq!(snapshot.files_verified, 30);
        assert_eq!(
            (snapshot.bytes_total, snapshot.bytes_done, snapshot.bytes_copied),
            (bytes, bytes, bytes)
        );
        assert_eq!(setup.recorder.bytes.load(Ordering::Relaxed), bytes);
        assert_eq!(*setup.recorder.planned.lock().unwrap(), Some((30, bytes)));
        assert_eq!(setup.recorder.finished.lock().unwrap().len(), 30);
        let changes = setup.recorder.changes.lock().unwrap();
        let count = |is_directory| {
            changes
                .iter()
                .filter(|change| matches!(change, PathChange::Created { .. }) && change.is_directory() == is_directory)
                .count()
        };
        assert_eq!(count(false), 30);
        assert!(count(true) > 0);
        assert_eq!(changes.len(), count(false) + count(true));
    }

    #[test]
    fn a_move_by_copy_removes_the_emptied_directories_and_reports_every_change() {
        let (tree, targets) = tree_with_files();
        tree.dir("from/empty/inner");
        let setup = Setup::new(|_| Ok(()));

        let summary = setup.run(&job(&tree, Operation::Move));

        assert_eq!(summary.state, JobState::Finished);
        assert_eq!(tree.files(), targets);
        assert!(!tree.exists("from"));
        assert!(tree.exists("to/from/empty/inner"));
        let changes = setup.recorder.changes.lock().unwrap();
        let moved = changes
            .iter()
            .filter(|change| matches!(change, PathChange::Moved { .. }))
            .count();
        assert_eq!(moved, 30);
        assert_eq!(changes.last(), Some(&PathChange::removed_directory(tree.join("from"))));
    }

    #[test]
    fn a_directory_on_one_volume_moves_with_one_rename() {
        let (tree, targets) = tree_with_files();
        let setup = Setup::new(|_| Ok(()));

        let summary = setup.run_with(&job(&tree, Operation::Move), &SystemBackend::default());

        assert_eq!(summary.state, JobState::Finished);
        assert_eq!(tree.files(), targets);
        assert_eq!(
            *setup.recorder.changes.lock().unwrap(),
            [PathChange::moved_directory(tree.join("from"), tree.join("to/from"))]
        );
        let snapshot = setup.progress.snapshot();
        assert_eq!((snapshot.files_total, snapshot.files_done), (1, 1));
    }

    #[test]
    fn large_files_are_transferred_with_and_without_overlap() {
        for (overlap_verification, separate_large_files) in [(true, false), (false, true)] {
            let (tree, targets) = tree_with_files();
            let mut setup = Setup::new(|_| Ok(()));
            setup.settings.large_file_size = 10;
            setup.settings.overlap_verification = overlap_verification;
            setup.settings.separate_large_files = separate_large_files;

            let summary = setup.run(&job(&tree, Operation::Move));

            assert_eq!(summary.state, JobState::Finished);
            assert_eq!(tree.files(), targets);
            assert_eq!(setup.progress.snapshot().files_verified, 30);
        }
    }

    #[test]
    fn a_failed_file_does_not_stop_the_others_and_can_be_retried() {
        let (tree, targets) = tree_with_files();
        let setup = Setup::new(|path| {
            if path.ends_with("07.bin") {
                Err(io::ErrorKind::PermissionDenied.into())
            } else {
                Ok(())
            }
        });
        let job = job(&tree, Operation::Move);

        let summary = setup.run(&job);

        assert_eq!(summary.state, JobState::Finished);
        assert_eq!(summary.problems.len(), 1);
        assert_eq!(setup.progress.snapshot().files_failed, 1);
        assert!(tree.exists("from/1/deep/07.bin"));

        let retry = job.retry_failed(&summary.problems).unwrap();
        let second = Setup::new(|_| Ok(()));
        assert_eq!(second.run(&retry).state, JobState::Finished);
        assert_eq!(tree.files(), targets);
        assert!(!tree.exists("from"));
        let changes = second.recorder.changes.lock().unwrap().clone();
        for directory in ["from/1/deep", "from/1", "from"] {
            let change = PathChange::removed_directory(tree.join(directory));
            assert!(changes.contains(&change), "{directory}");
        }
    }

    #[test]
    fn folders_that_cannot_be_created_have_numbers_of_their_own() {
        let tree = TempTree::new();
        for name in ["first", "second"] {
            tree.dir(&format!("from/{name}"));
            tree.file_with(&format!("to/from/{name}"), "in the way");
        }
        let setup = Setup::new(|_| Ok(()));
        let summary = setup.run(&job(&tree, Operation::Copy));
        assert_eq!(summary.problems.len(), 2);
        assert_eq!(*setup.recorder.numbers.lock().unwrap(), [0, 1]);
    }

    #[test]
    fn a_directory_moved_into_its_grandparent_never_replaces_its_own_files() {
        let tree = TempTree::new();
        tree.file_with("foo/foo/zz", "middle");
        tree.file_with("foo/foo/foo/zz", "deep");
        let options = TransferOptions {
            conflict: ConflictPolicy::Overwrite,
            ..TransferOptions::default()
        };
        let job = TransferJob::new(Operation::Move, [tree.join("foo/foo")], tree.path(), options).unwrap();
        let mut setup = Setup::new(|_| Ok(()));
        setup.settings.threads = NonZeroUsize::MIN;

        let summary = setup.run(&job);

        assert_eq!(summary.problems.len(), 1);
        assert_eq!(tree.files(), ["foo/foo/foo/zz", "foo/zz"]);
        assert_eq!(
            (tree.read("foo/zz"), tree.read("foo/foo/foo/zz")),
            ("middle".to_string(), "deep".to_string())
        );

        // The place is free once the other file has left it.
        let retry = job.retry_failed(&summary.problems).unwrap();
        assert_eq!(Setup::new(|_| Ok(())).run(&retry).problems, []);
        assert_eq!(tree.read("foo/foo/zz"), "deep");
    }

    #[test]
    fn a_directory_moved_up_replaces_files_that_do_not_leave_with_it() {
        let tree = TempTree::new();
        tree.file_with("foo/foo/zz", "left out");
        tree.file_with("foo/foo/foo/zz", "deep");
        tree.file_with("foo/foo/bar", "new");
        tree.file_with("foo/bar", "old");
        let options = TransferOptions {
            conflict: ConflictPolicy::Overwrite,
            ..TransferOptions::default()
        };
        let mut job = TransferJob::new(Operation::Move, [tree.join("foo/foo")], tree.path(), options).unwrap();
        job.excluded.insert(tree.join("foo/foo/zz"));
        let setup = Setup::new(|_| Ok(()));
        setup.control.set_options(options);

        assert_eq!(setup.run(&job).problems, []);

        assert_eq!(tree.files(), ["foo/bar", "foo/foo/zz"]);
        assert_eq!(tree.read("foo/bar"), "new");
        assert_eq!(tree.read("foo/foo/zz"), "deep");
    }

    #[test]
    fn a_retried_directory_still_leaves_out_what_was_removed_from_the_job() {
        let tree = TempTree::with_entries(&["from/one.txt", "from/two.txt"]);
        let blocker = tree.file("to/from");
        let mut job = job(&tree, Operation::Copy);
        job.excluded.insert(tree.join("from/two.txt"));
        let summary = Setup::new(|_| Ok(())).run(&job);
        fs::remove_file(blocker).unwrap();

        let retry = job.retry_failed(&summary.problems).unwrap();
        let _ = Setup::new(|_| Ok(())).run(&retry);

        assert!(tree.exists("to/from/one.txt") && !tree.exists("to/from/two.txt"));
    }

    #[test]
    fn a_directory_that_an_earlier_run_moved_is_done() {
        let (tree, targets) = tree_with_files();
        let job = job(&tree, Operation::Move);
        let first = Setup::new(|_| Ok(()));
        first.run_with(&job, &SystemBackend::default());
        let finished = first.recorder.finished.lock().unwrap().clone();
        assert_eq!(finished.len(), 1);

        let mut second = Setup::new(|_| Ok(()));
        second.earlier = Some(finished.into_iter().map(|result| result.source).collect());
        assert_eq!(second.run(&job).problems, []);
        assert_eq!(tree.files(), targets);
    }

    #[test]
    fn a_full_drive_fails_the_job_and_leaves_the_rest() {
        let (tree, _) = tree_with_files();
        let mut setup = Setup::new(|_| Err(io::ErrorKind::StorageFull.into()));
        setup.settings.threads = NonZeroUsize::MIN;

        let summary = setup.run(&job(&tree, Operation::Move));

        assert_eq!(summary.state, JobState::Failed);
        assert_eq!(summary.error.as_deref(), Some("The target drive is full"));
        assert_eq!(setup.recorder.started.lock().unwrap().len(), 1);
        assert_eq!(tree.files().len(), 30);
    }

    #[test]
    fn a_paused_job_holds_still_and_continues() {
        let (tree, targets) = tree_with_files();
        let setup = Setup::new(|_| Ok(()));
        setup.control.pause();
        let job = job(&tree, Operation::Move);
        thread::scope(|scope| {
            let running = scope.spawn(|| setup.run(&job));
            thread::sleep(Duration::from_millis(50));
            assert_eq!(setup.progress.snapshot().files_done, 0);
            assert!(!tree.exists("to"));
            setup.control.resume();
            assert_eq!(running.join().unwrap().state, JobState::Finished);
        });
        assert_eq!(tree.files(), targets);
    }

    /// Give a directory the read-only attribute, which Windows checks when it is removed.
    #[cfg(windows)]
    fn set_read_only(directory: &Path) {
        let mut permissions = fs::metadata(directory).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(directory, permissions).unwrap();
    }

    /// Give a directory the modification time of this many days after the start of 1970.
    fn set_days(directory: &Path, days: u64) {
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(days * 24 * 60 * 60);
        set_directory_times(directory, fs::FileTimes::new().set_modified(modified)).unwrap();
    }

    /// The days that [`set_days`] gave to a directory.
    fn days(directory: &Path) -> u64 {
        let modified = fs::metadata(directory).unwrap().modified().unwrap();
        modified.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() / (24 * 60 * 60)
    }

    #[test]
    fn created_directories_keep_their_dates() {
        for operation in [Operation::Copy, Operation::Move] {
            let (tree, _) = tree_with_files();
            tree.dir("from/empty");
            let directories = ["from", "from/0", "from/0/deep", "from/1", "from/empty"];
            for (index, directory) in directories.iter().enumerate() {
                set_days(&tree.join(directory), 1000 + index as u64);
            }
            let setup = Setup::new(|_| Ok(()));

            assert_eq!(setup.run(&job(&tree, operation)).state, JobState::Finished);

            let changes = setup.recorder.changes.lock().unwrap().clone();
            for (index, directory) in directories.iter().enumerate() {
                let target = tree.join("to").join(directory);
                assert_eq!(days(&target), 1000 + index as u64, "{operation} {directory}");
                // The index learns the date that the directory ends up with.
                let change = PathChange::created_directory(&target, fs::metadata(&target).unwrap().modified().ok());
                assert!(changes.contains(&change), "{operation} {directory}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn created_directories_keep_their_attributes() {
        for operation in [Operation::Copy, Operation::Move] {
            let (tree, targets) = tree_with_files();
            hide(&tree.join("from/0"));
            set_read_only(&tree.join("from/1"));
            let attributes = |directory: &str| fs::metadata(tree.join(directory)).unwrap().file_attributes();
            let expected = ["from", "from/0", "from/1", "from/2"].map(attributes);

            assert_eq!(
                Setup::new(|_| Ok(())).run(&job(&tree, operation)).state,
                JobState::Finished
            );

            assert_eq!(
                ["to/from", "to/from/0", "to/from/1", "to/from/2"].map(attributes),
                expected
            );
            assert!(targets.iter().all(|target| tree.exists(target)));
        }
    }

    #[test]
    fn a_directory_that_existed_does_not_get_the_date_of_the_source() {
        let (tree, _) = tree_with_files();
        tree.dir("to/from/0");
        for (directory, number) in [("from", 1000), ("from/0", 1001), ("to/from", 2000), ("to/from/0", 2001)] {
            set_days(&tree.join(directory), number);
        }
        Setup::new(|_| Ok(())).run(&job(&tree, Operation::Copy));
        // New entries arrived in both, which changes their dates as usual.
        assert!(days(&tree.join("to/from")) > 2001);
        assert!(days(&tree.join("to/from/0")) > 2001);
    }

    #[test]
    fn dates_that_cannot_be_kept_are_one_warning() {
        let (tree, targets) = tree_with_files();
        // These sort before every file, so they exist when the first file is copied.
        tree.dir("from/-first");
        tree.dir("from/-second");
        let target = tree.join("to").join("from");
        let setup = Setup::new(move |_| {
            for name in ["-first", "-second"] {
                let _ = fs::remove_dir(target.join(name));
            }
            Ok(())
        });

        let summary = setup.run(&job(&tree, Operation::Copy));

        assert_eq!((summary.state, summary.problems), (JobState::Finished, Vec::new()));
        assert!(targets.iter().all(|target| tree.exists(target)));
        let warnings = setup.recorder.warnings.lock().unwrap().clone();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("of 2 folders"), "{warnings:?}");
    }

    #[test]
    fn a_continued_job_leaves_the_dates_of_its_directories() {
        let (tree, targets) = tree_with_files();
        set_days(&tree.join("from/0/deep"), 1001);
        set_days(&tree.join("from/0"), 1002);
        set_days(&tree.join("from"), 1003);
        let job = job(&tree, Operation::Move);
        let mut first = Setup::new(|source| {
            if source.ends_with("06.bin") {
                Err(io::ErrorKind::StorageFull.into())
            } else {
                Ok(())
            }
        });
        first.settings.threads = NonZeroUsize::MIN;
        let assert_dates = || {
            for (directory, expected) in [("to/from/0/deep", 1001), ("to/from/0", 1002), ("to/from", 1003)] {
                assert_eq!(days(&tree.join(directory)), expected, "{directory}");
            }
        };

        assert_eq!(first.run(&job).state, JobState::Failed);
        assert!(tree.exists("to/from/0/deep/03.bin") && tree.exists("from/0/deep/06.bin"));
        assert_dates();

        // The files that left since have changed the dates of the sources.
        let mut second = Setup::new(|_| Ok(()));
        second.earlier = Some(HashSet::new());
        assert_eq!(second.run(&job).state, JobState::Finished);
        assert_eq!(tree.files(), targets);
        assert_dates();
    }

    #[test]
    fn a_retried_file_leaves_folders_that_hold_something_else() {
        let (tree, _) = tree_with_files();
        let setup = Setup::new(|path| {
            if path.ends_with("06.bin") || path.ends_with("09.bin") {
                Err(io::ErrorKind::PermissionDenied.into())
            } else {
                Ok(())
            }
        });
        let job = job(&tree, Operation::Move);
        let summary = setup.run(&job);
        assert_eq!(summary.problems.len(), 2);
        // Both files are in the same directory, and only one of them is tried again.
        let retried: Vec<_> = summary
            .problems
            .into_iter()
            .filter(|result| result.source.ends_with("06.bin"))
            .collect();

        let second = Setup::new(|_| Ok(()));
        second.run(&job.retry_failed(&retried).unwrap());

        assert!(tree.exists("to/from/0/deep/06.bin"));
        assert!(tree.exists("from/0/deep/09.bin"));
        assert!(second.recorder.warnings.lock().unwrap().is_empty());
    }

    #[test]
    fn a_retried_file_leaves_folders_that_are_not_part_of_the_job() {
        let tree = TempTree::with_entries(&["other/file.txt", "to/"]);
        let job = TransferJob {
            sources: vec![JobSource {
                path: tree.join("other/file.txt"),
                relative_target: Path::new("from").join("file.txt"),
            }],
            ..job(&tree, Operation::Move)
        };
        assert_eq!(Setup::new(|_| Ok(())).run(&job).state, JobState::Finished);
        assert!(tree.exists("to/from/file.txt"));
        assert!(tree.exists("other"));
    }

    #[cfg(windows)]
    #[test]
    fn read_only_folders_are_removed_by_a_move() {
        let (tree, targets) = tree_with_files();
        for directory in ["from", "from/0", "from/1/deep"] {
            set_read_only(&tree.join(directory));
        }
        let setup = Setup::new(|_| Ok(()));
        assert_eq!(setup.run(&job(&tree, Operation::Move)).state, JobState::Finished);
        assert_eq!(tree.files(), targets);
        assert!(!tree.exists("from"));
        assert!(setup.recorder.warnings.lock().unwrap().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn an_empty_folder_that_is_in_use_stays_as_it_was_with_a_warning() {
        let (tree, targets) = tree_with_files();
        tree.dir("from/empty");
        let directory = tree.join("from").join("empty");
        set_read_only(&directory);
        // Listing the directory is allowed, and removing it is not.
        let in_use = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&directory)
            .unwrap();
        let setup = Setup::new(|_| Ok(()));

        assert_eq!(setup.run(&job(&tree, Operation::Move)).state, JobState::Finished);

        drop(in_use);
        assert_eq!(tree.files(), targets);
        assert!(!tree.exists("from/0") && directory.is_dir());
        assert!(fs::metadata(&directory).unwrap().permissions().readonly());
        let warnings = setup.recorder.warnings.lock().unwrap().clone();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(&directory.display().to_string()), "{warnings:?}");
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_link_stays_when_it_would_have_to_be_copied() {
        for operation in [Operation::Copy, Operation::Move] {
            let tree = TempTree::with_entries(&["real/a.txt", "from/b.txt", "to/"]);
            let link = tree.join("from/link");
            create_junction(&tree.join("real"), &link);
            let setup = Setup::new(|_| Ok(()));

            let summary = setup.run(&job(&tree, operation));

            assert_eq!(summary.problems.len(), 1, "{operation}");
            assert_eq!(summary.problems[0].source, tree.join("from").join("link"));
            let FileOutcome::Failed(reason) = &summary.problems[0].outcome else {
                unreachable!("the link fails, not {:?}", summary.problems);
            };
            assert!(reason.contains("Links to folders"), "{reason}");
            assert!(tree.exists("to/from/b.txt") && !tree.exists("to/from/link"));
            assert!(tree.exists("real/a.txt"));
            assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
            assert_eq!(tree.exists("from/b.txt"), operation == Operation::Copy);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_link_is_renamed_on_the_same_drive() {
        let tree = TempTree::with_entries(&["real/a.txt", "from/b.txt", "to/from/"]);
        create_junction(&tree.join("real"), &tree.join("from/link"));
        let setup = Setup::new(|_| Ok(()));
        let summary = setup.run_with(&job(&tree, Operation::Move), &SystemBackend::default());
        assert_eq!(summary.problems, []);
        let moved = tree.join("to/from/link");
        assert!(fs::symlink_metadata(&moved).unwrap().is_symlink());
        assert!(moved.join("a.txt").exists() && tree.exists("real/a.txt"));
        assert!(!tree.exists("from"));
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_link_is_copied_as_a_link() {
        let tree = TempTree::with_entries(&["real/a.txt", "from/b.txt"]);
        tree.symlink("real", "from/link");
        let setup = Setup::new(|_| Ok(()));
        let summary = setup.run_with(&job(&tree, Operation::Copy), &SystemBackend::default());
        assert_eq!(summary.problems, []);
        assert_eq!(
            fs::read_link(tree.join("to/from/link")).unwrap(),
            fs::read_link(tree.join("from/link")).unwrap()
        );
        assert!(tree.exists("to/from/b.txt"));
    }

    #[test]
    fn the_computer_stays_awake_until_the_job_ends() {
        for (error, expected) in [
            (None, JobState::Finished),
            (Some(io::ErrorKind::StorageFull), JobState::Failed),
        ] {
            let (tree, _) = tree_with_files();
            let log = WakeLog::default();
            let during = log.clone();
            let mut setup = Setup::new(move |_| {
                assert_eq!(during.changes(), [true]);
                error.map_or(Ok(()), |error| Err(error.into()))
            });
            setup.backend = setup.backend.with_wake_log(log.clone());
            assert_eq!(setup.run(&job(&tree, Operation::Copy)).state, expected);
            assert_eq!(log.changes(), [true, false]);
        }
    }

    #[test]
    fn the_computer_may_sleep_again_after_a_panic() {
        let (tree, _) = tree_with_files();
        let log = WakeLog::default();
        let mut setup = Setup::new(|_| panic!("a bug"));
        setup.backend = setup.backend.with_wake_log(log.clone());
        let job = job(&tree, Operation::Copy);
        catch_unwind(AssertUnwindSafe(|| setup.run(&job))).unwrap_err();
        assert_eq!(log.changes(), [true, false]);
    }

    #[test]
    fn a_refused_request_to_stay_awake_is_a_warning() {
        let (tree, _) = tree_with_files();
        let mut setup = Setup::new(|_| Ok(()));
        setup.backend = setup.backend.with_wake_log(WakeLog::refusing());
        assert_eq!(setup.run(&job(&tree, Operation::Copy)).state, JobState::Finished);
        let warnings = setup.recorder.warnings.lock().unwrap().clone();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("may go to sleep"), "{warnings:?}");
    }

    #[test]
    fn a_directory_is_stored_before_it_moves_and_before_it_is_removed() {
        let is_stored = |setup: &Setup, tree: &TempTree| {
            let started = setup.recorder.stored_starts.lock().unwrap();
            started.contains(&tree.join("from"))
        };
        let (tree, _) = tree_with_files();
        let setup = Setup::new(|_| Ok(()));
        setup.run_with(&job(&tree, Operation::Move), &SystemBackend::default());
        assert!(is_stored(&setup, &tree));

        let (tree, _) = tree_with_files();
        let setup = Setup::new(|_| Ok(()));
        setup.run(&job(&tree, Operation::Move));
        assert!(is_stored(&setup, &tree));

        // A run that stopped early leaves the folder to the next one.
        let (tree, _) = tree_with_files();
        let setup = Setup::new(|_| Err(io::ErrorKind::StorageFull.into()));
        assert_eq!(setup.run(&job(&tree, Operation::Move)).state, JobState::Failed);
        assert!(!is_stored(&setup, &tree));
    }

    #[test]
    fn files_that_cannot_be_locked_are_stored_as_failures() {
        let (tree, _) = tree_with_files();
        let path = tree.join("locks.redb");
        let locks = JobLocks::new(Some(ActiveLockStore::open_at(path.clone(), "test").unwrap()));
        // A table with other types makes every lock request fail.
        let database = store::open_at(&path).unwrap();
        let transaction = database.begin_write().unwrap();
        let damaged: TableDefinition<u64, u64> = TableDefinition::new("active_locks");
        transaction.delete_table(damaged).unwrap();
        transaction.open_table(damaged).unwrap().insert(1, 1).unwrap();
        transaction.commit().unwrap();
        let setup = Setup::new(|_| Ok(()));

        let summary = setup.run_locked(&job(&tree, Operation::Copy), &setup.backend, &locks);

        assert_eq!(summary.problems.len(), 30);
        let stored = setup.recorder.finished.lock().unwrap().clone();
        assert_eq!(stored.len(), 30);
        assert!(
            stored
                .iter()
                .all(|result| matches!(&result.outcome, FileOutcome::Failed(reason) if reason.contains("locked")))
        );
    }

    #[test]
    fn stopping_keeps_every_file_in_exactly_one_place() {
        for mode in [StopMode::Drain, StopMode::Cancel] {
            let (tree, targets) = tree_with_files();
            // The third copy waits until the job was asked to stop, so a file is in flight for certain.
            let gate = Arc::new((AtomicU64::new(0), AtomicBool::new(false)));
            let hook_gate = Arc::clone(&gate);
            let mut setup = Setup::new(move |_| {
                if hook_gate.0.fetch_add(1, Ordering::SeqCst) == 2 {
                    while !hook_gate.1.load(Ordering::SeqCst) {
                        thread::yield_now();
                    }
                }
                Ok(())
            });
            setup.settings.threads = NonZeroUsize::MIN;
            let job = job(&tree, Operation::Move);

            let summary = thread::scope(|scope| {
                let running = scope.spawn(|| setup.run(&job));
                while gate.0.load(Ordering::SeqCst) < 3 {
                    thread::yield_now();
                }
                match mode {
                    StopMode::Drain => setup.control.drain(),
                    StopMode::Cancel => setup.control.cancel(),
                }
                gate.1.store(true, Ordering::SeqCst);
                running.join().unwrap()
            });

            let files = tree.files();
            assert_eq!(files.len(), 30, "nothing is lost, doubled, or left over");
            let moved = files.iter().filter(|file| targets.contains(file)).count();
            let (expected_state, expected_moved) = match mode {
                StopMode::Drain => (JobState::Waiting, 3),
                StopMode::Cancel => (JobState::Cancelled, 2),
            };
            assert_eq!(summary.state, expected_state);
            assert_eq!(moved, expected_moved);
            assert_eq!(setup.recorder.finished.lock().unwrap().len(), expected_moved);
            let snapshot = setup.progress.snapshot();
            assert_eq!(snapshot.files_done, expected_moved as u64);
            assert_eq!(summary.files_left, snapshot.files_total - snapshot.files_done);
            // The bytes of a stopped file no longer count.
            let done: u64 = setup
                .recorder
                .finished
                .lock()
                .unwrap()
                .iter()
                .map(|file| file.size)
                .sum();
            assert_eq!(snapshot.bytes_done, done);
        }
    }

    #[test]
    fn a_move_that_stopped_between_two_folders_continues_without_failures() {
        /// Why the first run ends early.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum End {
            Drained,
            Cancelled,
            DriveFull,
        }

        for end in [End::Drained, End::Cancelled, End::DriveFull] {
            let tree = TempTree::with_entries(&["a/sub/1.txt", "a/empty/", "b/1.txt", "b/2.txt"]);
            let (reached, second_folder) = sync_channel(0);
            let (stopped, go_on) = sync_channel(0);
            let go_on = Mutex::new(go_on);
            let mut setup = Setup::new(move |source| {
                if !source.ends_with("b/1.txt") {
                    return Ok(());
                }
                reached.send(()).unwrap();
                go_on.lock().unwrap().recv().unwrap();
                if end == End::DriveFull {
                    Err(io::ErrorKind::StorageFull.into())
                } else {
                    Ok(())
                }
            });
            setup.settings.threads = NonZeroUsize::MIN;
            let sources = [tree.join("a"), tree.join("b")];
            let job = TransferJob::new(Operation::Move, sources, &tree.join("to"), TransferOptions::default()).unwrap();

            let first = thread::scope(|scope| {
                let running = scope.spawn(|| setup.run(&job));
                second_folder.recv().unwrap();
                match end {
                    End::Drained => setup.control.drain(),
                    End::Cancelled => setup.control.cancel(),
                    End::DriveFull => {}
                }
                stopped.send(()).unwrap();
                running.join().unwrap()
            });
            assert_ne!(first.state, JobState::Finished, "{end:?}");
            assert!(first.files_left > 0, "{end:?}");
            // The next run finds the folder of the files that are done, although nothing is left in it.
            assert!(tree.exists("a"), "{end:?}");

            let finished = setup.recorder.finished.lock().unwrap().clone();
            let mut second = Setup::new(|_| Ok(()));
            second.earlier = Some(
                finished
                    .into_iter()
                    .filter(|result| !matches!(result.outcome, FileOutcome::Failed(_)))
                    .map(|result| result.source)
                    .collect(),
            );
            let summary = second.run(&job);

            assert_eq!(summary.state, JobState::Finished, "{end:?}");
            assert_eq!(summary.problems, [], "{end:?}");
            assert_eq!(tree.files(), ["to/a/sub/1.txt", "to/b/1.txt", "to/b/2.txt"], "{end:?}");
            assert_eq!(tree.dirs(), ["to", "to/a", "to/a/empty", "to/a/sub", "to/b"], "{end:?}");
        }
    }

    #[test]
    fn files_of_an_earlier_run_are_not_copied_again() {
        let (tree, _) = tree_with_files();
        let mut setup = Setup::new(|_| Ok(()));
        setup.earlier = Some(HashSet::from([
            tree.join("from/0/deep/00.bin"),
            tree.join("from/1/deep/01.bin"),
        ]));

        let summary = setup.run(&job(&tree, Operation::Copy));

        assert_eq!(summary.state, JobState::Finished);
        assert_eq!(setup.recorder.started.lock().unwrap().len(), 28);
        assert_eq!(setup.progress.snapshot().files_done, 30);
        assert!(!tree.exists("to/from/0/deep/00.bin"));
    }

    #[test]
    fn sources_with_equal_names_are_all_kept() {
        let tree = TempTree::new();
        for index in 0..8 {
            tree.file_with(&format!("{index}/clip.mkv"), index.to_string());
        }
        let options = TransferOptions {
            conflict: ConflictPolicy::Overwrite,
            ..TransferOptions::default()
        };
        let sources = (0..8).map(|index| tree.join(&format!("{index}/clip.mkv")));
        let job = TransferJob::new(Operation::Move, sources, &tree.join("to"), options).unwrap();
        let setup = Setup::new(|_| Ok(()));
        setup.control.set_options(options);

        setup.run(&job);

        let mut contents: Vec<String> = tree.files().iter().map(|file| tree.read(file)).collect();
        contents.sort();
        assert_eq!(contents, ["0", "1", "2", "3", "4", "5", "6", "7"]);
    }
}

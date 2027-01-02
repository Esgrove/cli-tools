//! Transferring one file: rename or staged copy, verification, publishing, and removing the source of a move.
//!
//! [`start_file`] does everything up to the verification of a copy, and [`finish_file`] does the rest,
//! so the verification of one file can overlap the copy of the next.
//! The file operations go through a [`TransferBackend`], which tests replace to inject errors.
//! [`JobLocks`] keeps other tools away from the files in flight.

use std::cell::OnceCell;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use cli_tools_common::file_handling::{
    ChunkObserver, CopyOptions, CopyProgress, PipelineOptions, StagedCopy, read_file_unbuffered, remove_copied_source,
    stage_file_copy, stage_file_copy_pipelined,
};
use cli_tools_common::{
    OverwritePolicy, PathChange, PowerRequest, RegularFileIdentity, RenameOutcome, TargetReservations,
    paths_refer_to_same_entry, safe_rename,
};
use cli_tools_db::locks::{ActiveLockStore, FileLockGuard, LockInfo, normalize_lock_path};

use crate::conflict::{Conflict, ConflictDecision, ConflictFile, ConflictGate, free_numbered_path};
use crate::control::{JobControl, WakeRequest};
use crate::job::{FileOutcome, FileResult, Operation};
use crate::options::{ConflictPolicy, TransferOptions, VerifyMode};
use crate::planner::{FOLDER_LINK_REASON, PlannedFile, is_folder_link};
use crate::retry::{RetryPolicy, with_retries};

/// Files of at least this size are copied through the pipeline.
pub const DEFAULT_LARGE_FILE_SIZE: u64 = 16 * 1024 * 1024;

/// Size of the chunks for reading a file through the cache.
const READ_BUFFER_SIZE: usize = 1024 * 1024;

/// Chunks of at least this size are hashed on several threads, below it one thread is faster.
const PARALLEL_HASH_SIZE: usize = 256 * 1024;

/// Difference in seconds up to which modification times count as equal, the precision of FAT.
const TIME_PRECISION: Duration = Duration::from_secs(2);

/// Name of this tool in the lock database.
const TOOL_NAME: &str = "filemove";

/// Everything the files of one job share.
pub struct TransferContext<'a> {
    /// Whether the sources are removed.
    pub operation: Operation,
    /// Pause, stop, and the current options.
    pub control: &'a JobControl,
    /// Decides about existing targets.
    pub conflicts: &'a ConflictGate<'a>,
    /// Targets that belong to other files of the job.
    pub reservations: &'a Mutex<TargetReservations>,
    /// The file operations.
    pub backend: &'a dyn TransferBackend,
    /// How transient errors are repeated.
    pub retry: &'a RetryPolicy,
    /// Whether the job continues after a crash, so some targets may already be complete.
    pub resumed: bool,
}

/// The file operations of the operating system.
#[derive(Debug, Clone, Copy)]
pub struct SystemBackend {
    /// Files of at least this size are copied through the pipeline.
    pub large_file_size: u64,
    /// Buffers of the pipeline.
    pub pipeline: PipelineOptions,
}

/// A copy that is complete but not verified and published.
#[derive(Debug)]
pub struct StagedFile {
    /// The planned file.
    source: PathBuf,
    /// Size of the source when it was planned.
    size: u64,
    /// Modification time of the source, which the copy keeps.
    modified: Option<SystemTime>,
    /// Where the copy goes, which differs from the plan when both files are kept.
    target: PathBuf,
    /// Whether an existing target is replaced.
    policy: OverwritePolicy,
    /// The complete copy.
    copy: StagedCopy,
    /// Hash of the source, when the copy is verified with it.
    hash: Option<blake3::Hash>,
    /// The options the file was copied with.
    options: TransferOptions,
}

/// What became of one file.
#[derive(Debug)]
pub struct TransferredFile {
    /// The outcome with the final paths.
    pub result: FileResult,
    /// The changes to report to the filefind index, in order.
    pub changes: Vec<PathChange>,
    /// Whether the target drive is full, so no other file will fit either.
    pub is_drive_full: bool,
}

/// Locks files in the database that all cli-tools share.
#[derive(Debug)]
pub struct JobLocks {
    /// The lock database, or `None` when locking is disabled.
    store: Option<ActiveLockStore>,
}

/// The locks of a batch of files.
#[derive(Debug)]
pub struct LockedBatch {
    /// Releases the locks when it is dropped, or `None` when locking is disabled.
    guard: Option<FileLockGuard>,
    /// For each file, why it cannot be transferred, or `None` when it is locked for this job.
    pub refused: Vec<Option<String>>,
}

/// The operations of the operating system that a transfer needs.
pub trait TransferBackend: Send + Sync {
    /// Rename a file on its volume.
    ///
    /// # Errors
    /// Returns `CrossesDevices` when the target is on another volume, or any I/O error.
    fn rename(&self, source: &Path, target: &Path, policy: OverwritePolicy) -> io::Result<RenameOutcome>;

    /// Copy a file next to its target, and show every chunk of the source to `observe` when it is given.
    ///
    /// # Errors
    /// Returns `Interrupted` when `progress` stopped the copy, or any I/O error.
    fn stage(
        &self,
        source: &Path,
        target: &Path,
        options: CopyOptions,
        observe: Option<ChunkObserver<'_>>,
        progress: CopyProgress<'_>,
    ) -> io::Result<StagedCopy>;

    /// Read a finished copy from the drive. `observe` stops the read by returning false.
    ///
    /// # Errors
    /// Returns `Interrupted` when `observe` stopped the read, or any I/O error.
    fn read_back(&self, path: &Path, observe: &mut dyn FnMut(&[u8]) -> bool) -> io::Result<u64>;

    /// Remove the source of a move if it still is the file that was copied.
    ///
    /// # Errors
    /// Returns `InvalidInput` when the source changed, or any I/O error.
    fn remove_source(&self, source: &Path, identity: Option<RegularFileIdentity>) -> io::Result<()>;

    /// A request that keeps the computer awake while a job works, or `None` when it may go to sleep.
    ///
    /// # Errors
    /// Returns an error if the operating system refuses the request.
    fn wake_request(&self) -> io::Result<Option<Box<dyn WakeRequest>>> {
        Ok(None)
    }
}

/// Receives the progress of one file.
pub trait FileProgress: Sync {
    /// This many more bytes were copied.
    fn advance(&self, bytes: u64);

    /// The copy starts over, so the bytes reported for this file no longer count.
    fn restart(&self);

    /// The copy is complete and is being compared with its source.
    fn verifying(&self);

    /// An operation failed and is repeated after the delay.
    fn retrying(&self, error: &io::Error, delay: Duration);
}

/// Where a file goes.
struct Destination {
    /// Path of the file there.
    target: PathBuf,
    /// Whether a file at the path is replaced.
    policy: OverwritePolicy,
}

/// Result of [`start_file`].
#[derive(Debug)]
pub enum StartedFile {
    /// The file needs nothing more.
    Done(TransferredFile),
    /// The copy has to be passed to [`finish_file`].
    Staged(Box<StagedFile>),
    /// The job was cancelled, and the file is as it was before.
    Stopped,
}

impl Default for SystemBackend {
    fn default() -> Self {
        Self {
            large_file_size: DEFAULT_LARGE_FILE_SIZE,
            pipeline: PipelineOptions::default(),
        }
    }
}

impl TransferBackend for SystemBackend {
    fn rename(&self, source: &Path, target: &Path, policy: OverwritePolicy) -> io::Result<RenameOutcome> {
        safe_rename(source, target, policy)
    }

    fn stage(
        &self,
        source: &Path,
        target: &Path,
        options: CopyOptions,
        observe: Option<ChunkObserver<'_>>,
        progress: CopyProgress<'_>,
    ) -> io::Result<StagedCopy> {
        let metadata = fs::symlink_metadata(source)?;
        if metadata.is_file() && metadata.len() >= self.large_file_size {
            let mut ignore = |_: &[u8]| {};
            let observe = observe.unwrap_or(&mut ignore);
            return stage_file_copy_pipelined(source, target, options, self.pipeline, observe, progress);
        }
        let copy = stage_file_copy(source, target, options, Some(progress))?;
        // A link has no contents of its own, so its copy is never compared with a hash.
        if let Some(observe) = observe
            && copy.source_identity().is_some()
        {
            // A small file is still in the cache, so this does not reach the drive again.
            read_through_cache(source, observe)?;
        }
        Ok(copy)
    }

    fn read_back(&self, path: &Path, observe: &mut dyn FnMut(&[u8]) -> bool) -> io::Result<u64> {
        let size = fs::metadata(path)?.len();
        let buffer_size = usize::try_from(size)
            .unwrap_or(usize::MAX)
            .min(self.pipeline.buffer_size);
        read_file_unbuffered(path, buffer_size, observe)
    }

    fn remove_source(&self, source: &Path, identity: Option<RegularFileIdentity>) -> io::Result<()> {
        remove_copied_source(source, identity)
    }

    fn wake_request(&self) -> io::Result<Option<Box<dyn WakeRequest>>> {
        Ok(Some(Box::new(PowerRequest::new("Filemove is transferring files")?)))
    }
}

impl TransferredFile {
    /// A file with the given outcome and no change to report.
    const fn new(source: PathBuf, target: PathBuf, size: u64, outcome: FileOutcome) -> Self {
        Self {
            result: FileResult {
                source,
                target,
                size,
                outcome,
            },
            changes: Vec::new(),
            is_drive_full: false,
        }
    }

    /// A planned file that was not transferred.
    #[must_use]
    pub fn untouched(file: &PlannedFile, outcome: FileOutcome) -> Self {
        Self::new(file.source.clone(), file.target.clone(), file.size, outcome)
    }

    /// A file that failed with an I/O error.
    fn from_error(source: PathBuf, target: PathBuf, size: u64, error: &io::Error) -> Self {
        Self {
            is_drive_full: error.kind() == io::ErrorKind::StorageFull,
            ..Self::new(source, target, size, FileOutcome::Failed(error.to_string()))
        }
    }

    /// Report that the source of a published copy is gone.
    ///
    /// The move comes before the creation, so an indexed source keeps its entry,
    /// and the creation adds the target when the source was not indexed.
    fn report_move(&mut self) {
        let change = PathChange::moved_file(&self.result.source, &self.result.target);
        self.changes.insert(0, change);
    }
}

impl JobLocks {
    /// Use the lock database, or no locks when `store` is `None`.
    #[must_use]
    pub const fn new(store: Option<ActiveLockStore>) -> Self {
        Self { store }
    }

    /// Open the lock database shared by all tools, if it is enabled.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened.
    pub fn open_default() -> anyhow::Result<Self> {
        ActiveLockStore::open_default_optional(TOOL_NAME).map(Self::new)
    }

    /// Whether any tool holds a file inside `directory`.
    ///
    /// # Errors
    /// Returns an error if the lock database fails.
    pub fn is_any_locked_below(&self, directory: &Path) -> anyhow::Result<bool> {
        let Some(store) = &self.store else {
            return Ok(false);
        };
        let locks = store.list_live_locks()?;
        if locks.is_empty() {
            return Ok(false);
        }
        let directory = PathBuf::from(normalize_lock_path(directory));
        Ok(locks
            .iter()
            .any(|lock| Path::new(&lock.canonical_path).starts_with(&directory)))
    }

    /// A check whether anyone holds a path, this process included, for cleaning up after a crash.
    ///
    /// It reads the locks once, when it is asked for the first time.
    /// The locks of a process that crashed do not count, and a lock database that fails counts as a holder.
    pub fn usage_check(&self) -> impl Fn(&Path) -> bool {
        let locked = OnceCell::new();
        move |path| {
            let Some(store) = &self.store else {
                return false;
            };
            let locked = locked.get_or_init(|| {
                let locks = store.list_live_locks().ok()?;
                Some(
                    locks
                        .into_iter()
                        .map(|lock| lock.canonical_path)
                        .collect::<HashSet<_>>(),
                )
            });
            locked
                .as_ref()
                .is_none_or(|locked| !locked.is_empty() && locked.contains(&normalize_lock_path(path)))
        }
    }

    /// Lock the files that a batch changes: the targets, and the sources of a move.
    ///
    /// The source of a copy is only read, so several jobs can copy it at once.
    /// It is still refused when another tool or a move holds it.
    ///
    /// # Errors
    /// Returns an error if the lock database fails.
    pub fn acquire(&self, operation: Operation, files: &[PlannedFile]) -> anyhow::Result<LockedBatch> {
        let Some(store) = &self.store else {
            return Ok(LockedBatch {
                guard: None,
                refused: vec![None; files.len()],
            });
        };
        let groups: Vec<Vec<PathBuf>> = files
            .iter()
            .map(|file| {
                let source = (operation == Operation::Move).then(|| file.source.clone());
                // A duplicate gets another name, and the lock of its planned target belongs to the first file.
                let target = (!file.duplicate).then(|| file.target.clone());
                source.into_iter().chain(target).collect()
            })
            .collect();
        let batch = store.try_acquire_each(&groups, &operation.to_string())?;
        let mut refused: Vec<Option<String>> = batch
            .holders
            .iter()
            .map(|holder| holder.as_ref().map(describe_holder))
            .collect();
        if operation == Operation::Copy {
            for (file, refused) in files.iter().zip(&mut refused) {
                if refused.is_none() {
                    *refused = store.is_locked_by_other(&file.source)?.as_ref().map(describe_holder);
                }
            }
        }
        Ok(LockedBatch {
            guard: Some(batch.guard),
            refused,
        })
    }
}

impl LockedBatch {
    /// Check that the files are still locked for this job.
    ///
    /// The locks expire while the computer sleeps, and another tool may then have changed the files.
    fn check_held(&self) -> Result<(), String> {
        match self.guard.as_ref().map_or(Ok(true), FileLockGuard::is_held) {
            Ok(true) => Ok(()),
            Ok(false) => Err("The lock on the file was lost, so another tool may have changed it".to_string()),
            Err(error) => Err(format!("The lock on the file could not be checked: {error:#}")),
        }
    }
}

impl Destination {
    /// Create a destination.
    const fn new(target: PathBuf, policy: OverwritePolicy) -> Self {
        Self { target, policy }
    }
}

/// Rename a file, or copy it next to its target.
///
/// Nothing visible changed yet when the result is [`StartedFile::Staged`].
pub fn start_file(
    file: &PlannedFile,
    context: &TransferContext<'_>,
    locks: &LockedBatch,
    progress: &dyn FileProgress,
) -> StartedFile {
    let options = context.control.options();
    let done = |outcome| StartedFile::Done(TransferredFile::untouched(file, outcome));
    if context.resumed
        && let Some(finished) = finish_interrupted_file(file, context, locks)
    {
        return finished;
    }
    let Destination { target, policy } = match choose_target(file, context, options) {
        Ok(chosen) => chosen,
        Err(Some(outcome)) => return done(outcome),
        Err(None) => return StartedFile::Stopped,
    };
    if !context.control.checkpoint() {
        return StartedFile::Stopped;
    }

    if context.operation == Operation::Move && file.can_rename {
        if let Err(reason) = locks.check_held() {
            return done(FileOutcome::Failed(reason));
        }
        let renamed = repeat(context, progress, || {
            with_parent_directory(&target, || context.backend.rename(&file.source, &target, policy))
        });
        match renamed {
            Ok(RenameOutcome::Renamed | RenameOutcome::CaseRenamed) => {
                let changes = vec![PathChange::moved_file(&file.source, &target)];
                return StartedFile::Done(TransferredFile {
                    changes,
                    ..TransferredFile::new(file.source.clone(), target, file.size, FileOutcome::Renamed)
                });
            }
            Ok(RenameOutcome::Unchanged | RenameOutcome::SkippedExisting) => {
                return done(FileOutcome::Skipped("The target already exists".to_string()));
            }
            Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                // The planner let the link through, since a rename would have kept it.
                if is_folder_link(&file.source) {
                    return done(FileOutcome::Failed(FOLDER_LINK_REASON.to_string()));
                }
            }
            Err(error) => return failed_or_stopped(file, target, context, &error),
        }
    }

    let verify_hash = options.verify == VerifyMode::Hash;
    // A copy that is read back has to be on the drive, and so has every copy whose source is removed.
    let copy_options = CopyOptions::new(policy)
        .with_flush(verify_hash || context.operation == Operation::Move)
        .with_move(context.operation == Operation::Move)
        .with_streams(options.streams);
    let staged = repeat(context, progress, || {
        with_parent_directory(&target, || {
            progress.restart();
            let mut hasher = blake3::Hasher::new();
            let mut observe = |chunk: &[u8]| update_hash(&mut hasher, chunk);
            let copy = context.backend.stage(
                &file.source,
                &target,
                copy_options,
                verify_hash.then_some(&mut observe as ChunkObserver<'_>),
                &|bytes| {
                    progress.advance(bytes);
                    context.control.checkpoint()
                },
            )?;
            Ok((copy, verify_hash.then(|| hasher.finalize())))
        })
    });
    match staged {
        Ok((copy, hash)) => StartedFile::Staged(Box::new(StagedFile {
            source: file.source.clone(),
            size: file.size,
            modified: file.modified,
            target,
            policy,
            copy,
            hash,
            options,
        })),
        Err(error) => failed_or_stopped(file, target, context, &error),
    }
}

/// Verify a copy, publish it, and remove the source of a move.
///
/// Returns `None` when the job was cancelled. The copy is removed then and the source is kept.
pub fn finish_file(
    staged: StagedFile,
    context: &TransferContext<'_>,
    locks: &LockedBatch,
    progress: &dyn FileProgress,
) -> Option<TransferredFile> {
    let StagedFile {
        source,
        size,
        modified,
        target,
        policy,
        mut copy,
        hash,
        options,
    } = staged;
    let failed = |copy: StagedCopy, reason: String| {
        let outcome = FileOutcome::Failed(discard_copy(copy, reason));
        Some(TransferredFile::new(source.clone(), target.clone(), size, outcome))
    };

    // A symbolic link has no contents of its own to compare.
    let verified = options.verify != VerifyMode::None && copy.source_identity().is_some();
    if verified {
        progress.verifying();
        match repeat(context, progress, || copy_matches(&copy, hash, context)) {
            Ok(true) => {}
            Ok(false) => return failed(copy, "The copy differs from its source".to_string()),
            Err(_) if !context.control.checkpoint() => return None,
            Err(error) => return failed(copy, format!("The copy could not be verified: {error}")),
        }
    }
    let identity = copy.source_identity();
    let renamed = repeat(context, progress, || {
        // Another tool may take the file while this one waits for its next attempt.
        locks.check_held().map_err(io::Error::other)?;
        copy.try_publish(policy)
    });
    match renamed {
        Ok(_) => {}
        Err(_) if !context.control.checkpoint() => return None,
        Err(error) => {
            let error = io::Error::new(error.kind(), discard_copy(copy, error.to_string()));
            return Some(TransferredFile::from_error(source, target, size, &error));
        }
    }
    let created = PathChange::created_file(&target, size, modified);
    let mut published = TransferredFile {
        changes: vec![created],
        ..TransferredFile::new(source, target, size, FileOutcome::Copied { verified })
    };
    if context.operation == Operation::Move {
        let removed = locks.check_held().and_then(|()| {
            repeat(context, progress, || {
                context.backend.remove_source(&published.result.source, identity)
            })
            .map_err(|error| error.to_string())
        });
        match removed {
            Ok(()) => published.report_move(),
            Err(reason) => {
                published.result.outcome = FileOutcome::Failed(format!(
                    "The copy is complete, but the source could not be removed: {reason}"
                ));
            }
        }
    }
    Some(published)
}

/// Finish a file whose copy was published before a crash, or return `None` when it has to be transferred.
fn finish_interrupted_file(
    file: &PlannedFile,
    context: &TransferContext<'_>,
    locks: &LockedBatch,
) -> Option<StartedFile> {
    let target = fs::symlink_metadata(&file.target).ok().filter(fs::Metadata::is_file)?;
    let same_time = match (file.modified, target.modified().ok()) {
        (Some(source), Some(target)) => {
            source.duration_since(target).unwrap_or_else(|error| error.duration()) <= TIME_PRECISION
        }
        _ => false,
    };
    if !same_time || target.len() != file.size || paths_refer_to_same_entry(&file.source, &file.target) {
        return None;
    }
    let hash_of = |path: &Path| {
        let mut hasher = blake3::Hasher::new();
        context
            .backend
            .read_back(path, &mut |chunk| {
                update_hash(&mut hasher, chunk);
                context.control.checkpoint()
            })
            .map(|_| hasher.finalize())
    };
    let identity = RegularFileIdentity::capture(&file.source).ok()?;
    if hash_of(&file.source).ok()? != hash_of(&file.target).ok()? {
        return None;
    }
    let mut finished = TransferredFile {
        changes: vec![PathChange::created_file(&file.target, file.size, file.modified)],
        ..TransferredFile::untouched(file, FileOutcome::Copied { verified: true })
    };
    if context.operation == Operation::Move {
        if let Err(reason) = locks.check_held() {
            return Some(StartedFile::Done(TransferredFile::untouched(
                file,
                FileOutcome::Failed(reason),
            )));
        }
        if let Err(error) = context.backend.remove_source(&file.source, Some(identity)) {
            return Some(StartedFile::Done(TransferredFile::from_error(
                file.source.clone(),
                file.target.clone(),
                file.size,
                &error,
            )));
        }
        finished.report_move();
    }
    Some(StartedFile::Done(finished))
}

/// Decide where a file goes and whether it may replace something there.
///
/// Returns the outcome of the file when it is not transferred, or no outcome when the job stops first.
fn choose_target(
    file: &PlannedFile,
    context: &TransferContext<'_>,
    options: TransferOptions,
) -> Result<Destination, Option<FileOutcome>> {
    let untransferred = |outcome| Err(Some(outcome));
    let policy = options.effective_conflict();
    if file.duplicate {
        // Replacing a file this job just transferred would lose it, so only skipping is an alternative to a new name.
        return if policy == ConflictPolicy::Skip {
            untransferred(FileOutcome::Skipped(
                "Another file of the job has the same target".to_string(),
            ))
        } else {
            keep_both(file, context).or_else(untransferred)
        };
    }
    let Ok(metadata) = fs::symlink_metadata(&file.target) else {
        // The operation itself reports any other problem with the target.
        return Ok(Destination::new(file.target.clone(), OverwritePolicy::Error));
    };
    if paths_refer_to_same_entry(&file.source, &file.target) {
        return untransferred(FileOutcome::Skipped("Already in the target directory".to_string()));
    }
    if metadata.is_dir() {
        return untransferred(FileOutcome::Failed("A directory has the same name".to_string()));
    }
    let conflict = Conflict {
        source: ConflictFile {
            path: file.source.clone(),
            size: file.size,
            modified: file.modified,
        },
        target: ConflictFile {
            path: file.target.clone(),
            size: metadata.len(),
            modified: metadata.modified().ok(),
        },
    };
    match context.conflicts.decide(policy, &conflict) {
        ConflictDecision::Skip => untransferred(FileOutcome::Skipped("The target already exists".to_string())),
        ConflictDecision::Overwrite => Ok(Destination::new(file.target.clone(), OverwritePolicy::Overwrite)),
        ConflictDecision::Rename => keep_both(file, context).or_else(untransferred),
        ConflictDecision::Stop => Err(None),
    }
}

/// Reserve a new name for a file whose target is taken.
fn keep_both(file: &PlannedFile, context: &TransferContext<'_>) -> Result<Destination, FileOutcome> {
    let mut reservations = context.reservations.lock().unwrap_or_else(PoisonError::into_inner);
    free_numbered_path(&file.target, false, |path| {
        !reservations.contains(path) && fs::symlink_metadata(path).is_err() && reservations.reserve(path)
    })
    .map(|path| Destination::new(path, OverwritePolicy::Error))
    .ok_or_else(|| FileOutcome::Failed("No free name is left for the file".to_string()))
}

/// Remove a copy that is not published, and name its temporary file in the reason when that stays behind.
fn discard_copy(copy: StagedCopy, reason: String) -> String {
    match copy.discard() {
        Some(path) => format!("{reason}. The temporary copy could not be removed: {}", path.display()),
        None => reason,
    }
}

/// Whether a staged copy has the size of its source, and its hash when there is one.
fn copy_matches(copy: &StagedCopy, hash: Option<blake3::Hash>, context: &TransferContext<'_>) -> io::Result<bool> {
    let Some(hash) = hash else {
        return Ok(fs::metadata(copy.path())?.len() == copy.bytes());
    };
    let mut hasher = blake3::Hasher::new();
    let size = context.backend.read_back(copy.path(), &mut |chunk| {
        update_hash(&mut hasher, chunk);
        context.control.checkpoint()
    })?;
    Ok(size == copy.bytes() && hasher.finalize() == hash)
}

/// Run an operation again after transient errors, unless the job is cancelled.
fn repeat<T>(
    context: &TransferContext<'_>,
    progress: &dyn FileProgress,
    operation: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let wait = |error: &io::Error, delay| {
        progress.retrying(error, delay);
        context.control.sleep(delay)
    };
    with_retries(context.retry, wait, operation)
}

/// Run an operation, and once more after creating the directory of `target` when that is what was missing.
fn with_parent_directory<T>(target: &Path, mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    match operation() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => match target.parent() {
            Some(parent) => {
                // Another worker may have created it since, so a directory that exists by now is no reason to give up.
                fs::create_dir_all(parent)?;
                operation()
            }
            None => Err(error),
        },
        result => result,
    }
}

/// The result of a file whose operation failed, which is no failure when the job was cancelled.
fn failed_or_stopped(
    file: &PlannedFile,
    target: PathBuf,
    context: &TransferContext<'_>,
    error: &io::Error,
) -> StartedFile {
    if context.control.checkpoint() {
        StartedFile::Done(TransferredFile::from_error(
            file.source.clone(),
            target,
            file.size,
            error,
        ))
    } else {
        StartedFile::Stopped
    }
}

/// Show the contents of a file to `observe` in chunks.
fn read_through_cache(path: &Path, observe: ChunkObserver<'_>) -> io::Result<()> {
    let mut file = fs::File::open(path)?;
    let mut buffer = vec![0; READ_BUFFER_SIZE];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(length) => observe(buffer.get(..length).unwrap_or_default()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Add a chunk to a hash.
fn update_hash(hasher: &mut blake3::Hasher, chunk: &[u8]) {
    if chunk.len() >= PARALLEL_HASH_SIZE {
        hasher.update_rayon(chunk);
    } else {
        hasher.update(chunk);
    }
}

/// Text that names the holder of a lock.
fn describe_holder(holder: &LockInfo) -> String {
    format!("In use by {} ({})", holder.tool, holder.operation)
}

#[cfg(test)]
mod test_transfer_file {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::conflict::SkipConflicts;

    /// What a [`FaultyBackend`] does wrong.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Fault {
        None,
        /// The drive stores other bytes than it was given.
        CorruptCopy,
        /// The first attempts to copy lose the network.
        LostNetwork(usize),
        /// The target drive is full.
        FullDrive,
        /// The source cannot be removed.
        KeepSource,
        /// The file cannot be renamed, although it stays on its volume.
        RefusedRename,
        /// The copy cannot be read back.
        UnreadableCopy,
    }

    /// The real file operations with one fault, on two volumes.
    struct FaultyBackend {
        fault: Fault,
        stage_calls: AtomicUsize,
    }

    /// Counts what is reported for a file.
    #[derive(Default)]
    struct RecordedProgress {
        bytes: Mutex<u64>,
        verified: AtomicUsize,
        retries: AtomicUsize,
    }

    /// Cancels the job when the comparison of a copy starts.
    struct CancelsVerifying<'control>(&'control JobControl);

    impl FaultyBackend {
        fn new(fault: Fault) -> Self {
            Self {
                fault,
                stage_calls: AtomicUsize::new(0),
            }
        }
    }

    impl TransferBackend for FaultyBackend {
        fn rename(&self, _: &Path, _: &Path, _: OverwritePolicy) -> io::Result<RenameOutcome> {
            Err(match self.fault {
                Fault::RefusedRename => io::ErrorKind::PermissionDenied.into(),
                _ => io::ErrorKind::CrossesDevices.into(),
            })
        }

        fn stage(
            &self,
            source: &Path,
            target: &Path,
            options: CopyOptions,
            observe: Option<ChunkObserver<'_>>,
            progress: CopyProgress<'_>,
        ) -> io::Result<StagedCopy> {
            let call = self.stage_calls.fetch_add(1, Ordering::Relaxed);
            let copy = SystemBackend::default().stage(source, target, options, observe, progress)?;
            match self.fault {
                Fault::LostNetwork(failures) if call < failures => Err(io::ErrorKind::ConnectionReset.into()),
                Fault::FullDrive => Err(io::ErrorKind::StorageFull.into()),
                Fault::CorruptCopy => {
                    let mut bytes = fs::read(copy.path())?;
                    bytes[0] ^= 1;
                    fs::write(copy.path(), bytes)?;
                    Ok(copy)
                }
                _ => Ok(copy),
            }
        }

        fn read_back(&self, path: &Path, observe: &mut dyn FnMut(&[u8]) -> bool) -> io::Result<u64> {
            if self.fault == Fault::UnreadableCopy {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            SystemBackend::default().read_back(path, observe)
        }

        fn remove_source(&self, source: &Path, identity: Option<RegularFileIdentity>) -> io::Result<()> {
            if self.fault == Fault::KeepSource {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            SystemBackend::default().remove_source(source, identity)
        }
    }

    impl FileProgress for RecordedProgress {
        fn advance(&self, bytes: u64) {
            *self.bytes.lock().unwrap() += bytes;
        }

        fn restart(&self) {
            *self.bytes.lock().unwrap() = 0;
        }

        fn verifying(&self) {
            self.verified.fetch_add(1, Ordering::Relaxed);
        }

        fn retrying(&self, _: &io::Error, _: Duration) {
            self.retries.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl FileProgress for CancelsVerifying<'_> {
        fn advance(&self, _: u64) {}
        fn restart(&self) {}
        fn verifying(&self) {
            self.0.cancel();
        }
        fn retrying(&self, _: &io::Error, _: Duration) {}
    }

    fn planned(tree: &TempTree, source: &str, target: &str) -> PlannedFile {
        let source = tree.join(source);
        let metadata = fs::metadata(&source).unwrap();
        PlannedFile {
            size: metadata.len(),
            modified: metadata.modified().ok(),
            source,
            target: tree.join(target),
            can_rename: false,
            duplicate: false,
        }
    }

    fn options(verify: VerifyMode, conflict: ConflictPolicy) -> TransferOptions {
        TransferOptions {
            verify,
            conflict,
            ..TransferOptions::default()
        }
    }

    /// Transfer one file from start to end.
    fn run_with(
        file: &PlannedFile,
        operation: Operation,
        backend: &dyn TransferBackend,
        control: &JobControl,
        progress: &dyn FileProgress,
        resumed: bool,
    ) -> Option<TransferredFile> {
        let context = TransferContext {
            operation,
            control,
            conflicts: &ConflictGate::new(&SkipConflicts),
            reservations: &Mutex::new(TargetReservations::new()),
            backend,
            retry: &RetryPolicy {
                delays: vec![Duration::from_millis(1); 2],
            },
            resumed,
        };
        let locks = JobLocks::new(None)
            .acquire(operation, std::slice::from_ref(file))
            .unwrap();
        match start_file(file, &context, &locks, progress) {
            StartedFile::Done(done) => Some(done),
            StartedFile::Staged(staged) => finish_file(*staged, &context, &locks, progress),
            StartedFile::Stopped => None,
        }
    }

    fn run(file: &PlannedFile, operation: Operation, backend: &dyn TransferBackend) -> TransferredFile {
        let control = JobControl::new(options(VerifyMode::Hash, ConflictPolicy::Overwrite));
        run_with(file, operation, backend, &control, &RecordedProgress::default(), false).unwrap()
    }

    #[test]
    fn a_copy_is_verified_and_keeps_its_source() {
        let tree = TempTree::new();
        tree.file_with("from/clip.mkv", "contents");
        let file = planned(&tree, "from/clip.mkv", "to/deep/clip.mkv");
        let progress = RecordedProgress::default();
        let control = JobControl::new(options(VerifyMode::Hash, ConflictPolicy::Ask));

        let done = run_with(
            &file,
            Operation::Copy,
            &SystemBackend::default(),
            &control,
            &progress,
            false,
        )
        .unwrap();

        assert_eq!(done.result.outcome, FileOutcome::Copied { verified: true });
        assert_eq!(
            done.changes,
            [PathChange::created_file(&file.target, file.size, file.modified)]
        );
        assert_eq!(tree.files(), ["from/clip.mkv", "to/deep/clip.mkv"]);
        assert_eq!(tree.read("to/deep/clip.mkv"), "contents");
        assert_eq!(*progress.bytes.lock().unwrap(), 8);
        assert_eq!(progress.verified.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_large_file_goes_through_the_pipeline_with_the_same_result() {
        let tree = TempTree::new();
        let contents: Vec<u8> = (0..700_000_u32).map(|value| (value % 251) as u8).collect();
        tree.file_with("from/large.bin", &contents);
        let backend = SystemBackend {
            large_file_size: 1000,
            pipeline: PipelineOptions {
                buffer_size: 300_000,
                buffer_count: 2,
            },
        };
        let done = run(
            &planned(&tree, "from/large.bin", "to/large.bin"),
            Operation::Move,
            &backend,
        );
        assert_eq!(done.result.outcome, FileOutcome::Copied { verified: true });
        assert_eq!(fs::read(tree.join("to/large.bin")).unwrap(), contents);
        assert_eq!(tree.files(), ["to/large.bin"]);
    }

    #[test]
    fn a_move_across_volumes_removes_the_source_and_reports_the_change() {
        let tree = TempTree::new();
        tree.file_with("from/clip.mkv", "contents");
        let mut file = planned(&tree, "from/clip.mkv", "to/clip.mkv");
        // The rename fails since the volumes differ, whatever the plan expected.
        file.can_rename = true;
        for verify in [VerifyMode::None, VerifyMode::Size, VerifyMode::Hash] {
            tree.file_with("from/clip.mkv", "contents");
            let control = JobControl::new(options(verify, ConflictPolicy::Overwrite));
            let backend = FaultyBackend::new(Fault::None);
            let progress = RecordedProgress::default();
            let file = PlannedFile {
                modified: None,
                ..file.clone()
            };
            let done = run_with(&file, Operation::Move, &backend, &control, &progress, false).unwrap();
            let verified = verify != VerifyMode::None;
            assert_eq!(done.result.outcome, FileOutcome::Copied { verified });
            assert_eq!(
                done.changes,
                [
                    PathChange::moved_file(&file.source, &file.target),
                    PathChange::created_file(&file.target, file.size, file.modified)
                ]
            );
            assert_eq!(tree.files(), ["to/clip.mkv"]);
        }
    }

    #[test]
    fn a_move_across_volumes_removes_a_source_with_a_long_path() {
        let name = "Some.Television.Show.S01E01.The.Long.Episode.Title.1080p.WEB-DL.DDP5.1.H.265-GROUP.mkv";
        for length in [180, 246, 260, 300] {
            let tree = TempTree::new();
            let source = tree.file_with_path_length("from", name, length, "contents");
            let relative = source.strip_prefix(tree.path()).unwrap().to_str().unwrap();
            let file = planned(&tree, relative, &format!("to/{name}"));

            let done = run(&file, Operation::Move, &FaultyBackend::new(Fault::None));

            assert_eq!(done.result.outcome, FileOutcome::Copied { verified: true }, "{length}");
            assert_eq!(tree.files(), [format!("to/{name}")], "{length}");
        }
    }

    #[test]
    fn a_move_on_one_volume_is_a_rename() {
        let tree = TempTree::new();
        tree.file_with("from/clip.mkv", "contents");
        let mut file = planned(&tree, "from/clip.mkv", "to/clip.mkv");
        file.can_rename = true;
        let done = run(&file, Operation::Move, &SystemBackend::default());
        assert_eq!(done.result.outcome, FileOutcome::Renamed);
        assert_eq!(done.changes, [PathChange::moved_file(&file.source, &file.target)]);
        assert_eq!(tree.files(), ["to/clip.mkv"]);
    }

    #[test]
    fn a_mismatch_keeps_the_source_and_the_old_target() {
        for operation in [Operation::Copy, Operation::Move] {
            let tree = TempTree::new();
            tree.file_with("from/clip.mkv", "contents");
            tree.file_with("to/clip.mkv", "old");
            let backend = FaultyBackend::new(Fault::CorruptCopy);
            let done = run(&planned(&tree, "from/clip.mkv", "to/clip.mkv"), operation, &backend);
            assert!(matches!(done.result.outcome, FileOutcome::Failed(_)));
            assert_eq!(done.changes, Vec::new());
            assert_eq!(tree.files(), ["from/clip.mkv", "to/clip.mkv"]);
            assert_eq!(tree.read("from/clip.mkv"), "contents");
            assert_eq!(tree.read("to/clip.mkv"), "old");
        }
    }

    #[test]
    fn a_copy_that_cannot_be_read_back_is_a_failure() {
        let tree = TempTree::new();
        tree.file_with("from/clip.mkv", "contents");
        let file = planned(&tree, "from/clip.mkv", "to/clip.mkv");
        let done = run(&file, Operation::Move, &FaultyBackend::new(Fault::UnreadableCopy));
        let FileOutcome::Failed(reason) = done.result.outcome else {
            panic!("{:?}", done.result.outcome);
        };
        assert!(reason.contains("could not be verified"), "{reason}");
        assert_eq!(tree.files(), ["from/clip.mkv"]);
    }

    #[test]
    fn cancelling_during_the_verification_stops_the_file() {
        let tree = TempTree::new();
        tree.file_with("from/clip.mkv", "contents");
        let file = planned(&tree, "from/clip.mkv", "to/clip.mkv");
        let control = JobControl::new(options(VerifyMode::Hash, ConflictPolicy::Overwrite));
        let backend = FaultyBackend::new(Fault::None);
        let progress = CancelsVerifying(&control);
        let done = run_with(&file, Operation::Move, &backend, &control, &progress, false);
        assert!(done.is_none());
        assert_eq!(tree.files(), ["from/clip.mkv"]);
    }

    #[test]
    fn a_refused_rename_is_a_failure_and_no_reason_to_copy() {
        let tree = TempTree::new();
        tree.file_with("from/clip.mkv", "contents");
        let mut file = planned(&tree, "from/clip.mkv", "to/clip.mkv");
        file.can_rename = true;
        let backend = FaultyBackend::new(Fault::RefusedRename);
        let done = run(&file, Operation::Move, &backend);
        assert!(matches!(done.result.outcome, FileOutcome::Failed(_)));
        assert_eq!(backend.stage_calls.load(Ordering::Relaxed), 0);
        assert_eq!(tree.files(), ["from/clip.mkv"]);
    }

    #[test]
    fn a_transfer_can_keep_the_computer_awake() {
        assert!(SystemBackend::default().wake_request().unwrap().is_some());
    }

    #[test]
    fn a_lost_network_is_retried_and_counts_the_bytes_once() {
        let tree = TempTree::new();
        tree.dir("to");
        tree.file_with("from/clip.mkv", "contents");
        let file = planned(&tree, "from/clip.mkv", "to/clip.mkv");
        let control = JobControl::new(options(VerifyMode::Hash, ConflictPolicy::Ask));
        let progress = RecordedProgress::default();
        let backend = FaultyBackend::new(Fault::LostNetwork(2));

        let done = run_with(&file, Operation::Move, &backend, &control, &progress, false).unwrap();

        assert_eq!(done.result.outcome, FileOutcome::Copied { verified: true });
        assert_eq!(progress.retries.load(Ordering::Relaxed), 2);
        assert_eq!(*progress.bytes.lock().unwrap(), 8);
        assert_eq!(tree.files(), ["to/clip.mkv"]);
    }

    #[test]
    fn a_network_that_stays_away_fails_the_file_and_leaves_nothing() {
        let tree = TempTree::new();
        tree.dir("to");
        tree.file_with("from/clip.mkv", "contents");
        let backend = FaultyBackend::new(Fault::LostNetwork(100));
        let done = run(
            &planned(&tree, "from/clip.mkv", "to/clip.mkv"),
            Operation::Move,
            &backend,
        );
        assert!(matches!(done.result.outcome, FileOutcome::Failed(_)));
        assert!(!done.is_drive_full);
        assert_eq!(backend.stage_calls.load(Ordering::Relaxed), 3);
        assert_eq!(tree.files(), ["from/clip.mkv"]);
    }

    #[test]
    fn a_full_drive_is_told_apart_and_not_retried() {
        let tree = TempTree::new();
        tree.dir("to");
        tree.file_with("from/clip.mkv", "contents");
        let backend = FaultyBackend::new(Fault::FullDrive);
        let done = run(
            &planned(&tree, "from/clip.mkv", "to/clip.mkv"),
            Operation::Copy,
            &backend,
        );
        assert!(done.is_drive_full);
        assert_eq!(backend.stage_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_source_that_cannot_be_removed_is_a_failure_with_a_complete_copy() {
        let tree = TempTree::new();
        tree.file_with("from/clip.mkv", "contents");
        let backend = FaultyBackend::new(Fault::KeepSource);
        let file = planned(&tree, "from/clip.mkv", "to/clip.mkv");
        let done = run(&file, Operation::Move, &backend);
        assert!(matches!(done.result.outcome, FileOutcome::Failed(_)));
        assert_eq!(
            done.changes,
            [PathChange::created_file(&file.target, file.size, file.modified)]
        );
        assert_eq!(tree.files(), ["from/clip.mkv", "to/clip.mkv"]);
    }

    #[test]
    fn existing_targets_follow_the_policy() {
        for (policy, expected_files, expected_target) in [
            (ConflictPolicy::Skip, vec!["from/clip.mkv", "to/clip.mkv"], "old"),
            (ConflictPolicy::Ask, vec!["from/clip.mkv", "to/clip.mkv"], "old"),
            (ConflictPolicy::Overwrite, vec!["to/clip.mkv"], "new"),
            (ConflictPolicy::Rename, vec!["to/clip (2).mkv", "to/clip.mkv"], "old"),
        ] {
            for can_rename in [false, true] {
                let tree = TempTree::new();
                tree.file_with("from/clip.mkv", "new");
                tree.file_with("to/clip.mkv", "old");
                let mut file = planned(&tree, "from/clip.mkv", "to/clip.mkv");
                file.can_rename = can_rename;
                let control = JobControl::new(options(VerifyMode::Hash, policy));
                let progress = RecordedProgress::default();
                let backend = SystemBackend::default();
                run_with(&file, Operation::Move, &backend, &control, &progress, false).unwrap();
                assert_eq!(tree.files(), expected_files, "{policy} {can_rename}");
                assert_eq!(tree.read("to/clip.mkv"), expected_target, "{policy} {can_rename}");
            }
        }
    }

    #[test]
    fn a_move_replaces_a_link_to_its_source() {
        let tree = TempTree::new();
        tree.file_with("from/clip.mkv", "content");
        let Some(target) = tree.try_symlink("from/clip.mkv", "to/clip.mkv") else {
            return;
        };
        let file = planned(&tree, "from/clip.mkv", "to/clip.mkv");
        let control = JobControl::new(options(VerifyMode::Hash, ConflictPolicy::Overwrite));
        let progress = RecordedProgress::default();
        let backend = FaultyBackend::new(Fault::None);

        let done = run_with(&file, Operation::Move, &backend, &control, &progress, false).unwrap();

        assert_eq!(done.result.outcome, FileOutcome::Copied { verified: true });
        assert!(fs::symlink_metadata(target).unwrap().is_file());
        assert_eq!(tree.read("to/clip.mkv"), "content");
        assert_eq!(tree.files(), ["to/clip.mkv"]);
    }

    /// Transfer a link as a copy and as a move, and return the tree of each with the path of its target.
    ///
    /// The plan rules out a rename, as it does for a move across volumes.
    /// Returns nothing when the process may not create links.
    fn transfer_link(link_target: &str) -> Vec<(Operation, TempTree, PathBuf)> {
        let mut transferred = Vec::new();
        for operation in [Operation::Copy, Operation::Move] {
            let tree = TempTree::with_entries(&["real/inner.txt", "from/", "to/"]);
            tree.file_with("real/clip.mkv", "contents");
            let Some(source) = tree.try_symlink(link_target, "from/link") else {
                return Vec::new();
            };
            let metadata = fs::symlink_metadata(&source).unwrap();
            let file = PlannedFile {
                size: metadata.len(),
                modified: metadata.modified().ok(),
                source,
                target: tree.join("to/link"),
                can_rename: false,
                duplicate: false,
            };

            let done = run(&file, operation, &SystemBackend::default());

            assert_eq!(
                done.result.outcome,
                FileOutcome::Copied { verified: false },
                "{operation}"
            );
            assert_eq!(
                fs::symlink_metadata(&file.source).is_ok(),
                operation == Operation::Copy,
                "{operation}"
            );
            let names: Vec<_> = fs::read_dir(tree.join("to"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(names, ["link"], "{operation}");
            assert_eq!(tree.read("real/clip.mkv"), "contents", "{operation}");
            assert!(tree.exists("real/inner.txt"), "{operation}");
            transferred.push((operation, tree, file.target));
        }
        transferred
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_directory_stays_a_link_with_hash_verification() {
        for (operation, _tree, target) in transfer_link("real") {
            assert_eq!(fs::read_link(target).unwrap(), Path::new("../real"), "{operation}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_stays_a_link_with_hash_verification() {
        for (operation, _tree, target) in transfer_link("gone.mkv") {
            assert_eq!(fs::read_link(target).unwrap(), Path::new("../gone.mkv"), "{operation}");
        }
    }

    #[test]
    fn a_link_to_a_file_is_transferred_with_hash_verification() {
        for (operation, tree, target) in transfer_link("real/clip.mkv") {
            assert_eq!(tree.read("to/link"), "contents", "{operation}");
            // Windows copies the file behind the link, since creating links needs extra privileges there.
            assert_eq!(
                fs::symlink_metadata(target).unwrap().is_symlink(),
                cfg!(unix),
                "{operation}"
            );
        }
    }

    #[test]
    fn a_duplicate_never_replaces_the_first_file() {
        let tree = TempTree::new();
        tree.file_with("two/clip.mkv", "second");
        tree.file_with("to/clip.mkv", "first");
        let mut file = planned(&tree, "two/clip.mkv", "to/clip.mkv");
        file.duplicate = true;
        let done = run(&file, Operation::Move, &SystemBackend::default());
        assert_eq!(done.result.target, tree.join("to/clip (2).mkv"));
        assert_eq!(tree.read("to/clip.mkv"), "first");
        assert_eq!(tree.read("to/clip (2).mkv"), "second");
    }

    #[test]
    fn a_directory_in_the_way_fails_the_file() {
        let tree = TempTree::with_entries(&["from/clip.mkv", "to/clip.mkv/inside.txt"]);
        let file = planned(&tree, "from/clip.mkv", "to/clip.mkv");
        let done = run(&file, Operation::Move, &SystemBackend::default());
        assert!(matches!(done.result.outcome, FileOutcome::Failed(_)));
        assert_eq!(tree.files(), ["from/clip.mkv", "to/clip.mkv/inside.txt"]);
    }

    #[test]
    fn a_cancelled_job_leaves_the_file_as_it_was() {
        let tree = TempTree::new();
        tree.file_with("from/clip.mkv", "contents");
        let file = planned(&tree, "from/clip.mkv", "to/clip.mkv");
        let control = JobControl::new(options(VerifyMode::Hash, ConflictPolicy::Ask));
        control.cancel();
        let progress = RecordedProgress::default();
        let done = run_with(
            &file,
            Operation::Move,
            &SystemBackend::default(),
            &control,
            &progress,
            false,
        );
        assert!(done.is_none());
        assert_eq!(tree.files(), ["from/clip.mkv"]);
    }

    #[test]
    fn a_resumed_job_finishes_a_copy_that_was_published_before_the_crash() {
        for (operation, expected) in [
            (Operation::Copy, vec!["from/clip.mkv", "to/clip.mkv"]),
            (Operation::Move, vec!["to/clip.mkv"]),
        ] {
            let tree = TempTree::new();
            tree.file_with("from/clip.mkv", "contents");
            let file = planned(&tree, "from/clip.mkv", "to/clip.mkv");
            let control = JobControl::new(options(VerifyMode::Hash, ConflictPolicy::Skip));
            let progress = RecordedProgress::default();
            let backend = SystemBackend::default();
            run_with(&file, Operation::Copy, &backend, &control, &progress, false).unwrap();

            let done = run_with(&file, operation, &backend, &control, &progress, true).unwrap();

            assert_eq!(done.result.outcome, FileOutcome::Copied { verified: true });
            let created = PathChange::created_file(&file.target, file.size, file.modified);
            assert_eq!(done.changes.last(), Some(&created));
            assert_eq!(done.changes.len(), if operation == Operation::Move { 2 } else { 1 });
            assert_eq!(tree.files(), expected);
        }
    }

    #[test]
    fn a_resumed_job_does_not_take_another_file_for_its_copy() {
        let tree = TempTree::new();
        tree.file_with("from/clip.mkv", "contents");
        tree.file_with("to/clip.mkv", "CONTENTS");
        let file = planned(&tree, "from/clip.mkv", "to/clip.mkv");
        let times = fs::FileTimes::new().set_modified(file.modified.unwrap());
        let target = fs::OpenOptions::new().write(true).open(&file.target).unwrap();
        target.set_times(times).unwrap();
        drop(target);
        let control = JobControl::new(options(VerifyMode::Hash, ConflictPolicy::Skip));
        let progress = RecordedProgress::default();
        let backend = SystemBackend::default();
        let done = run_with(&file, Operation::Move, &backend, &control, &progress, true).unwrap();
        assert!(matches!(done.result.outcome, FileOutcome::Skipped(_)));
        assert_eq!(tree.files(), ["from/clip.mkv", "to/clip.mkv"]);
    }
}

#[cfg(test)]
mod test_job_locks {
    use cli_tools_common::test_support::TempTree;
    use cli_tools_db::locks::AcquireOutcome;

    use crate::conflict::SkipConflicts;

    use super::*;

    struct NoProgress;

    impl FileProgress for NoProgress {
        fn advance(&self, _: u64) {}
        fn restart(&self) {}
        fn verifying(&self) {}
        fn retrying(&self, _: &io::Error, _: Duration) {}
    }

    fn planned(tree: &TempTree, name: &str) -> PlannedFile {
        PlannedFile {
            source: tree.file(&format!("from/{name}")),
            target: tree.join("to").join(name),
            size: 0,
            modified: None,
            can_rename: false,
            duplicate: false,
        }
    }

    fn store(tree: &TempTree, tool: &str) -> ActiveLockStore {
        ActiveLockStore::open_at(tree.join("locks.redb"), tool).unwrap()
    }

    #[test]
    fn a_file_held_by_another_tool_is_refused_and_the_rest_is_locked() {
        for operation in [Operation::Copy, Operation::Move] {
            let tree = TempTree::new();
            let files = [planned(&tree, "busy.mkv"), planned(&tree, "free.mkv")];
            let other = store(&tree, "vconvert");
            let AcquireOutcome::Acquired(_guard) = other.try_acquire(&[files[0].source.clone()], "convert").unwrap()
            else {
                unreachable!("nothing else holds the file");
            };
            let locks = JobLocks::new(Some(store(&tree, "filemove")));

            let batch = locks.acquire(operation, &files).unwrap();

            assert_eq!(batch.refused, [Some("In use by vconvert (convert)".to_string()), None]);
            assert!(other.is_locked_by_other(&files[1].target).unwrap().is_some());
            let locks_source = operation == Operation::Move;
            assert_eq!(
                other.is_locked_by_other(&files[1].source).unwrap().is_some(),
                locks_source
            );
            drop(batch);
            assert!(other.is_locked_by_other(&files[1].target).unwrap().is_none());
        }
    }

    #[test]
    fn the_usage_check_counts_the_locks_of_every_holder() {
        let tree = TempTree::new();
        let files = ["own.mkv", "other.mkv", "free.mkv"].map(|name| planned(&tree, name));
        let locks = JobLocks::new(Some(store(&tree, "filemove")));
        let _own = locks.acquire(Operation::Copy, &files[..1]).unwrap();
        let other = JobLocks::new(Some(store(&tree, "other")));
        let _other = other.acquire(Operation::Copy, &files[1..2]).unwrap();

        let is_in_use = locks.usage_check();

        assert_eq!(
            files.each_ref().map(|file| is_in_use(&file.target)),
            [true, true, false]
        );
        assert!(!JobLocks::new(None).usage_check()(&files[0].target));
    }

    #[test]
    fn two_jobs_can_copy_one_source_and_a_move_of_it_is_seen() {
        let tree = TempTree::new();
        let first = planned(&tree, "clip.mkv");
        let second = PlannedFile {
            target: tree.join("elsewhere/clip.mkv"),
            ..first.clone()
        };
        let one = JobLocks::new(Some(store(&tree, "filemove")));
        let two = JobLocks::new(Some(store(&tree, "filemove")));
        let copying = one.acquire(Operation::Copy, std::slice::from_ref(&first)).unwrap();
        let also_copying = two.acquire(Operation::Copy, std::slice::from_ref(&second)).unwrap();
        assert_eq!(
            (copying.refused[0].as_ref(), also_copying.refused[0].as_ref()),
            (None, None)
        );
        drop((copying, also_copying));

        let _moving = one.acquire(Operation::Move, std::slice::from_ref(&first)).unwrap();
        let refused = two
            .acquire(Operation::Copy, std::slice::from_ref(&second))
            .unwrap()
            .refused;
        assert_eq!(refused, [Some("In use by filemove (move)".to_string())]);
    }

    #[test]
    fn a_lock_inside_a_directory_is_found() {
        let tree = TempTree::with_entries(&["show/season/one.mkv", "showcase/two.mkv"]);
        let locks = JobLocks::new(Some(store(&tree, "filemove")));
        assert!(!locks.is_any_locked_below(&tree.join("show")).unwrap());
        let other = store(&tree, "vconvert");
        let _guard = other
            .try_acquire(&[tree.join("show/season/one.mkv")], "convert")
            .unwrap();
        assert!(locks.is_any_locked_below(&tree.join("show")).unwrap());
        assert!(!locks.is_any_locked_below(&tree.join("showcase")).unwrap());
    }

    /// A file for a move onto an existing target, its locks, and the store that holds them.
    ///
    /// The guard reads the database on every check, since the lease is so short.
    fn locked_move(tree: &TempTree, can_rename: bool) -> (PlannedFile, LockedBatch, ActiveLockStore) {
        tree.file_with("from/clip.mkv", "new");
        tree.file_with("to/clip.mkv", "old");
        let source = tree.join("from/clip.mkv");
        let metadata = fs::metadata(&source).unwrap();
        let file = PlannedFile {
            source,
            target: tree.join("to/clip.mkv"),
            size: metadata.len(),
            modified: metadata.modified().ok(),
            can_rename,
            duplicate: false,
        };
        let store = store(tree, "filemove").with_ttl_secs(3);
        let locks = JobLocks::new(Some(store.clone()))
            .acquire(Operation::Move, std::slice::from_ref(&file))
            .unwrap();
        (file, locks, store)
    }

    /// Give the locks of `store` on `file` to another tool, as after a long sleep of the computer.
    fn take_over(tree: &TempTree, store_of_job: &ActiveLockStore, file: &PlannedFile) -> FileLockGuard {
        store_of_job.release_all_owned().unwrap();
        let paths = [file.source.clone(), file.target.clone()];
        match store(tree, "vconvert").try_acquire(&paths, "convert").unwrap() {
            AcquireOutcome::Acquired(guard) => guard,
            AcquireOutcome::AlreadyLocked(info) => panic!("held by {}", info.tool),
        }
    }

    /// Passes the context of a move that replaces its targets to `test`.
    fn with_context(resumed: bool, test: impl FnOnce(&TransferContext<'_>)) {
        test(&TransferContext {
            operation: Operation::Move,
            control: &JobControl::new(TransferOptions {
                conflict: ConflictPolicy::Overwrite,
                ..TransferOptions::default()
            }),
            conflicts: &ConflictGate::new(&SkipConflicts),
            reservations: &Mutex::new(TargetReservations::new()),
            backend: &SystemBackend::default(),
            retry: &RetryPolicy::never(),
            resumed,
        });
    }

    fn assert_failed_with_lost_lock(done: &TransferredFile) {
        let FileOutcome::Failed(reason) = &done.result.outcome else {
            panic!("{done:?}");
        };
        assert!(reason.contains("lock on the file was lost"), "{reason}");
        assert_eq!(done.changes, []);
    }

    #[test]
    fn a_copy_whose_lock_was_taken_is_not_published() {
        let tree = TempTree::new();
        let (file, locks, store) = locked_move(&tree, false);
        with_context(false, |context| {
            let StartedFile::Staged(staged) = start_file(&file, context, &locks, &NoProgress) else {
                panic!("the file is copied");
            };
            let _taken = take_over(&tree, &store, &file);

            let done = finish_file(*staged, context, &locks, &NoProgress).unwrap();

            assert_failed_with_lost_lock(&done);
        });
        assert_eq!(tree.read("from/clip.mkv"), "new");
        assert_eq!(tree.read("to/clip.mkv"), "old");
        let left: Vec<_> = tree
            .files()
            .into_iter()
            .filter(|name| !name.contains(".redb"))
            .collect();
        assert_eq!(left, ["from/clip.mkv", "to/clip.mkv"]);
    }

    #[test]
    fn a_file_whose_lock_was_taken_is_not_renamed() {
        let tree = TempTree::new();
        let (file, locks, store) = locked_move(&tree, true);
        let _taken = take_over(&tree, &store, &file);
        with_context(false, |context| {
            let StartedFile::Done(done) = start_file(&file, context, &locks, &NoProgress) else {
                panic!("the file fails");
            };
            assert_failed_with_lost_lock(&done);
        });
        assert_eq!(tree.read("from/clip.mkv"), "new");
        assert_eq!(tree.read("to/clip.mkv"), "old");
    }

    #[test]
    fn an_interrupted_move_whose_lock_was_taken_keeps_its_source() {
        let tree = TempTree::new();
        let (file, locks, store) = locked_move(&tree, false);
        fs::copy(&file.source, &file.target).unwrap();
        let _taken = take_over(&tree, &store, &file);
        with_context(true, |context| {
            let StartedFile::Done(done) = start_file(&file, context, &locks, &NoProgress) else {
                panic!("the file fails");
            };
            assert_failed_with_lost_lock(&done);
        });
        assert_eq!(tree.read("from/clip.mkv"), "new");
    }

    #[test]
    fn duplicates_in_one_batch_do_not_block_each_other() {
        let tree = TempTree::new();
        let first = planned(&tree, "clip.mkv");
        let second = PlannedFile {
            source: tree.file("other/clip.mkv"),
            duplicate: true,
            ..first.clone()
        };
        let locks = JobLocks::new(Some(store(&tree, "filemove")));
        let batch = locks.acquire(Operation::Move, &[first, second]).unwrap();
        assert_eq!(batch.refused, [None, None]);
    }

    #[test]
    fn without_a_database_every_file_may_be_transferred() {
        let tree = TempTree::new();
        let batch = JobLocks::new(None)
            .acquire(Operation::Move, &[planned(&tree, "clip.mkv")])
            .unwrap();
        assert_eq!(batch.refused, [None]);
    }
}

#[cfg(test)]
mod test_with_parent_directory {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    #[test]
    fn a_directory_that_another_worker_creates_meanwhile_is_used() {
        let tree = TempTree::new();
        let target = tree.join("new/file.txt");
        let mut is_first = true;
        with_parent_directory(&target, || {
            let result = fs::write(&target, "x");
            if std::mem::take(&mut is_first) {
                fs::create_dir(tree.join("new")).unwrap();
            }
            result
        })
        .unwrap();
        assert_eq!(tree.read("new/file.txt"), "x");
    }

    #[test]
    fn another_missing_file_is_still_an_error() {
        let tree = TempTree::new();
        let result = with_parent_directory(&tree.join("file.txt"), || fs::read(tree.join("missing.txt")));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
    }
}

#[cfg(test)]
#[cfg(windows)]
mod test_publishing_a_copy_in_use {
    use std::os::windows::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cli_tools_common::test_support::TempTree;
    use cli_tools_db::locks::AcquireOutcome;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    use super::*;
    use crate::conflict::SkipConflicts;

    /// Calls a function before every further attempt.
    struct OnRetry<F>(F);

    impl<F: Fn() + Sync> FileProgress for OnRetry<F> {
        fn advance(&self, _: u64) {}
        fn restart(&self) {}
        fn verifying(&self) {}
        fn retrying(&self, _: &io::Error, _: Duration) {
            (self.0)();
        }
    }

    /// Move `from/clip.mkv` while another program has the finished copy open, as a virus scanner does.
    ///
    /// The program gets the slot of its open file before every further attempt, and closes the file by emptying it.
    fn move_while_in_use(
        tree: &TempTree,
        control: &JobControl,
        locks: &JobLocks,
        on_retry: impl Fn(&mut Option<fs::File>) + Sync,
    ) -> Option<TransferredFile> {
        let source = tree.file_with("from/clip.mkv", "contents");
        let file = PlannedFile {
            size: 8,
            modified: fs::metadata(&source).unwrap().modified().ok(),
            source,
            target: tree.join("to/clip.mkv"),
            can_rename: false,
            duplicate: false,
        };
        let context = TransferContext {
            operation: Operation::Move,
            control,
            conflicts: &ConflictGate::new(&SkipConflicts),
            reservations: &Mutex::new(TargetReservations::new()),
            backend: &SystemBackend::default(),
            retry: &RetryPolicy {
                delays: vec![Duration::from_millis(1); 3],
            },
            resumed: false,
        };
        let locks = locks.acquire(Operation::Move, std::slice::from_ref(&file)).unwrap();
        let program = Mutex::new(None);
        let progress = OnRetry(|| on_retry(&mut program.lock().unwrap()));
        let StartedFile::Staged(staged) = start_file(&file, &context, &locks, &progress) else {
            panic!("the file is copied");
        };
        let opened = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(staged.copy.path())
            .unwrap();
        *program.lock().unwrap() = Some(opened);
        finish_file(*staged, &context, &locks, &progress)
    }

    fn control() -> JobControl {
        JobControl::new(TransferOptions::default())
    }

    fn failure(done: Option<TransferredFile>) -> String {
        match done.unwrap().result.outcome {
            FileOutcome::Failed(reason) => reason,
            outcome => panic!("{outcome:?}"),
        }
    }

    #[test]
    fn a_copy_is_published_once_the_other_program_closes_it() {
        let tree = TempTree::new();
        let retries = AtomicUsize::new(0);

        let done = move_while_in_use(&tree, &control(), &JobLocks::new(None), |program| {
            if retries.fetch_add(1, Ordering::Relaxed) == 1 {
                *program = None;
            }
        });

        assert_eq!(done.unwrap().result.outcome, FileOutcome::Copied { verified: true });
        assert_eq!(retries.into_inner(), 2);
        assert_eq!(tree.snapshot(), ["from/", "to/", "to/clip.mkv: contents"]);
    }

    #[test]
    fn a_copy_that_stays_in_use_is_named_in_the_error() {
        let tree = TempTree::new();
        let retries = AtomicUsize::new(0);

        let done = move_while_in_use(&tree, &control(), &JobLocks::new(None), |_| {
            retries.fetch_add(1, Ordering::Relaxed);
        });

        let reason = failure(done);
        assert!(reason.contains("os error 32"), "{reason}");
        assert!(
            reason.contains(tree.join("to").join("clip.mkv.copy-tmp").to_str().unwrap()),
            "{reason}"
        );
        assert_eq!(retries.into_inner(), 3);
        assert_eq!(tree.files(), ["from/clip.mkv", "to/clip.mkv.copy-tmp"]);
    }

    #[test]
    fn a_cancelled_job_stops_waiting_for_the_other_program() {
        let tree = TempTree::new();
        let control = control();

        let done = move_while_in_use(&tree, &control, &JobLocks::new(None), |program| {
            control.cancel();
            *program = None;
        });

        assert!(done.is_none());
        assert_eq!(tree.files(), ["from/clip.mkv"]);
    }

    #[test]
    fn a_target_that_appears_during_the_wait_is_kept() {
        let tree = TempTree::new();

        let done = move_while_in_use(&tree, &control(), &JobLocks::new(None), |program| {
            tree.file_with("to/clip.mkv", "other");
            *program = None;
        });

        let reason = failure(done);
        assert!(reason.contains("exists"), "{reason}");
        assert_eq!(
            tree.snapshot(),
            ["from/", "from/clip.mkv: contents", "to/", "to/clip.mkv: other"]
        );
    }

    #[test]
    fn a_lock_that_is_lost_during_the_wait_stops_the_copy() {
        let tree = TempTree::new();
        let store = |tool: &str| ActiveLockStore::open_at(tree.join("locks.redb"), tool).unwrap();
        // The guard reads the database on every check, since the lease is so short.
        let own = store("filemove").with_ttl_secs(3);
        let taken = Mutex::new(None);

        let done = move_while_in_use(&tree, &control(), &JobLocks::new(Some(own.clone())), |program| {
            own.release_all_owned().unwrap();
            let outcome = store("vconvert").try_acquire(&[tree.join("to/clip.mkv")], "convert");
            *taken.lock().unwrap() = Some(outcome.unwrap());
            *program = None;
        });

        assert!(matches!(*taken.lock().unwrap(), Some(AcquireOutcome::Acquired(_))));
        let reason = failure(done);
        assert!(reason.contains("lock on the file was lost"), "{reason}");
        assert!(tree.exists("from/clip.mkv"));
        assert!(!tree.exists("to/clip.mkv"));
    }
}

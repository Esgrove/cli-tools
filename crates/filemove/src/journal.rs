//! The queue and the state of its files in the database that all cli-tools share.
//!
//! A job is stored when it is added, and leaves the journal when it is cleared from the list.
//! Every file is recorded before and after it is transferred,
//! so a job that ended in a crash continues where it stopped.
//! [`clean_up_after_crash`] deals with the partial copies and hidden sources that a crash left behind.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result};
use cli_tools_common::file_handling::{DISPOSAL_DIRECTORY_EXTENSION, STAGED_COPY_EXTENSION};
use cli_tools_common::{OverwritePolicy, safe_rename};
use cli_tools_db::store::{self, OptionalDatabasePath};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};

use crate::job::{FileOutcome, FileResult, JobId, JobState, TransferJob};
use crate::pipeline::FileRecorder;
use crate::planner::PlannedFile;

/// Name of the journal in the schema versions of the shared database.
const COMPONENT_NAME: &str = "filemove_journal";

/// Current schema version of the journal.
const SCHEMA_VERSION: u64 = 1;

/// Jobs by their number, as postcard.
const JOBS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("filemove_jobs");

/// Files by the number of their job and the path of their source, as postcard.
const FILES_TABLE: TableDefinition<(u64, &str), &[u8]> = TableDefinition::new("filemove_files");

/// The stored queue.
#[derive(Debug, Clone)]
pub struct Journal {
    /// The shared database.
    database: Arc<Database>,
}

/// A job as it was when the journal was last written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournaledJob {
    /// Its number.
    pub id: JobId,
    /// What it transfers.
    pub job: TransferJob,
    /// Its state. A job that ended in a crash still is [`JobState::Running`].
    pub state: JobState,
    /// The files that need nothing more.
    pub finished: Vec<FileResult>,
    /// The files that were in flight.
    pub interrupted: Vec<InterruptedFile>,
}

/// A file whose transfer ended in a crash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedFile {
    /// Path of the source.
    pub source: PathBuf,
    /// Path that the file was on its way to.
    pub target: PathBuf,
}

/// What [`clean_up_after_crash`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CrashCleanup {
    /// Partial copies that were deleted.
    pub removed: Vec<PathBuf>,
    /// Copies that were kept, because their source is gone.
    pub kept: Vec<PathBuf>,
    /// Files and directories whose source is gone and whose target exists, as a finished move leaves them.
    pub moved: Vec<InterruptedFile>,
}

/// Records the files of one job in the journal.
#[derive(Debug)]
pub struct JournalRecorder {
    /// The journal.
    journal: Journal,
    /// The job.
    id: JobId,
    /// The first error, since a broken database would repeat it for every file.
    error: Mutex<Option<String>>,
}

/// An interrupted file with the name of one of its paths.
struct NamedFile<'a> {
    /// The name.
    name: &'a str,
    /// The file.
    file: &'a InterruptedFile,
}

/// A temporary copy whose name fits interrupted files.
struct StagedLeftover<'a> {
    /// Path of the copy.
    path: PathBuf,
    /// The targets that its own name can stand for.
    own_targets: Vec<PathBuf>,
    /// The interrupted files whose targets its name fits.
    files: Vec<&'a InterruptedFile>,
}

/// The stored form of a job.
#[derive(Debug, Serialize, Deserialize)]
struct StoredJob {
    /// What it transfers.
    job: TransferJob,
    /// Its state.
    state: JobState,
    /// Its place in the queue.
    position: u64,
}

/// The stored form of a file.
#[derive(Debug, Serialize, Deserialize)]
enum StoredFile {
    /// The file was in flight, on its way to this path.
    Started(PathBuf),
    /// The file needs nothing more.
    Finished(FileResult),
}

impl Journal {
    /// Open the journal in the default database, or return `None` when that is disabled.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or migrated.
    pub fn open_default() -> Result<Option<Self>> {
        match store::optional_database_path()? {
            OptionalDatabasePath::Disabled => Ok(None),
            OptionalDatabasePath::Path(path) => Self::open_at(&path).map(Some),
        }
    }

    /// Open the journal in the database at `path`.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or migrated.
    pub fn open_at(path: &Path) -> Result<Self> {
        let database = store::open_at(path)?;
        store::migrate_component(&database, COMPONENT_NAME, SCHEMA_VERSION, |transaction, version| {
            if version < 1 {
                transaction.open_table(JOBS_TABLE)?;
                transaction.open_table(FILES_TABLE)?;
            }
            Ok(())
        })?;
        Ok(Self {
            database: Arc::new(database),
        })
    }

    /// Store a new job at the end of the queue.
    ///
    /// # Errors
    /// Returns an error if a path is not valid Unicode or the database cannot be written.
    pub fn add(&self, id: JobId, job: &TransferJob) -> Result<()> {
        let transaction = self.database.begin_write()?;
        {
            let mut table = transaction.open_table(JOBS_TABLE)?;
            let mut last_position = 0;
            for entry in table.iter()? {
                last_position = last_position.max(decode::<StoredJob>(entry?.1.value())?.position);
            }
            let stored = StoredJob {
                job: job.clone(),
                state: JobState::Waiting,
                position: last_position + 1,
            };
            table.insert(id.0, encode(&stored)?.as_slice())?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Store the current state of a job.
    ///
    /// # Errors
    /// Returns an error if the job is unknown or the database cannot be written.
    pub fn set_state(&self, id: JobId, state: JobState) -> Result<()> {
        self.update(&[id], |_, stored| stored.state = state)
    }

    /// Store a changed job, such as one with other options or without some of its files.
    ///
    /// # Errors
    /// Returns an error if the job is unknown or the database cannot be written.
    pub fn set_job(&self, id: JobId, job: &TransferJob) -> Result<()> {
        self.update(&[id], |_, stored| stored.job = job.clone())
    }

    /// Store the order of the queue. Jobs that are not named keep their positions behind the named ones.
    ///
    /// # Errors
    /// Returns an error if a job is unknown or the database cannot be written.
    pub fn set_order(&self, order: &[JobId]) -> Result<()> {
        self.update(order, |index, stored| stored.position = index as u64)
    }

    /// Forget a job and its files.
    ///
    /// # Errors
    /// Returns an error if the database cannot be written.
    pub fn remove(&self, id: JobId) -> Result<()> {
        let transaction = self.database.begin_write()?;
        transaction.open_table(JOBS_TABLE)?.remove(id.0)?;
        transaction
            .open_table(FILES_TABLE)?
            .retain_in((id.0, "")..(id.0 + 1, ""), |_, _| false)?;
        transaction.commit()?;
        Ok(())
    }

    /// Read all jobs in the order of the queue.
    ///
    /// # Errors
    /// Returns an error if the database cannot be read.
    pub fn load(&self) -> Result<Vec<JournaledJob>> {
        let transaction = self.database.begin_read()?;
        let files = transaction.open_table(FILES_TABLE)?;
        let mut jobs = Vec::new();
        for entry in transaction.open_table(JOBS_TABLE)?.iter()? {
            let (id, stored) = entry?;
            let id = id.value();
            let StoredJob { job, state, position } = decode(stored.value())?;
            let mut finished = Vec::new();
            let mut interrupted = Vec::new();
            for file in files.range((id, "")..(id + 1, ""))? {
                let (key, file) = file?;
                match decode(file.value())? {
                    StoredFile::Started(target) => interrupted.push(InterruptedFile {
                        source: PathBuf::from(key.value().1),
                        target,
                    }),
                    StoredFile::Finished(result) => finished.push(result),
                }
            }
            let journaled = JournaledJob {
                id: JobId(id),
                job,
                state,
                finished,
                interrupted,
            };
            jobs.push((position, journaled));
        }
        jobs.sort_by_key(|(position, job)| (*position, job.id));
        Ok(jobs.into_iter().map(|(_, job)| job).collect())
    }

    /// Create the recorder for the files of a job.
    #[must_use]
    pub fn recorder(&self, id: JobId) -> JournalRecorder {
        JournalRecorder {
            journal: self.clone(),
            id,
            error: Mutex::new(None),
        }
    }

    /// Change stored jobs in one transaction. `change` gets the index of each job in `ids`.
    fn update(&self, ids: &[JobId], change: impl Fn(usize, &mut StoredJob)) -> Result<()> {
        let transaction = self.database.begin_write()?;
        {
            let mut table = transaction.open_table(JOBS_TABLE)?;
            for (index, id) in ids.iter().enumerate() {
                let mut stored: StoredJob = {
                    let entry = table
                        .get(id.0)?
                        .with_context(|| format!("Job {id} is not in the journal"))?;
                    decode(entry.value())?
                };
                change(index, &mut stored);
                table.insert(id.0, encode(&stored)?.as_slice())?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Forget one file of a job.
    fn remove_file(&self, id: JobId, source: &Path) -> Result<()> {
        if let Some(source) = source.to_str() {
            let transaction = self.database.begin_write()?;
            transaction.open_table(FILES_TABLE)?.remove((id.0, source))?;
            transaction.commit()?;
        }
        Ok(())
    }

    /// Store files of a job in one transaction. A path that is not valid Unicode cannot be stored.
    fn store_files<'a>(&self, id: JobId, files: impl Iterator<Item = (&'a Path, StoredFile)>) -> Result<()> {
        let transaction = self.database.begin_write()?;
        {
            let mut table = transaction.open_table(FILES_TABLE)?;
            for (source, file) in files {
                if let Some(source) = source.to_str()
                    && let Ok(encoded) = encode(&file)
                {
                    table.insert((id.0, source), encoded.as_slice())?;
                }
            }
        }
        transaction.commit()?;
        Ok(())
    }
}

impl JournaledJob {
    /// The sources that a further run of the job leaves out.
    ///
    /// Failed files are not among them, so continuing the job tries them again.
    #[must_use]
    pub fn completed_sources(&self) -> HashSet<PathBuf> {
        self.finished
            .iter()
            .filter(|result| !matches!(result.outcome, FileOutcome::Failed(_)))
            .map(|result| result.source.clone())
            .collect()
    }
}

impl JournalRecorder {
    /// The first error of the journal, if there was one.
    pub fn take_error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    /// Keep the first error.
    fn check(&self, result: Result<()>) {
        if let Err(error) = result {
            self.error
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_with(|| format!("The progress of the job could not be stored: {error:#}"));
        }
    }
}

impl FileRecorder for JournalRecorder {
    fn starting(&self, files: &[&PlannedFile]) {
        let files = files
            .iter()
            .map(|file| (file.source.as_path(), StoredFile::Started(file.target.clone())));
        self.check(self.journal.store_files(self.id, files));
    }

    fn finished(&self, results: &[FileResult]) {
        let files = results
            .iter()
            .map(|result| (result.source.as_path(), StoredFile::Finished(result.clone())));
        self.check(self.journal.store_files(self.id, files));
    }

    fn abandoned(&self, source: &Path) {
        self.check(self.journal.remove_file(self.id, source));
    }
}

impl StagedLeftover<'_> {
    /// Every target that a transfer which owns the copy can have locked.
    fn targets(&self) -> impl Iterator<Item = &Path> {
        let interrupted = self.files.iter().map(|file| file.target.as_path());
        self.own_targets.iter().map(PathBuf::as_path).chain(interrupted)
    }
}

/// Clean up after files whose transfer ended in a crash.
///
/// A source that was about to be removed goes back to its place, so the next run can compare it with its copy.
/// Copies that were not published are deleted, but only while their source still exists.
/// A power loss can take back the last changes of one drive and not those of the other,
/// so the copy of a source that is gone may be the only one left.
///
/// A copy may also belong to a transfer that is running now, so `is_in_use` is asked for every target it can have.
/// It is asked only after all directories were read.
/// A transfer locks its target before it stages a copy, so the locks at that time cover every copy that was found.
#[must_use]
pub fn clean_up_after_crash(files: &[InterruptedFile], is_in_use: &dyn Fn(&Path) -> bool) -> CrashCleanup {
    restore_sources(files);
    let mut copies = Vec::new();
    for (directory, files) in by_directory(files, |file| &file.target) {
        for entry in entries_of(directory) {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let files: Vec<&InterruptedFile> = files
                .iter()
                .filter(|named| is_staged_copy_of(name, named.name))
                .map(|named| named.file)
                .collect();
            if !files.is_empty() {
                let own_targets = staged_target_names(name).map(|name| directory.join(name)).collect();
                copies.push(StagedLeftover {
                    path: entry.path(),
                    own_targets,
                    files,
                });
            }
        }
    }

    let mut cleanup = CrashCleanup::default();
    let mut unpublished = HashSet::new();
    for copy in copies {
        let has_sources = copy.files.iter().all(|file| fs::symlink_metadata(&file.source).is_ok());
        if copy.targets().any(is_in_use) {
            unpublished.extend(copy.files.iter().map(|file| &file.source));
        } else if has_sources {
            if fs::remove_file(&copy.path).is_ok() {
                cleanup.removed.push(copy.path);
            }
        } else {
            unpublished.extend(copy.files.iter().map(|file| &file.source));
            cleanup.kept.push(copy.path);
        }
    }
    let moved = files
        .iter()
        .filter(|file| !unpublished.contains(&file.source) && was_moved(file));
    cleanup.moved = moved.cloned().collect();
    cleanup.removed.sort();
    cleanup.kept.sort();
    cleanup
}

/// Whether the source of a file is gone and its target exists.
///
/// A share that is offline also says that the source does not exist, so its directory has to be there.
fn was_moved(file: &InterruptedFile) -> bool {
    let is_missing = fs::symlink_metadata(&file.source).is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
    is_missing && file.source.parent().is_some_and(Path::is_dir) && fs::symlink_metadata(&file.target).is_ok()
}

/// Put the sources back that a crash left in the directory where they wait for their removal.
fn restore_sources(files: &[InterruptedFile]) {
    for (directory, files) in by_directory(files, |file| &file.source) {
        for entry in entries_of(directory) {
            let name = entry.file_name();
            let Some(named) = files.iter().find(|named| {
                name.to_str()
                    .is_some_and(|name| is_disposal_directory_of(name, named.name))
            }) else {
                continue;
            };
            // Neither call can destroy anything: the rename never replaces a file,
            // and only an empty directory is removed.
            let _ = safe_rename(
                &entry.path().join(named.name),
                &named.file.source,
                OverwritePolicy::Error,
            );
            let _ = fs::remove_dir(entry.path());
        }
    }
}

/// Group files by the directory of one of their paths, so every directory is only read once.
fn by_directory(
    files: &[InterruptedFile],
    path: fn(&InterruptedFile) -> &PathBuf,
) -> BTreeMap<&Path, Vec<NamedFile<'_>>> {
    let mut directories: BTreeMap<&Path, Vec<NamedFile<'_>>> = BTreeMap::new();
    for file in files {
        let path = path(file);
        if let (Some(directory), Some(name)) = (path.parent(), path.file_name().and_then(|name| name.to_str())) {
            directories.entry(directory).or_default().push(NamedFile { name, file });
        }
    }
    directories
}

/// The entries of a directory, or none when it cannot be read.
fn entries_of(directory: &Path) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(directory).into_iter().flatten().flatten()
}

/// Whether a directory name is one that holds a file with this name while it is removed.
fn is_disposal_directory_of(directory: &str, name: &str) -> bool {
    directory
        .strip_prefix('.')
        .and_then(|rest| rest.strip_prefix(name))
        .and_then(|rest| rest.strip_suffix(DISPOSAL_DIRECTORY_EXTENSION))
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|counter| {
            counter.is_empty()
                || counter
                    .strip_suffix('.')
                    .is_some_and(|counter| !counter.is_empty() && counter.bytes().all(|byte| byte.is_ascii_digit()))
        })
}

/// Whether a file name is one that a staged copy of `target` gets, also when both files were kept.
fn is_staged_copy_of(name: &str, target: &str) -> bool {
    staged_target_names(name).any(|name| {
        if name == target {
            return true;
        }
        let (stem, extension) = target.rsplit_once('.').unwrap_or((target, ""));
        let numbered = name.strip_prefix(stem).and_then(|rest| rest.strip_prefix(" ("));
        numbered
            .and_then(|rest| rest.split_once(')'))
            .is_some_and(|(number, rest)| is_number(number) && rest.trim_start_matches('.') == extension)
    })
}

/// The names of the files that a staged copy can become, or nothing when the name is not one of a staged copy.
///
/// A number at the end can be the counter of the copy or a part of the name of the file.
fn staged_target_names(name: &str) -> impl Iterator<Item = &str> {
    let name = name
        .strip_suffix(STAGED_COPY_EXTENSION)
        .and_then(|name| name.strip_suffix('.'));
    let without_counter = name
        .and_then(|name| name.rsplit_once('.'))
        .filter(|(_, counter)| is_number(counter))
        .map(|(name, _)| name);
    name.into_iter().chain(without_counter)
}

/// Whether a text consists of digits.
fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Encode a stored value.
fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    postcard::to_allocvec(value).context("The journal cannot store a path that is not valid Unicode")
}

/// Decode a stored value.
fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T> {
    postcard::from_bytes(bytes).context("The journal holds an entry that cannot be read")
}

#[cfg(test)]
mod test_journal {
    use cli_tools_common::file_handling::{CopyOptions, stage_file_copy};
    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::conflict::SkipConflicts;
    use crate::control::JobControl;
    use crate::job::Operation;
    use crate::observer::JobProgress;
    use crate::options::{ConflictPolicy, TransferOptions, VerifyMode};
    use crate::pipeline::{JobEnvironment, JobSummary, RunSettings, run_job};
    use crate::transfer::{JobLocks, SystemBackend};

    fn journal(tree: &TempTree) -> Journal {
        Journal::open_at(&tree.join("journal.redb")).unwrap()
    }

    fn job(tree: &TempTree, source: &str) -> TransferJob {
        let options = TransferOptions {
            conflict: ConflictPolicy::Skip,
            verify: VerifyMode::Hash,
            ..TransferOptions::default()
        };
        TransferJob::new(Operation::Move, [tree.join(source)], &tree.join("to"), options).unwrap()
    }

    fn ids(journal: &Journal) -> Vec<u64> {
        journal.load().unwrap().iter().map(|job| job.id.0).collect()
    }

    fn interrupted(tree: &TempTree, source: &str, target: &str) -> InterruptedFile {
        InterruptedFile {
            source: tree.join(source),
            target: tree.join(target),
        }
    }

    fn planned(source: PathBuf, target: PathBuf) -> PlannedFile {
        PlannedFile {
            source,
            target,
            size: 1,
            modified: None,
            can_rename: false,
            duplicate: false,
        }
    }

    #[test]
    fn jobs_survive_a_restart_in_their_order() {
        let tree = TempTree::new();
        let jobs = ["a", "b", "c"].map(|name| job(&tree, name));
        {
            let journal = journal(&tree);
            for (index, job) in jobs.iter().enumerate() {
                journal.add(JobId(index as u64 + 1), job).unwrap();
            }
            journal.set_order(&[JobId(3), JobId(1), JobId(2)]).unwrap();
            journal.set_state(JobId(3), JobState::Running).unwrap();
        }
        let journal = journal(&tree);
        let loaded = journal.load().unwrap();
        assert_eq!(ids(&journal), [3, 1, 2]);
        assert_eq!(loaded[0].job, jobs[2]);
        assert_eq!(loaded[0].state, JobState::Running);
        assert_eq!(loaded[1].state, JobState::Waiting);
        journal.add(JobId(4), &jobs[0]).unwrap();
        assert_eq!(ids(&journal), [3, 1, 2, 4]);
    }

    #[test]
    fn a_changed_job_is_stored() {
        let tree = TempTree::new();
        let journal = journal(&tree);
        let mut job = job(&tree, "a");
        let id = JobId(1);
        journal.add(id, &job).unwrap();
        job.excluded.insert(tree.join("a/skip.txt"));
        job.options.unattended = true;
        journal.set_job(id, &job).unwrap();
        assert_eq!(journal.load().unwrap()[0].job, job);
        journal.set_job(JobId(9), &job).unwrap_err();
    }

    #[test]
    fn a_removed_job_leaves_with_its_files_only() {
        let tree = TempTree::new();
        let journal = journal(&tree);
        for (id, name) in [(JobId(1), "a"), (JobId(2), "b")] {
            journal.add(id, &job(&tree, name)).unwrap();
            journal
                .recorder(id)
                .starting(&[&planned(tree.join(name), tree.join("to").join(name))]);
        }
        journal.remove(JobId(1)).unwrap();
        let left = journal.load().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].interrupted, [interrupted(&tree, "b", "to/b")]);
        journal.add(JobId(1), &job(&tree, "c")).unwrap();
        assert_eq!(journal.load().unwrap()[1].interrupted, []);
    }

    #[test]
    fn a_finished_file_replaces_its_started_record() {
        let tree = TempTree::new();
        let journal = journal(&tree);
        let id = JobId(1);
        journal.add(id, &job(&tree, "from")).unwrap();
        let recorder = journal.recorder(id);
        let files = ["one", "two", "three"].map(|name| planned(tree.join(name), tree.join("to").join(name)));
        recorder.starting(&files.each_ref());
        let results = [
            FileOutcome::Copied { verified: true },
            FileOutcome::Failed("lost".to_string()),
        ];
        let results: Vec<FileResult> = files
            .iter()
            .zip(results)
            .map(|(file, outcome)| FileResult {
                source: file.source.clone(),
                target: file.target.clone(),
                size: 1,
                outcome,
            })
            .collect();
        recorder.finished(&results);

        let loaded = journal.load().unwrap().remove(0);

        assert_eq!(loaded.interrupted, [interrupted(&tree, "three", "to/three")]);
        assert_eq!(loaded.finished.len(), 2);
        assert_eq!(loaded.completed_sources(), HashSet::from([tree.join("one")]));
        assert_eq!(recorder.take_error(), None);
    }

    #[test]
    fn an_abandoned_file_leaves_no_record() {
        let tree = TempTree::new();
        let journal = journal(&tree);
        let id = JobId(1);
        journal.add(id, &job(&tree, "from")).unwrap();
        let recorder = journal.recorder(id);
        let files = ["one", "two"].map(|name| planned(tree.join(name), tree.join("to").join(name)));
        recorder.starting(&files.each_ref());

        recorder.abandoned(&files[0].source);

        let loaded = journal.load().unwrap().remove(0);
        assert_eq!(loaded.interrupted, [interrupted(&tree, "two", "to/two")]);
        assert_eq!(recorder.take_error(), None);
    }

    #[test]
    fn a_job_continues_after_a_crash() {
        let tree = TempTree::new();
        for index in 0..6 {
            tree.file_with(&format!("from/{index}.bin"), index.to_string());
        }
        let database = tree.join("journal.redb");
        let job = job(&tree, "from");
        let file = |index: usize| {
            let name = format!("{index}.bin");
            planned(tree.join("from").join(&name), tree.join("to/from").join(name))
        };
        {
            let journal = Journal::open_at(&database).unwrap();
            let id = JobId(1);
            journal.add(id, &job).unwrap();
            journal.set_state(id, JobState::Running).unwrap();
            let recorder = journal.recorder(id);
            recorder.starting(&[&file(0), &file(1), &file(2)]);
            // The first file was done, the second was published but still has its source,
            // and the third was in the middle of its copy.
            fs::create_dir_all(tree.join("to/from")).unwrap();
            fs::rename(file(0).source, file(0).target).unwrap();
            fs::copy(file(1).source, file(1).target).unwrap();
            fs::write(tree.join("to/from/2.bin.copy-tmp"), "partial").unwrap();
            fs::write(tree.join("to/from/other.copy-tmp"), "not ours").unwrap();
        }

        let journal = Journal::open_at(&database).unwrap();
        let loaded = journal.load().unwrap().remove(0);
        assert_eq!(loaded.state, JobState::Running);
        let cleanup = clean_up_after_crash(&loaded.interrupted, &|_| false);
        assert_eq!(cleanup.removed, [tree.join("to/from/2.bin.copy-tmp")]);
        assert_eq!(cleanup.kept, Vec::<PathBuf>::new());
        let recorder = journal.recorder(loaded.id);
        let summary = run_job(
            &loaded.job,
            JobEnvironment {
                control: &JobControl::new(loaded.job.options),
                progress: &JobProgress::default(),
                observer: &(),
                resolver: &SkipConflicts,
                backend: &SystemBackend::default(),
                locks: &JobLocks::new(None),
                recorder: Some(&recorder),
                settings: &RunSettings::default(),
                earlier: Some(&loaded.completed_sources()),
            },
        );

        assert_eq!(
            summary,
            JobSummary {
                state: JobState::Finished,
                problems: Vec::new(),
                files_left: 0,
                error: None,
            }
        );
        assert!(!tree.exists("from"));
        for index in 0..6 {
            assert_eq!(tree.read(&format!("to/from/{index}.bin")), index.to_string());
        }
        assert!(tree.exists("to/from/other.copy-tmp"));
    }

    #[test]
    fn a_copy_whose_source_is_gone_is_kept() {
        let tree = TempTree::with_entries(&[
            "from/one.txt",
            "to/one.txt.copy-tmp",
            "to/two.txt",
            "to/two.txt.copy-tmp",
        ]);
        let files = [
            interrupted(&tree, "from/one.txt", "to/one.txt"),
            interrupted(&tree, "from/two.txt", "to/two.txt"),
        ];
        let expected = CrashCleanup {
            removed: vec![tree.join("to/one.txt.copy-tmp")],
            kept: vec![tree.join("to/two.txt.copy-tmp")],
            // The target of the second file is an older one.
            moved: Vec::new(),
        };
        assert_eq!(clean_up_after_crash(&files, &|_| false), expected);
        assert_eq!(tree.files(), ["from/one.txt", "to/two.txt", "to/two.txt.copy-tmp"]);
    }

    #[test]
    fn a_staged_copy_in_use_is_kept() {
        let tree = TempTree::new();
        tree.file_with("from/clip.mkv", "crashed");
        let other = tree.file_with("other/clip.mkv", "running");
        fs::create_dir(tree.join("to")).unwrap();
        let options = CopyOptions::new(OverwritePolicy::Error);
        let copy = stage_file_copy(&other, &tree.join("to/clip.mkv"), options, None).unwrap();
        let files = [interrupted(&tree, "from/clip.mkv", "to/clip.mkv")];

        let locked = tree.join("to/clip.mkv");
        let cleanup = clean_up_after_crash(&files, &|path| path == locked);

        assert_eq!(cleanup, CrashCleanup::default());
        assert_eq!(fs::read_to_string(copy.path()).unwrap(), "running");

        let cleanup = clean_up_after_crash(&files, &|_| false);
        assert_eq!(cleanup.removed, [copy.path()]);
    }

    #[test]
    fn every_target_of_a_staged_copy_is_asked_for() {
        let tree = TempTree::with_entries(&["from/clip.mkv", "to/clip (2).mkv.4.copy-tmp"]);
        let files = [interrupted(&tree, "from/clip.mkv", "to/clip.mkv")];
        for target in ["to/clip.mkv", "to/clip (2).mkv"].map(|target| tree.join(target)) {
            let cleanup = clean_up_after_crash(&files, &|path| path == target);
            assert_eq!(cleanup, CrashCleanup::default(), "{}", target.display());
        }
        let cleanup = clean_up_after_crash(&files, &|path| path == tree.join("to/other.mkv"));
        assert_eq!(cleanup.removed, [tree.join("to/clip (2).mkv.4.copy-tmp")]);
    }

    #[test]
    fn a_copy_in_use_is_no_sign_of_a_finished_move() {
        let tree = TempTree::with_entries(&["from/", "to/clip.mkv", "to/clip.mkv.copy-tmp"]);
        let files = [interrupted(&tree, "from/clip.mkv", "to/clip.mkv")];
        assert_eq!(clean_up_after_crash(&files, &|_| true), CrashCleanup::default());
        assert!(tree.exists("to/clip.mkv.copy-tmp"));
    }

    #[test]
    fn a_finished_move_is_recognized() {
        let tree = TempTree::with_entries(&["from/here.txt", "to/gone.txt", "to/here.txt", "to/offline.txt"]);
        let files = [
            interrupted(&tree, "from/gone.txt", "to/gone.txt"),
            interrupted(&tree, "from/here.txt", "to/here.txt"),
            interrupted(&tree, "from/lost.txt", "to/lost.txt"),
            interrupted(&tree, "missing/offline.txt", "to/offline.txt"),
        ];
        let [gone, ..] = files.clone();
        assert_eq!(clean_up_after_crash(&files, &|_| false).moved, [gone]);
    }

    #[test]
    fn a_source_that_was_being_removed_returns_to_its_place() {
        let tree = TempTree::with_entries(&[
            "from/.one.txt.dispose-tmp/one.txt",
            "from/.two.txt.3.dispose-tmp/two.txt",
            "from/.three.txt.dispose-tmp/three.txt",
            "from/three.txt",
            "from/.four.txt.dispose-tmp/",
            "from/.other.txt.dispose-tmp/other.txt",
            "from/.five.txt.x.dispose-tmp/five.txt",
        ]);
        tree.file_with("from/three.txt", "new");
        let files = ["one", "two", "three", "four", "five"].map(|name| {
            let (source, target) = (format!("from/{name}.txt"), format!("to/{name}.txt"));
            interrupted(&tree, &source, &target)
        });
        assert_eq!(clean_up_after_crash(&files, &|_| false), CrashCleanup::default());
        assert_eq!(
            tree.files(),
            [
                "from/.five.txt.x.dispose-tmp/five.txt",
                "from/.other.txt.dispose-tmp/other.txt",
                "from/.three.txt.dispose-tmp/three.txt",
                "from/one.txt",
                "from/three.txt",
                "from/two.txt",
            ]
        );
        assert_eq!(tree.read("from/three.txt"), "new");
        assert!(!tree.exists("from/.four.txt.dispose-tmp"));
    }

    #[test]
    fn only_names_of_staged_copies_are_stale() {
        for (name, expected) in [
            ("clip.mkv.copy-tmp", true),
            ("clip.mkv.3.copy-tmp", true),
            ("clip (2).mkv.copy-tmp", true),
            ("clip (12).mkv.4.copy-tmp", true),
            ("clip.mkv", false),
            ("clip.copy-tmp", false),
            ("clip.mkv.x.copy-tmp", false),
            ("clip.mkvcopy-tmp", false),
            ("clip (x).mkv.copy-tmp", false),
            ("other.mkv.copy-tmp", false),
            ("clip.mkv.copy-tmp.txt", false),
        ] {
            assert_eq!(is_staged_copy_of(name, "clip.mkv"), expected, "{name}");
        }
        assert!(is_staged_copy_of("README (2).copy-tmp", "README"));
        assert!(!is_staged_copy_of("README (2).md.copy-tmp", "README"));
    }
}

//! The directories of a running job.
//!
//! A directory moves with one rename when that is possible.
//! Otherwise its target is created before the files arrive, and a move removes its source after the last one left.
//! Every entry that arrives changes the date of its directory,
//! so the new directories get the dates and attributes of their sources at the end of the run.

use std::fs;
use std::io;
use std::path::PathBuf;

use cli_tools_common::file_handling::{copy_directory_metadata, set_directory_times};
use cli_tools_common::{OverwritePolicy, PathChange};

use super::Run;
use crate::job::{FileOutcome, FileResult};
use crate::observer::TransferEvent;
use crate::planner::PlannedDirectory;

/// The directories that a run walked through, in the order of the plan.
#[derive(Default)]
pub(super) struct WalkedDirectories {
    /// Source directories that a move leaves empty.
    pub(super) emptied: Vec<PathBuf>,
    /// Target directories that get their dates at the end.
    pub(super) dated: Vec<DatedDirectory>,
}

/// A target directory with the metadata that it has to end up with.
pub(super) struct DatedDirectory {
    /// Absolute path of the directory.
    target: PathBuf,
    /// Where its dates come from: the source of a new directory, or the directory itself before the run changed it.
    metadata: io::Result<fs::Metadata>,
    /// Whether the run created the directory, which then also gets the attributes.
    is_new: bool,
}

impl DatedDirectory {
    /// Give the directory its dates, and the attributes when it is new.
    fn apply(self) -> io::Result<()> {
        let metadata = self.metadata?;
        if self.is_new {
            copy_directory_metadata(&metadata, &self.target)
        } else {
            set_directory_times(&self.target, fs::FileTimes::new().set_modified(metadata.modified()?))
        }
    }
}

impl Run<'_> {
    /// Move a whole directory with one rename, and return whether that worked.
    pub(super) fn rename_directory(&self, directory: &PlannedDirectory) -> bool {
        let PlannedDirectory { source, target } = directory;
        let is_in_use = self.environment.locks.is_any_locked_below(source).unwrap_or(true);
        if is_in_use {
            return false;
        }
        let renamed = target.parent().is_none_or(|parent| fs::create_dir_all(parent).is_ok())
            && self
                .environment
                .backend
                .rename(source, target, OverwritePolicy::Error)
                .is_ok();
        if renamed {
            self.environment.progress.plan_file(0);
            let result = FileResult {
                source: source.clone(),
                target: target.clone(),
                size: 0,
                outcome: FileOutcome::Renamed,
            };
            self.environment.progress.finish_file(&result, 0);
            if let Some(recorder) = self.environment.recorder {
                recorder.finished(&[result]);
            }
            self.environment
                .observer
                .on_event(TransferEvent::DirectoryMoved { source, target });
            let change = PathChange::moved_directory(source, target);
            self.environment.observer.on_event(TransferEvent::Changed(&change));
        }
        renamed
    }

    /// Create the target of a directory, and return it when [`Self::apply_dates`] has to finish it.
    ///
    /// It is reported to the filefind index with the date that it ends up with,
    /// since the index leaves a directory that it already has as it is.
    /// A directory that existed keeps changing with its entries, except in a continued job.
    /// An earlier run may have created it there, and the source has lost its own date since.
    pub(super) fn create_directory(&self, directory: &PlannedDirectory) -> io::Result<Option<DatedDirectory>> {
        let PlannedDirectory { source, target } = directory;
        let existing = fs::metadata(target);
        let is_new = existing.is_err();
        // The source is read before its first file can leave.
        let metadata = if is_new { fs::metadata(source) } else { existing };
        fs::create_dir_all(target)?;
        let dated = (is_new || self.environment.earlier.is_some()).then(|| DatedDirectory {
            target: target.clone(),
            metadata,
            is_new,
        });
        let modified = dated
            .as_ref()
            .and_then(|dated| dated.metadata.as_ref().ok()?.modified().ok());
        let change = PathChange::created_directory(target, modified);
        self.environment.observer.on_event(TransferEvent::Changed(&change));
        Ok(dated)
    }

    /// Give the target directories their dates and attributes, after the last entry arrived or left.
    ///
    /// The files are safe without them, so a failure is a warning.
    pub(super) fn apply_dates(&self, directories: Vec<DatedDirectory>) {
        let mut failures = 0_usize;
        let mut first_failure = None;
        // In reverse the deepest come first, and the first of two sources with one target decides.
        for directory in directories.into_iter().rev() {
            let target = directory.target.clone();
            if let Err(error) = directory.apply() {
                failures += 1;
                first_failure.get_or_insert_with(|| format!("{}: {error}", target.display()));
            }
        }
        // One message for all of them, since a target that refuses one usually refuses every one.
        if let Some(failure) = first_failure {
            let warning = format!("The dates or attributes of {failures} folders could not be kept. {failure}");
            self.environment.observer.on_event(TransferEvent::Warning(&warning));
        }
    }

    /// Remove the source directories that a move left empty, the deepest first.
    ///
    /// A job that stopped early keeps the ones it was given, since its next run starts from them
    /// and would report a missing one as a failure.
    pub(super) fn remove_emptied(&self, directories: &[PathBuf], is_complete: bool) {
        let is_kept =
            |directory: &PathBuf| !is_complete && self.job.sources.iter().any(|source| source.path == *directory);
        for directory in directories.iter().rev().filter(|directory| !is_kept(directory)) {
            // A directory that still holds a file that failed or was skipped stays.
            if fs::remove_dir(directory).is_ok() {
                let change = PathChange::removed_directory(directory);
                self.environment.observer.on_event(TransferEvent::Changed(&change));
            }
        }
    }
}

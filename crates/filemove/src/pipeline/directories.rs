//! The directories of a running job.
//!
//! A directory moves with one rename when that is possible.
//! Otherwise its target is created before the files arrive, and a move removes its source after the last one left.
//! Every entry that arrives changes the date of its directory,
//! so the new directories get the dates and attributes of their sources at the end of the run.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use cli_tools_common::file_handling::{copy_directory_metadata, set_directory_times};
use cli_tools_common::{OverwritePolicy, PathChange};

use super::Run;
use crate::job::{FileOutcome, FileResult, JobSource, Operation};
use crate::observer::TransferEvent;
use crate::planner::{PlannedDirectory, PlannedFile};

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
        self.store_start(source, target);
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
        } else if let Some(recorder) = self.environment.recorder {
            recorder.abandoned(source);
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
    /// These are the walked ones and the ones that a retried file or directory was in.
    /// A job that stopped early keeps the ones it was given, since its next run starts from them
    /// and would report a missing one as a failure.
    pub(super) fn remove_emptied(&self, walked: &[PathBuf], is_complete: bool) {
        if self.job.operation != Operation::Move {
            return;
        }
        let targets: HashMap<&Path, &Path> = self
            .job
            .sources
            .iter()
            .map(|source| (source.path.as_path(), source.relative_target.as_path()))
            .collect();
        let mut parents: Vec<&Path> = self.job.sources.iter().flat_map(transferred_parents).collect();
        parents.sort_unstable_by_key(|directory| (Reverse(directory.components().count()), *directory));
        parents.dedup();
        let directories = walked.iter().rev().map(PathBuf::as_path).chain(parents);
        for directory in directories {
            match targets.get(directory) {
                Some(_) if !is_complete => continue,
                Some(target) => self.store_start(directory, &self.job.target.join(target)),
                None => {}
            }
            match remove_empty_directory(directory) {
                Ok(true) => {
                    let change = PathChange::removed_directory(directory);
                    self.environment.observer.on_event(TransferEvent::Changed(&change));
                }
                // It still holds a file that failed or was skipped, or is already gone.
                Ok(false) => {}
                Err(error) => {
                    let warning = format!("The empty folder {} could not be removed: {error}", directory.display());
                    self.environment.observer.on_event(TransferEvent::Warning(&warning));
                }
            }
        }
    }

    /// Store that a source directory is about to leave.
    ///
    /// When a crash follows, the next run finds it missing and knows that it was moved.
    fn store_start(&self, source: &Path, target: &Path) {
        if let Some(recorder) = self.environment.recorder {
            recorder.starting(&[&PlannedFile {
                source: source.to_path_buf(),
                target: target.to_path_buf(),
                size: 0,
                modified: None,
                can_rename: true,
                duplicate: false,
            }]);
        }
    }
}

/// The directories above a source that belong to the transfer, the deepest first.
///
/// A file that is tried again is a source of its own, and its relative target holds the names of these directories.
fn transferred_parents(source: &JobSource) -> impl Iterator<Item = &Path> {
    let targets = source.relative_target.ancestors().skip(1);
    let sources = source.path.ancestors().skip(1);
    // The last ancestor of a relative path is empty and has no name.
    sources
        .zip(targets)
        .take_while(|(source, target)| target.file_name().is_some() && source.file_name() == target.file_name())
        .map(|(source, _)| source)
}

/// Remove a directory if it is empty, and return whether it was.
fn remove_empty_directory(directory: &Path) -> io::Result<bool> {
    let Err(error) = fs::remove_dir(directory) else {
        return Ok(true);
    };
    match fs::read_dir(directory).map(|mut entries| entries.next().is_none()) {
        Ok(true) => {}
        Ok(false) => return Ok(false),
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(error),
    }
    #[cfg(windows)]
    {
        // Windows refuses to remove a read-only directory.
        let permissions = fs::symlink_metadata(directory)?.permissions();
        if permissions.readonly() {
            let mut writable = permissions.clone();
            #[expect(
                clippy::permissions_set_readonly_false,
                reason = "it only clears the read-only attribute on Windows"
            )]
            writable.set_readonly(false);
            fs::set_permissions(directory, writable)?;
            return fs::remove_dir(directory).map(|()| true).inspect_err(|_| {
                let _ = fs::set_permissions(directory, permissions);
            });
        }
    }
    Err(error)
}

#[cfg(test)]
mod test_remove_empty_directory {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    #[test]
    fn only_an_empty_directory_is_removed() {
        let tree = TempTree::new();
        tree.file("full/clip.mkv");
        assert!(remove_empty_directory(&tree.dir("empty")).unwrap());
        assert!(!remove_empty_directory(&tree.join("full")).unwrap());
        assert_eq!(tree.files(), ["full/clip.mkv"]);
        assert!(!tree.exists("empty"));
    }

    #[test]
    fn a_directory_that_is_gone_is_no_error() {
        let tree = TempTree::new();
        assert!(!remove_empty_directory(&tree.join("gone")).unwrap());
    }

    #[test]
    fn a_directory_that_cannot_be_read_is_an_error() {
        let tree = TempTree::new();
        remove_empty_directory(&tree.file("clip.mkv")).unwrap_err();
        assert!(tree.exists("clip.mkv"));
    }
}

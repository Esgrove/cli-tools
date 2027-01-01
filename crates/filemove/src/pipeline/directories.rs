//! The directories of a running job.
//!
//! A directory moves with one rename when that is possible.
//! Otherwise its target is created before the files arrive, and a move removes its source after the last one left.

use std::fs;
use std::io;
use std::path::PathBuf;

use cli_tools_common::{OverwritePolicy, PathChange};

use super::Run;
use crate::job::{FileOutcome, FileResult};
use crate::observer::TransferEvent;
use crate::planner::PlannedDirectory;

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

    /// Create the target of a directory, and report it to the filefind index, which leaves an entry that it already has.
    ///
    /// Its time is left out, since it changes with every file that arrives.
    pub(super) fn create_directory(&self, directory: &PlannedDirectory) -> io::Result<()> {
        fs::create_dir_all(&directory.target)?;
        let change = PathChange::created_directory(&directory.target, None);
        self.environment.observer.on_event(TransferEvent::Changed(&change));
        Ok(())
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

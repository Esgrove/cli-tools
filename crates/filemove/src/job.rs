//! The model of one transfer: what is copied or moved, where it goes, and what became of it.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::{fmt, fs};

use cli_tools_common::{TargetReservations, paths_refer_to_same_entry};
use serde::{Deserialize, Serialize};

use crate::conflict::free_numbered_path;
use crate::options::TransferOptions;

/// Number that identifies a job in the queue and in the journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct JobId(pub u64);

/// One file or directory that a job transfers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSource {
    /// Absolute path of the file or directory.
    pub path: PathBuf,
    /// Where it goes below the target directory of the job, usually its own name.
    pub relative_target: PathBuf,
}

/// A copy or a move of files and directories into one target directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferJob {
    /// Whether the sources are kept.
    pub operation: Operation,
    /// The files and directories to transfer.
    pub sources: Vec<JobSource>,
    /// Absolute path of the directory that receives the sources. It is created when it is missing.
    pub target: PathBuf,
    /// How the files are transferred.
    pub options: TransferOptions,
    /// Source files that are left out, because they were removed from the job before it started.
    pub excluded: BTreeSet<PathBuf>,
}

/// What became of one file, with its paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileResult {
    /// Absolute path of the source.
    pub source: PathBuf,
    /// Absolute path of the target.
    pub target: PathBuf,
    /// Size of the source in bytes.
    pub size: u64,
    /// What happened to the file.
    pub outcome: FileOutcome,
}

/// Whether a transfer keeps its sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Operation {
    /// The sources stay where they are.
    Copy,
    /// Each source is removed once its target is complete and verified.
    Move,
}

/// Where a job is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum JobState {
    /// In the queue, not started yet.
    Waiting,
    /// Transferring files.
    Running,
    /// Started and holding still until it is resumed.
    Paused,
    /// Every file was handled, although some may have failed or been skipped.
    Finished,
    /// Stopped by the user before every file was handled.
    Cancelled,
    /// Stopped by a problem that concerns the whole job, such as a full drive.
    Failed,
}

/// What happened to one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileOutcome {
    /// The bytes were copied, and the source was removed if the job is a move.
    Copied {
        /// Whether the copy was compared with its source.
        verified: bool,
    },
    /// The file was renamed on its volume without copying any bytes.
    Renamed,
    /// The file was left alone, for the given reason.
    Skipped(String),
    /// The file could not be transferred, for the given reason. Its source is kept.
    Failed(String),
}

impl fmt::Display for JobId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl JobSource {
    /// A source that keeps its own name in the target directory.
    ///
    /// Returns `None` for a path without a name, such as the root of a drive.
    #[must_use]
    pub fn new(path: PathBuf) -> Option<Self> {
        let relative_target = PathBuf::from(path.file_name()?);
        Some(Self { path, relative_target })
    }
}

impl TransferJob {
    /// Create a job that transfers `sources` into the directory `target`.
    ///
    /// Relative paths are resolved against the current directory,
    /// since another process may run the job.
    ///
    /// # Errors
    /// Returns an error if there are no sources, a source has no name, or a path cannot be made absolute.
    pub fn new(
        operation: Operation,
        sources: impl IntoIterator<Item = PathBuf>,
        target: &Path,
        options: TransferOptions,
    ) -> anyhow::Result<Self> {
        let sources = sources
            .into_iter()
            .map(|source| {
                let absolute = std::path::absolute(&source)?;
                JobSource::new(absolute)
                    .ok_or_else(|| anyhow::anyhow!("Cannot transfer a path without a name: {}", source.display()))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        anyhow::ensure!(!sources.is_empty(), "There is nothing to transfer");
        Ok(Self {
            operation,
            sources,
            target: std::path::absolute(target)?,
            options,
            excluded: BTreeSet::new(),
        })
    }

    /// The same job with a free name for every source that is copied into its own directory,
    /// or `None` when there is no such source.
    #[must_use]
    pub fn with_free_names(&self) -> Option<Self> {
        if self.operation != Operation::Copy {
            return None;
        }
        let mut job = self.clone();
        let mut is_changed = false;
        let mut taken = TargetReservations::new();
        for source in &mut job.sources {
            let target = self.target.join(&source.relative_target);
            if !paths_refer_to_same_entry(&source.path, &target) {
                taken.reserve(&target);
                continue;
            }
            let is_directory = fs::symlink_metadata(&source.path).is_ok_and(|metadata| metadata.is_dir());
            let free = free_numbered_path(&target, is_directory, |path| {
                fs::symlink_metadata(path).is_err() && taken.reserve(path)
            });
            if let Some(relative_target) = free.as_deref().and_then(|free| free.strip_prefix(&self.target).ok()) {
                source.relative_target = relative_target.to_path_buf();
                is_changed = true;
            }
        }
        is_changed.then_some(job)
    }

    /// Check a job that came from another process.
    ///
    /// # Errors
    /// Returns an error if it has no sources, a path is not absolute, or a source would end up outside the target.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.sources.is_empty(), "There is nothing to transfer");
        let is_below_target = |path: &Path| {
            let mut components = path.components().peekable();
            components.peek().is_some() && components.all(|component| matches!(component, Component::Normal(_)))
        };
        anyhow::ensure!(
            self.target.is_absolute(),
            "The target is not absolute: {}",
            self.target.display()
        );
        for source in &self.sources {
            anyhow::ensure!(
                source.path.is_absolute() && is_below_target(&source.relative_target),
                "Cannot transfer {} to {}",
                source.path.display(),
                source.relative_target.display()
            );
        }
        Ok(())
    }

    /// Create a job that transfers the failed files of this job again, or `None` when nothing failed.
    ///
    /// The files go to the same targets, also when they are deep inside a source directory.
    #[must_use]
    pub fn retry_failed(&self, results: &[FileResult]) -> Option<Self> {
        let sources: Vec<JobSource> = results
            .iter()
            .filter(|result| matches!(result.outcome, FileOutcome::Failed(_)))
            .filter_map(|result| {
                let relative_target = result.target.strip_prefix(&self.target).ok()?.to_path_buf();
                Some(JobSource {
                    path: result.source.clone(),
                    relative_target,
                })
            })
            .collect();
        if sources.is_empty() {
            return None;
        }
        Some(Self {
            sources,
            ..self.clone()
        })
    }
}

impl fmt::Display for Operation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Copy => "copy",
            Self::Move => "move",
        })
    }
}

impl JobState {
    /// Whether the job is done and will not transfer anything more.
    #[must_use]
    pub const fn is_final(self) -> bool {
        matches!(self, Self::Finished | Self::Cancelled | Self::Failed)
    }
}

#[cfg(test)]
mod test_transfer_job {
    use super::*;

    fn job(sources: &[&str]) -> anyhow::Result<TransferJob> {
        TransferJob::new(
            Operation::Copy,
            sources.iter().map(PathBuf::from),
            Path::new("target"),
            TransferOptions::default(),
        )
    }

    #[test]
    fn a_job_from_elsewhere_stays_below_its_target() {
        let valid = job(&["directory/file.txt"]).unwrap();
        valid.validate().unwrap();
        for relative_target in ["", "..", "a/../../b", "/b"] {
            let mut job = valid.clone();
            job.sources[0].relative_target = PathBuf::from(relative_target);
            assert!(job.validate().is_err(), "{relative_target}");
        }
        let mut deep = valid.clone();
        deep.sources[0].relative_target = PathBuf::from("a/b/c.txt");
        deep.validate().unwrap();
        let relative = TransferJob {
            target: PathBuf::from("target"),
            ..valid.clone()
        };
        relative.validate().unwrap_err();
        let empty = TransferJob {
            sources: Vec::new(),
            ..valid
        };
        empty.validate().unwrap_err();
    }

    #[test]
    fn paths_become_absolute_and_sources_keep_their_names() {
        let job = job(&["directory/file.txt", "other"]).unwrap();
        assert!(job.target.is_absolute());
        assert!(job.sources.iter().all(|source| source.path.is_absolute()));
        let names: Vec<_> = job
            .sources
            .iter()
            .map(|source| source.relative_target.clone())
            .collect();
        assert_eq!(names, [PathBuf::from("file.txt"), PathBuf::from("other")]);
    }

    #[test]
    fn a_job_needs_sources_with_names() {
        job(&[]).unwrap_err();
        let root = if cfg!(windows) { r"C:\" } else { "/" };
        job(&[root]).unwrap_err();
    }

    #[test]
    fn retrying_keeps_the_nested_targets_of_the_failed_files() {
        let job = job(&["show"]).unwrap();
        let result = |name: &str, outcome| FileResult {
            source: job.sources[0].path.join(name),
            target: job.target.join("show").join(name),
            size: 1,
            outcome,
        };
        let results = [
            result("season/one.mkv", FileOutcome::Failed("read error".to_string())),
            result("season/two.mkv", FileOutcome::Copied { verified: true }),
            result("season/three.mkv", FileOutcome::Skipped("exists".to_string())),
        ];

        let retry = job.retry_failed(&results).unwrap();

        assert_eq!(retry.target, job.target);
        assert_eq!(
            retry.sources,
            [JobSource {
                path: job.sources[0].path.join("season/one.mkv"),
                relative_target: PathBuf::from("show/season/one.mkv"),
            }]
        );
        assert_eq!(job.retry_failed(&results[1..]), None);
    }
}

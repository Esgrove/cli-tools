//! The paths of the files of a job as the file list shows them, without drawing.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use cli_tools_common::path_to_filename_string;
use cli_tools_filemove::TransferJob;

/// Where the files of a job come from and go to.
#[derive(Debug, Default)]
pub struct JobPaths {
    /// The files and directories that the job transfers.
    sources: HashSet<PathBuf>,
    /// The directory that receives them.
    target: PathBuf,
}

impl JobPaths {
    /// Remember the paths of a job.
    pub fn new(job: &TransferJob) -> Self {
        Self {
            sources: job.sources.iter().map(|source| source.path.clone()).collect(),
            target: job.target.clone(),
        }
    }

    /// A source file below the directory that the job transfers, or the name of a file that is a source itself.
    pub fn describe_source(&self, file: &Path) -> String {
        if self.sources.contains(file) {
            return path_to_filename_string(file);
        }
        file.ancestors()
            .skip(1)
            .find(|directory| self.sources.contains(*directory))
            .and_then(|directory| file.strip_prefix(directory).ok())
            .map_or_else(|| path_to_filename_string(file), |path| path.display().to_string())
    }

    /// A target file below the target directory of the job.
    pub fn describe_target(&self, file: &Path) -> String {
        file.strip_prefix(&self.target).unwrap_or(file).display().to_string()
    }
}

#[cfg(test)]
mod test_job_paths {
    use std::collections::BTreeSet;

    use cli_tools_filemove::{JobSource, Operation, TransferOptions};

    use super::*;

    /// The paths of a job into "/to" with these sources, each with its place below the target.
    fn paths(sources: &[(&str, &str)]) -> JobPaths {
        JobPaths::new(&TransferJob {
            operation: Operation::Copy,
            sources: sources
                .iter()
                .map(|(path, relative_target)| JobSource {
                    path: PathBuf::from(path),
                    relative_target: PathBuf::from(relative_target),
                })
                .collect(),
            target: PathBuf::from("/to"),
            options: TransferOptions::default(),
            excluded: BTreeSet::new(),
        })
    }

    /// A path as the system writes it.
    fn native(path: &str) -> String {
        path.split('/').collect::<PathBuf>().display().to_string()
    }

    #[test]
    fn a_nested_file_is_shown_below_its_source() {
        let paths = paths(&[("/from/clips", "clips"), ("/from/photos", "photos")]);
        let first = Path::new("/from/clips/monday/intro.mkv");
        let second = Path::new("/from/clips/tuesday/intro.mkv");
        assert_eq!(paths.describe_source(first), native("monday/intro.mkv"));
        assert_eq!(paths.describe_source(second), native("tuesday/intro.mkv"));
        assert_eq!(
            paths.describe_target(Path::new("/to/clips/monday/intro.mkv")),
            native("clips/monday/intro.mkv")
        );
    }

    #[test]
    fn a_file_that_is_a_source_keeps_its_name() {
        // The directory around the file is a source too.
        let paths = paths(&[("/from/clips", "clips"), ("/from/clips/monday/intro.mkv", "intro.mkv")]);
        let file = Path::new("/from/clips/monday/intro.mkv");
        assert_eq!(paths.describe_source(file), "intro.mkv");
        assert_eq!(paths.describe_target(Path::new("/to/intro.mkv")), "intro.mkv");
    }

    #[test]
    fn a_retried_file_shows_where_it_goes() {
        let paths = paths(&[
            ("/from/clips/monday/raw/intro.mkv", "clips/monday/raw/intro.mkv"),
            ("/from/clips/tuesday/raw/intro.mkv", "clips/tuesday/raw/intro.mkv"),
        ]);
        let file = Path::new("/from/clips/tuesday/raw/intro.mkv");
        assert_eq!(paths.describe_source(file), "intro.mkv");
        assert_eq!(
            paths.describe_target(Path::new("/to/clips/tuesday/raw/intro.mkv")),
            native("clips/tuesday/raw/intro.mkv")
        );
    }

    #[test]
    fn a_path_outside_of_the_job_stays_readable() {
        let paths = JobPaths::default();
        assert_eq!(paths.describe_source(Path::new("/from/intro.mkv")), "intro.mkv");
        let elsewhere = Path::new("/elsewhere/intro.mkv");
        assert_eq!(
            self::paths(&[]).describe_target(elsewhere),
            elsewhere.display().to_string()
        );
    }
}

//! Deciding when the window calls for the user: a job asks something or ends with files that failed.
//!
//! Nothing here draws or knows about a window.

use std::collections::HashMap;
use std::path::PathBuf;

use cli_tools_filemove::{JobId, JobState};

use crate::job_row::JobRow;

/// What the user was called for already.
#[derive(Debug, Default)]
pub struct Attention {
    /// The concern of each job that has one, or `None` before the first look at the jobs.
    known: Option<HashMap<JobId, Concern>>,
}

/// Why a job needs the user.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Concern {
    /// It asks about this source file.
    Question(PathBuf),
    /// It failed, or some of its files did.
    Failure,
}

impl Attention {
    /// Look at the jobs, and return whether one of them needs the user for something new.
    ///
    /// The first look finds the jobs of an earlier start, whose problems are old.
    pub fn is_needed(&mut self, rows: &[JobRow]) -> bool {
        let concerns: HashMap<JobId, Concern> = rows
            .iter()
            .filter_map(|row| Some((row.id(), Concern::of(row)?)))
            .collect();
        let is_needed = self
            .known
            .as_ref()
            .is_some_and(|known| concerns.iter().any(|(id, concern)| known.get(id) != Some(concern)));
        self.known = Some(concerns);
        is_needed
    }
}

impl Concern {
    /// The concern of a job. One that goes on with files that failed has none yet, since it may still ask.
    fn of(row: &JobRow) -> Option<Self> {
        if let Some(conflict) = &row.status.conflict {
            return Some(Self::Question(conflict.source.path.clone()));
        }
        match row.status.state {
            JobState::Failed => Some(Self::Failure),
            JobState::Finished if row.status.progress.files_failed > 0 => Some(Self::Failure),
            _ => None,
        }
    }
}

#[cfg(test)]
mod test_attention {
    use cli_tools_filemove::{Conflict, ConflictFile};

    use super::*;
    use crate::test_helpers::job_status;

    fn row(id: u64, state: JobState, files_failed: u64) -> JobRow {
        let mut status = job_status(id, state);
        status.progress.files_failed = files_failed;
        JobRow::new(status)
    }

    /// A running job that asks about a file.
    fn asking(id: u64, name: &str) -> JobRow {
        let file = |directory: &str| ConflictFile {
            path: PathBuf::from(directory).join(name),
            size: 1,
            modified: None,
        };
        let mut row = row(id, JobState::Running, 0);
        row.status.conflict = Some(Conflict {
            source: file("from"),
            target: file("to"),
        });
        row
    }

    /// Jobs that were looked at once without any problem.
    fn attention() -> Attention {
        let mut attention = Attention::default();
        assert!(!attention.is_needed(&[]));
        attention
    }

    #[test]
    fn each_question_calls_once() {
        let mut attention = attention();
        assert!(!attention.is_needed(&[row(1, JobState::Running, 0)]));
        assert!(attention.is_needed(&[asking(1, "one.txt")]));
        assert!(!attention.is_needed(&[asking(1, "one.txt")]));
        assert!(attention.is_needed(&[asking(1, "two.txt")]));
        assert!(attention.is_needed(&[asking(1, "two.txt"), asking(2, "two.txt")]));
        // An answered question is no reason to call, and the same file can be asked about again.
        assert!(!attention.is_needed(&[row(1, JobState::Running, 0), asking(2, "two.txt")]));
        assert!(attention.is_needed(&[asking(1, "two.txt"), asking(2, "two.txt")]));
    }

    #[test]
    fn each_failure_calls_once() {
        let mut attention = attention();
        // The job goes on, so the failed file can wait until its end.
        assert!(!attention.is_needed(&[row(1, JobState::Running, 1)]));
        assert!(attention.is_needed(&[row(1, JobState::Finished, 1)]));
        assert!(!attention.is_needed(&[row(1, JobState::Finished, 1)]));
        assert!(attention.is_needed(&[row(1, JobState::Finished, 1), row(2, JobState::Failed, 0)]));
        // A failed job that was continued can fail again.
        assert!(!attention.is_needed(&[row(2, JobState::Running, 0)]));
        assert!(attention.is_needed(&[row(2, JobState::Failed, 0)]));
    }

    #[test]
    fn jobs_without_a_problem_never_call() {
        let mut attention = attention();
        for state in [
            JobState::Waiting,
            JobState::Running,
            JobState::Paused,
            JobState::Finished,
            JobState::Cancelled,
        ] {
            assert!(!attention.is_needed(&[row(1, state, 0)]), "{state:?}");
        }
        // The user stopped this one.
        assert!(!attention.is_needed(&[row(1, JobState::Cancelled, 1)]));
    }

    #[test]
    fn problems_of_an_earlier_start_are_old() {
        let mut attention = Attention::default();
        let failed = [row(1, JobState::Failed, 0), row(2, JobState::Finished, 3)];
        assert!(!attention.is_needed(&failed));
        assert!(!attention.is_needed(&failed));
    }
}

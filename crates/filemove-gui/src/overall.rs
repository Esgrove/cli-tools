//! The progress of all jobs together, for the title bar and the taskbar button.

use cli_tools_filemove::JobState;

use crate::app::APP_TITLE;
use crate::job_row::{JobRow, format_percent, format_speed, join_present};

/// The progress of the jobs that are not finished.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct OverallProgress {
    /// What the taskbar button shows.
    pub kind: ProgressKind,
    /// The part of all bytes that is done from 0 to 1, or `None` while a size is still being counted.
    pub fraction: Option<f32>,
    /// Speed of the running jobs together in bytes per second.
    speed: Option<u64>,
}

/// How the jobs are doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProgressKind {
    /// No job has started.
    #[default]
    Idle,
    /// Files are transferred.
    Running,
    /// Every started job is held still, or one waits for an answer.
    Paused,
    /// A job that goes on has files that failed.
    Failing,
}

impl OverallProgress {
    /// Add up the jobs that started and are not finished.
    pub fn of(rows: &[JobRow]) -> Self {
        let started: Vec<&JobRow> = rows
            .iter()
            .filter(|row| !row.status.state.is_final() && !row.can_move())
            .collect();
        if started.is_empty() {
            return Self::default();
        }
        let has = |condition: fn(&JobRow) -> bool| started.iter().any(|row| condition(row));
        let kind = if has(|row| row.status.progress.files_failed > 0) {
            ProgressKind::Failing
        } else if has(|row| row.status.conflict.is_some()) || !has(|row| row.status.state == JobState::Running) {
            ProgressKind::Paused
        } else {
            ProgressKind::Running
        };
        let progress = || started.iter().map(|row| &row.status.progress);
        let total: u64 = progress().map(|progress| progress.bytes_total).sum();
        let done: u64 = progress().map(|progress| progress.bytes_done).sum();
        let is_known = total > 0 && progress().all(|progress| progress.is_planned);
        Self {
            kind,
            fraction: is_known.then(|| (done as f64 / total as f64).min(1.0) as f32),
            speed: started.iter().filter_map(|row| row.speed()).reduce(u64::saturating_add),
        }
    }

    /// The title of the window, with the progress first since the taskbar cuts off the end.
    pub fn title(&self) -> String {
        let progress = join_present(&[self.fraction.map(format_percent), self.speed.map(format_speed)]);
        if progress.is_empty() {
            APP_TITLE.to_string()
        } else {
            format!("{progress} - {APP_TITLE}")
        }
    }
}

#[cfg(test)]
mod test_overall_progress {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use cli_tools_filemove::{JobId, JobSnapshot, JobStatus, Operation, TransferOptions};

    use super::*;

    const MIB: u64 = 1024 * 1024;

    /// A job of 100 MiB.
    fn row(state: JobState, mebibytes_done: u64) -> JobRow {
        JobRow::new(JobStatus {
            id: JobId(1),
            operation: Operation::Copy,
            source: PathBuf::from("from"),
            source_count: 1,
            target: PathBuf::from("to"),
            options: TransferOptions::default(),
            state,
            progress: JobSnapshot {
                is_planned: true,
                files_total: 10,
                bytes_total: 100 * MIB,
                bytes_done: mebibytes_done * MIB,
                bytes_copied: mebibytes_done * MIB,
                ..JobSnapshot::default()
            },
            wait: None,
            conflict: None,
            message: None,
        })
    }

    #[test]
    fn finished_and_waiting_jobs_are_left_out() {
        let rows = [row(JobState::Finished, 100), row(JobState::Waiting, 0)];
        assert_eq!(OverallProgress::of(&rows), OverallProgress::default());
        assert_eq!(OverallProgress::of(&rows).title(), "Filemove");
        assert_eq!(OverallProgress::of(&[]), OverallProgress::default());
    }

    #[test]
    fn running_jobs_are_added_up() {
        let start = Instant::now();
        let mut rows = [row(JobState::Running, 0), row(JobState::Running, 0)];
        for (seconds, done) in [(0, 0), (1, 25)] {
            for row in &mut rows {
                let mut status = row.status.clone();
                status.progress.bytes_done = done * MIB;
                status.progress.bytes_copied = done * MIB;
                row.update(status, start + Duration::from_secs(seconds));
            }
        }
        let overall = OverallProgress::of(&rows);
        assert_eq!(overall.kind, ProgressKind::Running);
        assert_eq!(overall.speed, Some(50 * MIB));
        assert!(overall.title().starts_with("25%  "), "{}", overall.title());
        assert!(overall.title().ends_with("/s - Filemove"), "{}", overall.title());
    }

    #[test]
    fn an_unknown_size_leaves_out_the_percentage() {
        let mut rows = [row(JobState::Running, 50), row(JobState::Running, 50)];
        rows[1].status.progress.is_planned = false;
        assert_eq!(OverallProgress::of(&rows).fraction, None);
    }

    #[test]
    fn paused_and_failing_jobs_are_told_apart() {
        let mut rows = [row(JobState::Paused, 50), row(JobState::Paused, 50)];
        assert_eq!(OverallProgress::of(&rows).kind, ProgressKind::Paused);
        rows[0] = row(JobState::Running, 50);
        assert_eq!(OverallProgress::of(&rows).kind, ProgressKind::Running);
        rows[0].status.progress.files_failed = 1;
        assert_eq!(OverallProgress::of(&rows).kind, ProgressKind::Failing);
    }
}

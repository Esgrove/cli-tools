//! What a row of the job list shows, computed from the updates of the queue.
//!
//! Nothing here draws or knows about a window.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use cli_tools_common::format_size;
use cli_tools_filemove::{JobId, JobSnapshot, JobState, JobStatus};

/// Time that one value of the speed history covers.
const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

/// Number of values in the speed history, the width of the graph.
pub const HISTORY_LENGTH: usize = 240;

/// Number of values that the shown speed is the average of.
const SPEED_SAMPLES: usize = 4;

/// Number of values that the time left is computed from, which keeps it from jumping around.
const TIME_LEFT_SAMPLES: usize = 20;

/// Longest time left that is worth showing.
const LONGEST_TIME_LEFT: Duration = Duration::from_hours(100);

/// One row of the list.
#[derive(Debug)]
pub struct JobRow {
    /// The job as the queue last reported it.
    pub status: JobStatus,
    /// Its speed over time.
    pub history: SpeedHistory,
}

/// The speed of a job over the last minutes, in bytes per second. The newest value is the last one.
#[derive(Debug, Default)]
pub struct SpeedHistory {
    /// One value per interval.
    speeds: VecDeque<u64>,
    /// When and at which byte count the current interval started. There is none while the job does not run.
    start: Option<SpeedMark>,
}

/// A byte count at one moment.
#[derive(Debug, Clone, Copy)]
struct SpeedMark {
    /// The moment.
    time: Instant,
    /// Bytes copied until then.
    bytes: u64,
}

impl JobRow {
    /// Create the row of a job.
    #[must_use]
    pub fn new(status: JobStatus) -> Self {
        Self {
            status,
            history: SpeedHistory::default(),
        }
    }

    /// The number of the job.
    #[must_use]
    pub const fn id(&self) -> JobId {
        self.status.id
    }

    /// Take over the state of the job at `time`.
    pub fn update(&mut self, status: JobStatus, time: Instant) {
        self.status = status;
        if self.status.state == JobState::Running {
            self.history.record(self.status.progress.bytes_copied, time);
        } else {
            self.history.interrupt();
        }
    }

    /// The part that is done from 0 to 1, or `None` before the whole job is known.
    #[must_use]
    pub fn fraction(&self) -> Option<f32> {
        fraction(&self.status.progress)
    }

    /// The current speed in bytes per second, while the job copies.
    #[must_use]
    pub fn speed(&self) -> Option<u64> {
        self.is_running().then(|| self.history.average(SPEED_SAMPLES))?
    }

    /// How long the rest takes at the speed of the last seconds.
    #[must_use]
    pub fn time_left(&self) -> Option<Duration> {
        let progress = &self.status.progress;
        if !progress.is_planned || !self.is_running() {
            return None;
        }
        let speed = self.history.average(TIME_LEFT_SAMPLES).filter(|speed| *speed > 0)?;
        let left = Duration::from_secs(progress.bytes_total.saturating_sub(progress.bytes_done) / speed);
        (left < LONGEST_TIME_LEFT).then_some(left)
    }

    /// What the job is doing, with the number of files that failed.
    #[must_use]
    pub fn state_text(&self) -> String {
        let state = self.status.describe_state();
        match self.status.progress.files_failed {
            0 => state,
            count => format!("{state}, {} failed", count_files(count)),
        }
    }

    /// The numbers on the right of the first line: the time left, the percentage, and the speed.
    #[must_use]
    pub fn rate_text(&self) -> String {
        join_present(&[
            self.time_left().map(|time| format!("{} left", format_time_left(time))),
            self.fraction().map(format_percent),
            self.speed().map(format_speed),
        ])
    }

    /// The numbers on the right of the second line: the bytes.
    #[must_use]
    pub fn bytes_text(&self) -> String {
        let progress = &self.status.progress;
        if progress.files_total == 0 {
            return String::new();
        }
        format!(
            "{} of {}",
            format_size(progress.bytes_done),
            format_size(progress.bytes_total)
        )
    }

    /// The numbers on the right of the third line: the files.
    #[must_use]
    pub fn files_text(&self) -> String {
        let progress = &self.status.progress;
        let left = files_left(progress);
        join_present(&[
            (progress.files_verified > 0).then(|| format!("{} verified", progress.files_verified)),
            (progress.files_skipped > 0).then(|| format!("{} skipped", progress.files_skipped)),
            (progress.files_total > 0).then(|| match left {
                0 => count_files(progress.files_total),
                left => format!("{} left", count_files(left)),
            }),
        ])
    }

    /// Whether the job can be held still.
    #[must_use]
    pub const fn can_pause(&self) -> bool {
        matches!(self.status.state, JobState::Waiting | JobState::Running)
    }

    /// Whether the job can change its place, which a running job keeps.
    #[must_use]
    pub const fn can_move(&self) -> bool {
        match self.status.state {
            JobState::Waiting => true,
            // A job that was paused while it ran keeps its place, and its files tell it from one that never started.
            JobState::Paused => self.status.progress.files_total == 0,
            _ => false,
        }
    }

    /// Whether the job can go on.
    #[must_use]
    pub const fn can_resume(&self) -> bool {
        matches!(
            self.status.state,
            JobState::Paused | JobState::Cancelled | JobState::Failed
        )
    }

    /// Whether the job ended before all of its files were handled, so removing it takes away the way to continue it.
    #[must_use]
    pub const fn can_continue_after_end(&self) -> bool {
        let progress = &self.status.progress;
        matches!(self.status.state, JobState::Cancelled | JobState::Failed)
            && (!progress.is_planned || files_left(progress) > 0)
    }

    /// Whether the job ended with files that can be tried again. A failed job is continued instead.
    #[must_use]
    pub const fn can_retry(&self) -> bool {
        matches!(self.status.state, JobState::Finished) && self.status.progress.files_failed > 0
    }

    /// Whether files are being transferred.
    fn is_running(&self) -> bool {
        self.status.state == JobState::Running
    }
}

impl SpeedHistory {
    /// The values from the oldest to the newest.
    pub fn speeds(&self) -> impl ExactSizeIterator<Item = u64> + '_ {
        self.speeds.iter().copied()
    }

    /// The average of the newest values, or `None` before the first one.
    #[must_use]
    pub fn average(&self, count: usize) -> Option<u64> {
        let count = count.min(self.speeds.len());
        let sum: u64 = self.speeds.iter().rev().take(count).sum();
        sum.checked_div(count as u64)
    }

    /// Note how many bytes were copied until `time`.
    ///
    /// Intervals without any note in them get the speed of the whole gap.
    fn record(&mut self, bytes: u64, time: Instant) {
        let mark = SpeedMark { time, bytes };
        let Some(start) = self.start else {
            self.start = Some(mark);
            return;
        };
        if bytes < start.bytes {
            // The job was started again and counts from the beginning.
            self.start = Some(mark);
            return;
        }
        let elapsed = time.saturating_duration_since(start.time);
        if elapsed < SAMPLE_INTERVAL {
            return;
        }
        let speed = ((bytes - start.bytes) as f64 / elapsed.as_secs_f64()) as u64;
        let count = (elapsed.as_millis() / SAMPLE_INTERVAL.as_millis()) as usize;
        self.speeds
            .extend(std::iter::repeat_n(speed, count.min(HISTORY_LENGTH)));
        let excess = self.speeds.len().saturating_sub(HISTORY_LENGTH);
        self.speeds.drain(..excess);
        self.start = Some(mark);
    }

    /// Leave out the time until the next note, since the job does not run.
    const fn interrupt(&mut self) {
        self.start = None;
    }
}

/// Bring the rows in line with the jobs of the queue, and keep the speed history of each.
pub fn update_rows(rows: &mut Vec<JobRow>, jobs: Vec<JobStatus>, time: Instant) {
    let mut old = std::mem::take(rows);
    for status in jobs {
        let mut row = old
            .iter()
            .position(|row| row.id() == status.id)
            .map_or_else(|| JobRow::new(status.clone()), |place| old.swap_remove(place));
        row.update(status, time);
        rows.push(row);
    }
}

/// A percentage, which reaches 100 only when everything is done.
pub fn format_percent(fraction: f32) -> String {
    format!("{}%", (fraction * 100.0).floor() as u32)
}

/// A speed.
pub fn format_speed(bytes_per_second: u64) -> String {
    format!("{}/s", format_size(bytes_per_second))
}

/// Join the texts that there are.
pub fn join_present(texts: &[Option<String>]) -> String {
    texts.iter().flatten().cloned().collect::<Vec<_>>().join("  ")
}

/// A number of files.
pub fn count_files(count: u64) -> String {
    match count {
        1 => "1 file".to_string(),
        count => format!("{count} files"),
    }
}

/// The part of a job that is done from 0 to 1, or `None` before the whole job is known.
fn fraction(progress: &JobSnapshot) -> Option<f32> {
    if !progress.is_planned {
        return None;
    }
    let (done, total) = if progress.bytes_total > 0 {
        (progress.bytes_done, progress.bytes_total)
    } else {
        (progress.files_done, progress.files_total)
    };
    if total == 0 {
        return None;
    }
    Some((done as f64 / total as f64).min(1.0) as f32)
}

/// Number of files that need more work.
const fn files_left(progress: &JobSnapshot) -> u64 {
    progress.files_total.saturating_sub(progress.files_done)
}

/// A time as "m:ss" or "h:mm:ss".
fn format_time_left(time: Duration) -> String {
    let seconds = time.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
mod test_job_row {
    use cli_tools_filemove::WaitReason;

    use super::*;
    use crate::test_helpers::job_status;

    const MIB: u64 = 1024 * 1024;

    /// A job of 100 files with 100 MiB that copied this many of them.
    fn running(mebibytes: u64) -> JobStatus {
        let mut status = job_status(1, JobState::Running);
        status.progress = JobSnapshot {
            files_total: 100,
            bytes_total: 100 * MIB,
            is_planned: true,
            files_done: mebibytes,
            bytes_done: mebibytes * MIB,
            bytes_copied: mebibytes * MIB,
            ..JobSnapshot::default()
        };
        status
    }

    fn seconds(count: u64) -> Duration {
        Duration::from_secs(count)
    }

    #[test]
    fn a_running_job_shows_its_rate_and_what_is_left() {
        let start = Instant::now();
        let mut row = JobRow::new(running(0));
        row.update(running(0), start);
        assert_eq!(row.rate_text(), "0%");
        for second in 1..=3 {
            row.update(running(second * 10), start + seconds(second));
        }
        assert_eq!(row.speed(), Some(10 * MIB));
        assert_eq!(row.time_left(), Some(seconds(7)));
        assert_eq!(row.rate_text(), "0:07 left  30%  10.00 MB/s");
        assert_eq!(row.bytes_text(), "30.00 MB of 100.00 MB");
        assert_eq!(row.files_text(), "70 files left");
        assert_eq!(row.state_text(), "Copying");
    }

    #[test]
    fn a_job_that_is_being_planned_shows_no_share() {
        let mut progress = running(10);
        progress.progress.is_planned = false;
        let row = JobRow::new(progress);
        assert_eq!(row.fraction(), None);
        assert_eq!(row.time_left(), None);
        assert_eq!(row.files_text(), "90 files left");
        let row = JobRow::new(job_status(1, JobState::Waiting));
        assert_eq!((row.bytes_text(), row.files_text()), (String::new(), String::new()));
    }

    #[test]
    fn a_stalled_job_drops_to_zero_and_hides_the_time_left() {
        let start = Instant::now();
        let mut row = JobRow::new(running(0));
        row.update(running(0), start);
        row.update(running(10), start + seconds(1));
        row.update(running(10), start + seconds(20));
        assert_eq!(row.speed(), Some(0));
        assert_eq!(row.time_left(), None);
    }

    #[test]
    fn a_pause_is_not_part_of_the_history() {
        let start = Instant::now();
        let mut row = JobRow::new(running(0));
        row.update(running(0), start);
        row.update(running(10), start + seconds(1));
        let mut paused = running(10);
        paused.state = JobState::Paused;
        row.update(paused, start + seconds(2));
        assert_eq!(row.speed(), None);
        row.update(running(10), start + seconds(60));
        row.update(running(20), start + seconds(61));
        assert_eq!(row.history.speeds().collect::<Vec<_>>(), [10 * MIB; 4]);
    }

    #[test]
    fn the_history_keeps_only_the_newest_values() {
        let start = Instant::now();
        let mut history = SpeedHistory::default();
        history.record(0, start);
        history.record(MIB, start + SAMPLE_INTERVAL / 2);
        assert_eq!(history.average(SPEED_SAMPLES), None);
        for number in 1..=HISTORY_LENGTH as u32 + 10 {
            history.record(u64::from(number) * MIB, start + SAMPLE_INTERVAL * number);
        }
        assert_eq!(history.speeds().len(), HISTORY_LENGTH);
        assert_eq!(history.average(HISTORY_LENGTH), Some(2 * MIB));
        // A job that starts again counts from zero.
        history.record(0, start + seconds(3600));
        assert_eq!(history.speeds().len(), HISTORY_LENGTH);
    }

    #[test]
    fn the_state_counts_failures() {
        let mut failing = running(10);
        failing.progress.files_failed = 1;
        failing.progress.files_verified = 9;
        failing.progress.files_skipped = 2;
        let row = JobRow::new(failing.clone());
        assert_eq!(row.state_text(), "Copying, 1 file failed");
        assert_eq!(row.files_text(), "9 verified  2 skipped  90 files left");
        failing.progress.files_failed = 2;
        assert_eq!(JobRow::new(failing).state_text(), "Copying, 2 files failed");
        let mut waiting = job_status(5, JobState::Waiting);
        waiting.wait = Some(WaitReason::Job(JobId(4)));
        assert_eq!(JobRow::new(waiting).state_text(), "Awaiting job 4");
    }

    #[test]
    fn only_a_job_with_files_left_can_continue_after_its_end() {
        let can_continue = |state, mebibytes| {
            let mut status = running(mebibytes);
            status.state = state;
            JobRow::new(status).can_continue_after_end()
        };
        for state in [JobState::Cancelled, JobState::Failed] {
            assert!(can_continue(state, 99), "{state:?}");
            assert!(!can_continue(state, 100), "{state:?}");
            // Nobody knows what is left of a job that was not planned.
            assert!(JobRow::new(job_status(1, state)).can_continue_after_end(), "{state:?}");
        }
        for state in [
            JobState::Finished,
            JobState::Running,
            JobState::Paused,
            JobState::Waiting,
        ] {
            assert!(!can_continue(state, 50), "{state:?}");
        }
    }

    #[test]
    fn empty_files_count_by_their_number() {
        let mut empty = running(50);
        empty.progress.bytes_total = 0;
        assert_eq!(JobRow::new(empty).fraction(), Some(0.5));
        assert_eq!(format_percent(0.9999), "99%");
        assert_eq!(format_percent(1.0), "100%");
    }

    #[test]
    fn times_show_hours_only_when_there_are_any() {
        assert_eq!(format_time_left(seconds(5)), "0:05");
        assert_eq!(format_time_left(seconds(754)), "12:34");
        assert_eq!(format_time_left(seconds(3 * 3600 + 65)), "3:01:05");
    }

    #[test]
    fn rows_follow_the_queue_and_keep_their_history() {
        let start = Instant::now();
        let mut rows = Vec::new();
        update_rows(&mut rows, vec![running(0), job_status(2, JobState::Waiting)], start);
        update_rows(
            &mut rows,
            vec![job_status(3, JobState::Waiting), running(10)],
            start + seconds(1),
        );
        assert_eq!(rows.iter().map(JobRow::id).collect::<Vec<_>>(), [JobId(3), JobId(1)]);
        assert_eq!(rows[1].speed(), Some(10 * MIB));
        update_rows(&mut rows, Vec::new(), start);
        assert!(rows.is_empty());
    }
}

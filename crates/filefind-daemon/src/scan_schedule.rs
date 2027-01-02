//! Choosing when the running daemon scans, and why.
//!
//! [`ScanSchedule`] holds the intervals, the times of the last scan and the last check for returned roots,
//! the roots that were unavailable, and the failures of each drive, which wait longer each time they repeat.
//! It reads no clock, so every method takes the current time as an argument.

use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant};

/// Shortest and longest wait in seconds before a failed or unavailable root is tried again.
const RETRY_INTERVAL_SECONDS: (u64, u64) = (5, 60);

/// When the daemon scans next.
#[derive(Debug)]
pub struct ScanSchedule {
    /// Interval of the periodic scans of watched paths.
    scan_interval: Duration,
    /// When the last scan started or ended.
    last_scan: Instant,
    /// When the daemon last checked whether a drive or a root is back.
    last_root_check: Instant,
    /// Configured roots that could not be accessed when they were scanned last.
    unavailable_roots: BTreeSet<String>,
    /// Failures of each drive since its journal was last followed without one.
    drive_failures: HashMap<char, DriveFailures>,
}

/// What the daemon knows about its roots in one pass of its loop.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent fact about the daemon"
)]
#[derive(Debug, Default, Clone, Copy)]
pub struct ScanConditions {
    /// Changes of this pass could not be applied, or a failed drive has waited long enough.
    pub live_failure: bool,
    /// An earlier failure still waits for a scan.
    pub needs_recovery: bool,
    /// Monitoring is paused.
    pub is_paused: bool,
    /// A file watcher runs.
    pub has_watcher: bool,
    /// The file watcher may have missed changes.
    pub watcher_requests_scan: bool,
}

/// The failures of one drive in a row.
#[derive(Debug, Clone, Copy)]
struct DriveFailures {
    /// Number of failures.
    count: u32,
    /// When a scan may recover the drive.
    retry_at: Instant,
}

/// Why a scan starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanReason {
    /// Changes were lost, so the index no longer matches the disk.
    Recovery,
    /// The watcher may have missed changes of the watched paths.
    WatcherRequest,
    /// The scan interval of the watched paths has passed.
    Periodic,
}

impl ScanSchedule {
    /// Create a schedule with the `scan_interval_seconds` of the config, as if a scan had just ended.
    pub fn new(scan_interval_seconds: u64, now: Instant) -> Self {
        Self {
            scan_interval: Duration::from_secs(scan_interval_seconds),
            last_scan: now,
            last_root_check: now,
            unavailable_roots: BTreeSet::new(),
            drive_failures: HashMap::new(),
        }
    }

    /// The scan to start at `now`, if any.
    pub fn next_scan(&self, conditions: ScanConditions, now: Instant) -> Option<ScanReason> {
        let elapsed = now.saturating_duration_since(self.last_scan);
        let can_retry = elapsed >= self.retry_interval();
        if !conditions.is_paused && (conditions.live_failure || conditions.needs_recovery && can_retry) {
            return Some(ScanReason::Recovery);
        }
        if conditions.is_paused || !conditions.has_watcher {
            return None;
        }
        if elapsed >= self.scan_interval.max(Duration::from_secs(1)) {
            return Some(ScanReason::Periodic);
        }
        conditions.watcher_requests_scan.then_some(ScanReason::WatcherRequest)
    }

    /// Record that a scan started or ended at `now`.
    pub const fn record_scan(&mut self, now: Instant) {
        self.last_scan = now;
    }

    /// Whether to check at `now` if absent drives and unavailable roots are back,
    /// which also starts the wait for the next check.
    pub fn take_root_check(&mut self, now: Instant) -> bool {
        let is_due = now.saturating_duration_since(self.last_root_check) >= self.retry_interval();
        if is_due {
            self.last_root_check = now;
        }
        is_due
    }

    /// Replace the unavailable roots with those of a scan of every configured root.
    pub fn set_unavailable_roots(&mut self, roots: impl IntoIterator<Item = String>) {
        self.unavailable_roots = roots.into_iter().collect();
    }

    /// Add roots that could not be scanned.
    pub fn add_unavailable_roots(&mut self, roots: impl IntoIterator<Item = String>) {
        self.unavailable_roots.extend(roots);
    }

    /// Take out the unavailable roots that `is_accessible` finds again, which each need one scan.
    pub fn take_returned_roots(&mut self, is_accessible: impl Fn(&str) -> bool) -> Vec<String> {
        self.unavailable_roots
            .extract_if(.., |root| is_accessible(root))
            .collect()
    }

    /// Record that the journal of `drive` could not be read or applied, or that its monitor did not start.
    ///
    /// The first failure is scanned at once.
    /// The next one waits for the retry interval, and each further one twice as long, up to the scan interval.
    pub fn record_drive_failure(&mut self, drive: char, now: Instant) {
        let retry_interval = self.retry_interval();
        let longest = self.scan_interval.max(retry_interval);
        let count = self
            .drive_failures
            .get(&drive)
            .map_or(1, |failures| failures.count.saturating_add(1));
        let wait = match count {
            1 => Duration::ZERO,
            _ => retry_interval
                .saturating_mul(2_u32.saturating_pow(count - 2))
                .min(longest),
        };
        self.drive_failures.insert(
            drive,
            DriveFailures {
                count,
                retry_at: now + wait,
            },
        );
    }

    /// Record that the journal of `drive` was followed without a failure, or that the drive is gone.
    pub fn record_drive_success(&mut self, drive: char) {
        self.drive_failures.remove(&drive);
    }

    /// Whether a scan may recover the failed `drive` at `now`.
    pub fn is_drive_due(&self, drive: char, now: Instant) -> bool {
        self.drive_failures
            .get(&drive)
            .is_none_or(|failures| now >= failures.retry_at)
    }

    /// Wait before a failed or unavailable root is tried again.
    fn retry_interval(&self) -> Duration {
        let (shortest, longest) = RETRY_INTERVAL_SECONDS;
        self.scan_interval
            .clamp(Duration::from_secs(shortest), Duration::from_secs(longest))
    }
}

#[cfg(test)]
mod test_scan_schedule {
    use super::*;

    const fn seconds(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn live_failure_scans_at_once_and_a_pending_one_after_the_retry_interval() {
        let start = Instant::now();
        let schedule = ScanSchedule::new(3600, start);
        let live = ScanConditions {
            live_failure: true,
            ..ScanConditions::default()
        };
        let pending = ScanConditions {
            needs_recovery: true,
            ..ScanConditions::default()
        };

        assert_eq!(schedule.next_scan(live, start), Some(ScanReason::Recovery));
        assert_eq!(schedule.next_scan(pending, start + seconds(59)), None);
        assert_eq!(
            schedule.next_scan(pending, start + seconds(60)),
            Some(ScanReason::Recovery)
        );
    }

    #[test]
    fn repeated_drive_failures_wait_twice_as_long_up_to_the_scan_interval() {
        let start = Instant::now();
        let mut schedule = ScanSchedule::new(200, start);
        let mut now = start;

        for wait in [0, 60, 120, 200, 200] {
            schedule.record_drive_failure('D', now);
            if wait > 0 {
                assert!(!schedule.is_drive_due('D', now + seconds(wait - 1)), "{wait}");
            }
            now += seconds(wait);
            assert!(schedule.is_drive_due('D', now), "{wait}");
        }

        schedule.record_drive_failure('E', now);
        assert!(schedule.is_drive_due('E', now), "drives wait independently");

        schedule.record_drive_success('D');
        schedule.record_drive_failure('D', now);
        assert!(schedule.is_drive_due('D', now), "a successful poll resets the wait");
    }

    #[test]
    fn recovery_waits_while_paused_and_starts_on_resume() {
        let start = Instant::now();
        let schedule = ScanSchedule::new(10, start);
        let failed = ScanConditions {
            live_failure: true,
            needs_recovery: true,
            ..ScanConditions::default()
        };
        let paused = ScanConditions {
            is_paused: true,
            ..failed
        };

        assert_eq!(schedule.next_scan(paused, start + seconds(100)), None);
        assert_eq!(
            schedule.next_scan(failed, start + seconds(100)),
            Some(ScanReason::Recovery)
        );
    }

    #[test]
    fn unavailable_root_is_scanned_once_when_it_is_back() {
        let start = Instant::now();
        let mut schedule = ScanSchedule::new(3600, start);
        schedule.set_unavailable_roots(["share".to_string(), "disk".to_string()]);

        assert_eq!(schedule.take_returned_roots(|_| false), Vec::<String>::new());
        assert_eq!(
            schedule.next_scan(ScanConditions::default(), start + seconds(3599)),
            None
        );

        assert_eq!(schedule.take_returned_roots(|root| root == "disk"), ["disk"]);
        assert_eq!(
            schedule.take_returned_roots(|root| root == "disk"),
            Vec::<String>::new()
        );

        schedule.add_unavailable_roots(["disk".to_string()]);
        assert_eq!(schedule.take_returned_roots(|_| true), ["disk", "share"]);
    }

    #[test]
    fn watched_paths_scan_on_request_and_at_the_scan_interval() {
        let start = Instant::now();
        let schedule = ScanSchedule::new(600, start);
        let idle = ScanConditions {
            has_watcher: true,
            ..ScanConditions::default()
        };
        let requested = ScanConditions {
            watcher_requests_scan: true,
            ..idle
        };

        assert_eq!(schedule.next_scan(idle, start + seconds(599)), None);
        assert_eq!(schedule.next_scan(requested, start), Some(ScanReason::WatcherRequest));
        assert_eq!(
            schedule.next_scan(requested, start + seconds(600)),
            Some(ScanReason::Periodic)
        );
        let paused = ScanConditions {
            is_paused: true,
            ..requested
        };
        assert_eq!(schedule.next_scan(paused, start + seconds(600)), None);
    }

    #[test]
    fn absent_roots_are_checked_at_the_retry_interval() {
        let start = Instant::now();
        let mut schedule = ScanSchedule::new(1, start);

        assert!(!schedule.take_root_check(start + seconds(4)));
        assert!(schedule.take_root_check(start + seconds(5)));
        assert!(!schedule.take_root_check(start + seconds(9)));
        assert!(schedule.take_root_check(start + seconds(10)));
    }
}

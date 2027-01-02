//! Choosing when the running daemon scans, and why.
//!
//! [`ScanSchedule`] holds the intervals and the times of the last scan and the last check for returned drives.
//! It reads no clock, so every method takes the current time as an argument.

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
    /// When the daemon last checked whether a drive is back.
    last_drive_check: Instant,
}

/// What the daemon knows about its roots in one pass of its loop.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent fact about the daemon"
)]
#[derive(Debug, Default, Clone, Copy)]
pub struct ScanConditions {
    /// Changes of this pass could not be read or applied.
    pub live_failure: bool,
    /// An earlier failure still waits for a scan.
    pub needs_recovery: bool,
    /// A configured root was unavailable or has no watch yet.
    pub has_unavailable_roots: bool,
    /// Monitoring is paused.
    pub is_paused: bool,
    /// A file watcher runs.
    pub has_watcher: bool,
    /// The file watcher may have missed changes.
    pub watcher_requests_scan: bool,
}

/// Why a scan starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanReason {
    /// Changes were lost, so the index no longer matches the disk.
    Recovery,
    /// A root that was unavailable may be back.
    UnavailableRoots,
    /// The watcher may have missed changes of the watched paths.
    WatcherRequest,
    /// The scan interval of the watched paths has passed.
    Periodic,
}

impl ScanSchedule {
    /// Create a schedule with the `scan_interval_seconds` of the config, as if a scan had just ended.
    pub const fn new(scan_interval_seconds: u64, now: Instant) -> Self {
        Self {
            scan_interval: Duration::from_secs(scan_interval_seconds),
            last_scan: now,
            last_drive_check: now,
        }
    }

    /// The scan to start at `now`, if any.
    pub fn next_scan(&self, conditions: ScanConditions, now: Instant) -> Option<ScanReason> {
        let elapsed = now.saturating_duration_since(self.last_scan);
        let can_retry = elapsed >= self.retry_interval();
        if conditions.live_failure || conditions.needs_recovery && can_retry {
            return Some(ScanReason::Recovery);
        }
        if conditions.has_unavailable_roots && can_retry {
            return Some(ScanReason::UnavailableRoots);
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

    /// Whether to check at `now` if an absent drive is back, which also starts the wait for the next check.
    pub fn take_drive_check(&mut self, now: Instant) -> bool {
        let is_due = now.saturating_duration_since(self.last_drive_check) >= self.retry_interval();
        if is_due {
            self.last_drive_check = now;
        }
        is_due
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
    fn unavailable_roots_wait_for_the_retry_interval() {
        let start = Instant::now();
        let mut schedule = ScanSchedule::new(10, start);
        let conditions = ScanConditions {
            has_unavailable_roots: true,
            ..ScanConditions::default()
        };

        assert_eq!(schedule.next_scan(conditions, start + seconds(9)), None);
        assert_eq!(
            schedule.next_scan(conditions, start + seconds(10)),
            Some(ScanReason::UnavailableRoots)
        );
        schedule.record_scan(start + seconds(10));
        assert_eq!(schedule.next_scan(conditions, start + seconds(19)), None);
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
    fn absent_drives_are_checked_at_the_retry_interval() {
        let start = Instant::now();
        let mut schedule = ScanSchedule::new(1, start);

        assert!(!schedule.take_drive_check(start + seconds(4)));
        assert!(schedule.take_drive_check(start + seconds(5)));
        assert!(!schedule.take_drive_check(start + seconds(9)));
        assert!(schedule.take_drive_check(start + seconds(10)));
    }
}

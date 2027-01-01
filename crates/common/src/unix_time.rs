//! Conversion of system times to signed Unix timestamps.
//!
//! The databases and caches of the tools store times as `i64` seconds or nanoseconds since the Unix epoch.

use std::time::{SystemTime, UNIX_EPOCH};

/// Current Unix timestamp in seconds.
#[must_use]
pub fn unix_now_seconds() -> i64 {
    system_time_to_unix_seconds(SystemTime::now())
}

/// Convert a [`SystemTime`] to whole seconds since the Unix epoch.
///
/// Times before the epoch map to zero.
#[must_use]
pub fn system_time_to_unix_seconds(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
}

/// Convert a [`SystemTime`] to signed nanoseconds relative to the Unix epoch.
///
/// Times before the epoch map to negative nanoseconds instead of collapsing to zero,
/// so two different modification times stay different.
#[must_use]
pub fn system_time_to_unix_nanos(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX),
        Err(error) => {
            let before_epoch = error.duration().as_nanos();
            i64::try_from(before_epoch).map_or(i64::MIN, |nanos| -nanos)
        }
    }
}

#[cfg(test)]
mod test_unix_time {
    use std::time::Duration;

    use super::*;

    #[test]
    fn the_current_time_is_recent() {
        assert!(unix_now_seconds() > 1_700_000_000);
    }

    #[test]
    fn seconds_are_truncated_and_never_negative() {
        assert_eq!(system_time_to_unix_seconds(UNIX_EPOCH), 0);
        assert_eq!(
            system_time_to_unix_seconds(UNIX_EPOCH + Duration::from_millis(10_999)),
            10
        );
        assert_eq!(system_time_to_unix_seconds(UNIX_EPOCH - Duration::from_secs(5)), 0);
    }

    #[test]
    fn nanoseconds_keep_the_sign() {
        assert_eq!(
            system_time_to_unix_nanos(UNIX_EPOCH + Duration::from_secs(10)),
            10_000_000_000
        );
        assert_eq!(
            system_time_to_unix_nanos(UNIX_EPOCH - Duration::from_secs(5)),
            -5_000_000_000
        );
    }
}

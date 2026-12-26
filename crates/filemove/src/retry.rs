//! Which errors are worth another attempt, and how long to wait before it.

use std::io;
use std::time::Duration;

#[cfg(windows)]
use windows_sys::Win32::Foundation::{
    ERROR_ADAP_HDW_ERR, ERROR_BAD_NETPATH, ERROR_CONNECTION_ABORTED, ERROR_DEV_NOT_EXIST, ERROR_HOST_UNREACHABLE,
    ERROR_LOCK_VIOLATION, ERROR_NETNAME_DELETED, ERROR_NETWORK_BUSY, ERROR_NETWORK_UNREACHABLE, ERROR_NO_NETWORK,
    ERROR_NO_SYSTEM_RESOURCES, ERROR_REM_NOT_LIST, ERROR_REQUEST_ABORTED, ERROR_SEM_TIMEOUT, ERROR_SHARING_VIOLATION,
    ERROR_UNEXP_NET_ERR,
};

/// Windows error codes of a network or a device that may come back, and of a file that another program has open,
/// such as a virus scanner that just saw a new file.
#[cfg(windows)]
const TRANSIENT_CODES: [u32; 16] = [
    ERROR_SHARING_VIOLATION,
    ERROR_LOCK_VIOLATION,
    ERROR_REM_NOT_LIST,
    ERROR_BAD_NETPATH,
    ERROR_NETWORK_BUSY,
    ERROR_DEV_NOT_EXIST,
    ERROR_ADAP_HDW_ERR,
    ERROR_UNEXP_NET_ERR,
    ERROR_NETNAME_DELETED,
    ERROR_SEM_TIMEOUT,
    ERROR_NO_NETWORK,
    ERROR_NETWORK_UNREACHABLE,
    ERROR_HOST_UNREACHABLE,
    ERROR_CONNECTION_ABORTED,
    ERROR_REQUEST_ABORTED,
    ERROR_NO_SYSTEM_RESOURCES,
];

/// How often a failed operation is repeated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    /// The wait before each further attempt. An empty list never retries.
    pub delays: Vec<Duration>,
}

impl RetryPolicy {
    /// A policy that gives up at the first error.
    #[must_use]
    pub const fn never() -> Self {
        Self { delays: Vec::new() }
    }
}

impl Default for RetryPolicy {
    /// Four more attempts over half a minute, which covers a network that reconnects.
    fn default() -> Self {
        Self {
            delays: [1, 4, 10, 15].map(Duration::from_secs).to_vec(),
        }
    }
}

/// Run `operation` until it succeeds, fails for good, or runs out of attempts.
///
/// Before each further attempt `wait` gets the error and the delay.
/// It does the waiting, and gives up by returning false.
///
/// # Errors
/// Returns the error of the last attempt.
pub fn with_retries<T>(
    policy: &RetryPolicy,
    mut wait: impl FnMut(&io::Error, Duration) -> bool,
    mut operation: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    for delay in &policy.delays {
        match operation() {
            Err(error) if is_transient(&error) => {
                if !wait(&error, *delay) {
                    return Err(error);
                }
            }
            result => return result,
        }
    }
    operation()
}

/// Whether an error may go away by itself, such as a lost network connection.
#[must_use]
pub fn is_transient(error: &io::Error) -> bool {
    #[cfg(windows)]
    if error
        .raw_os_error()
        .and_then(|code| u32::try_from(code).ok())
        .is_some_and(|code| TRANSIENT_CODES.contains(&code))
    {
        return true;
    }
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::ResourceBusy
            | io::ErrorKind::StaleNetworkFileHandle
    )
}

#[cfg(test)]
mod test_retry {
    use super::*;

    fn policy(attempts: u64) -> RetryPolicy {
        RetryPolicy {
            delays: (1..=attempts).map(Duration::from_secs).collect(),
        }
    }

    #[test]
    fn a_transient_error_is_retried_with_growing_delays() {
        let mut attempts = 0;
        let mut waits = Vec::new();
        let result = with_retries(
            &policy(3),
            |_, delay| {
                waits.push(delay.as_secs());
                true
            },
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(io::ErrorKind::TimedOut.into())
                } else {
                    Ok(attempts)
                }
            },
        );
        assert_eq!(result.unwrap(), 3);
        assert_eq!(waits, [1, 2]);
    }

    #[test]
    fn the_last_error_is_returned_when_every_attempt_fails() {
        let mut attempts = 0;
        let error = with_retries(
            &policy(2),
            |_, _| true,
            || {
                attempts += 1;
                Err::<(), _>(io::Error::new(io::ErrorKind::TimedOut, attempts.to_string()))
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "3");
    }

    #[test]
    fn other_errors_and_a_refused_wait_end_at_once() {
        for (kind, may_wait) in [
            (io::ErrorKind::PermissionDenied, true),
            (io::ErrorKind::TimedOut, false),
        ] {
            let mut attempts = 0;
            with_retries(
                &policy(5),
                |_, _| may_wait,
                || {
                    attempts += 1;
                    Err::<(), _>(kind.into())
                },
            )
            .unwrap_err();
            assert_eq!(attempts, 1, "{kind:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn network_errors_of_windows_are_transient() {
        for code in TRANSIENT_CODES {
            assert!(
                is_transient(&io::Error::from_raw_os_error(i32::try_from(code).unwrap())),
                "{code}"
            );
        }
        // ERROR_FILE_NOT_FOUND, ERROR_ACCESS_DENIED, and ERROR_DISK_FULL
        for code in [2, 5, 112] {
            assert!(!is_transient(&io::Error::from_raw_os_error(code)), "{code}");
        }
    }
}

//! Connecting to a server, and exchanging one request for its answer with a timeout.

#[cfg(windows)]
use std::fs::{File, OpenOptions};
use std::io;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::Path;
#[cfg(windows)]
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::IpcStream;

/// Windows `ERROR_PIPE_BUSY` status code returned when all named pipe instances are temporarily busy.
#[cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "used by Windows named pipe retries and cross-platform unit tests"
    )
)]
const WINDOWS_ERROR_PIPE_BUSY: i32 = 231;

/// Maximum wait interval for a single `WaitNamedPipeW` call during pipe busy retries.
#[cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "used by Windows named pipe retries and cross-platform unit tests"
    )
)]
const PIPE_BUSY_MAX_WAIT: Duration = Duration::from_millis(250);

/// Fallback delay between retries when `WaitNamedPipeW` returns without a ready pipe instance.
#[cfg(windows)]
const PIPE_BUSY_RETRY_DELAY: Duration = Duration::from_millis(25);

/// Connect to the server at `path`, waiting up to `max_wait` while every instance of its pipe is busy.
///
/// # Errors
/// Returns an error if no server listens at `path`.
#[cfg(windows)]
pub fn connect(path: &Path, max_wait: Duration) -> io::Result<IpcStream> {
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;

    // Retry transiently busy pipe instances during server turnover.
    open_with_pipe_busy_retry(
        max_wait,
        || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(FILE_FLAG_OVERLAPPED)
                .open(path)
        },
        |wait_duration| wait_for_named_pipe(path, wait_duration),
    )
}

/// Connect to the server at `path`. A socket is never busy, so nothing waits here.
///
/// # Errors
/// Returns an error if no server listens at `path`.
#[cfg(not(windows))]
pub fn connect(path: &Path, _max_wait: Duration) -> io::Result<IpcStream> {
    IpcStream::connect(path)
}

/// Connect to the server at `path` and run `exchange` on the connection, giving up after `timeout`.
///
/// # Errors
/// Returns an error if no server listens at `path`, the timeout expires, or `exchange` fails.
#[cfg(windows)]
pub fn exchange<T: Send + 'static>(
    path: &Path,
    connect_wait: Duration,
    timeout: Duration,
    exchange: impl FnOnce(&IpcStream) -> Result<T> + Send + 'static,
) -> Result<T> {
    let pipe = Arc::new(connect(path, connect_wait).context("Failed to connect")?);

    // Named pipes have no read or write timeouts, so the exchange runs on a worker thread.
    // When the server does not answer in time, its pending I/O is cancelled and the worker returns.
    let worker_pipe = Arc::clone(&pipe);
    let (sender, receiver) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _ = sender.send(exchange(&worker_pipe));
    });

    if let Ok(result) = receiver.recv_timeout(timeout) {
        let _ = worker.join();
        return result;
    }
    cancel_pipe_io(&pipe);
    let _ = worker.join();
    anyhow::bail!("IPC operation timed out after {timeout:?}")
}

/// Connect to the server at `path` and run `exchange` on the connection, giving up after `timeout`.
///
/// # Errors
/// Returns an error if no server listens at `path`, the timeout expires, or `exchange` fails.
#[cfg(not(windows))]
pub fn exchange<T: Send + 'static>(
    path: &Path,
    connect_wait: Duration,
    timeout: Duration,
    exchange: impl FnOnce(&IpcStream) -> Result<T> + Send + 'static,
) -> Result<T> {
    let stream = connect(path, connect_wait).context("Failed to connect")?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    exchange(&stream)
}

/// Return whether `error` is a Windows `ERROR_PIPE_BUSY` (`231`) error.
#[cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "used by Windows named pipe retries and cross-platform unit tests"
    )
)]
fn is_pipe_busy_error(error: &io::Error) -> bool {
    error.raw_os_error() == Some(WINDOWS_ERROR_PIPE_BUSY)
}

/// Retry opening a named pipe while the server reports `ERROR_PIPE_BUSY`.
///
/// Stops immediately on success or any non-busy error, and stops once `max_wait` elapses.
/// Between busy failures, invokes `wait_for_pipe` with a bounded wait duration.
#[cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "used by Windows named pipe retries and cross-platform unit tests"
    )
)]
fn open_with_pipe_busy_retry<T>(
    max_wait: Duration,
    mut try_open: impl FnMut() -> io::Result<T>,
    mut wait_for_pipe: impl FnMut(Duration),
) -> io::Result<T> {
    let deadline = Instant::now() + max_wait;
    loop {
        match try_open() {
            Ok(pipe) => return Ok(pipe),
            Err(error) if is_pipe_busy_error(&error) => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(error);
                };
                if remaining.is_zero() {
                    return Err(error);
                }
                wait_for_pipe(remaining.min(PIPE_BUSY_MAX_WAIT));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Wait up to `timeout` for a Windows named pipe instance to become available.
///
/// Falls back to a brief sleep when `WaitNamedPipeW` returns without a ready instance
/// so callers do not spin in a tight loop while the server recreates the pipe.
#[cfg(windows)]
fn wait_for_named_pipe(pipe_path: &Path, timeout: Duration) {
    let wide_path: Vec<u16> = pipe_path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX).max(1);
    // SAFETY: `wide_path` is a NUL-terminated UTF-16 string that remains valid for the duration of the call.
    #[expect(unsafe_code, reason = "waiting for a named pipe through the Win32 API")]
    let became_available = unsafe { windows_sys::Win32::System::Pipes::WaitNamedPipeW(wide_path.as_ptr(), timeout_ms) };
    if became_available == 0 {
        std::thread::sleep(timeout.min(PIPE_BUSY_RETRY_DELAY));
    }
}

/// Cancel every pending read and write on a named pipe, so a thread blocked on it returns an error.
#[cfg(windows)]
fn cancel_pipe_io(pipe: &File) {
    // SAFETY: The handle stays valid while `pipe` is borrowed, and a null OVERLAPPED cancels all its I/O.
    #[expect(unsafe_code, reason = "cancelling pending pipe I/O through the Win32 API")]
    unsafe {
        windows_sys::Win32::System::IO::CancelIoEx(pipe.as_raw_handle(), std::ptr::null());
    }
}

#[cfg(test)]
mod test_pipe_busy_retry {
    use super::*;

    #[test]
    fn recognizes_windows_error_pipe_busy_code() {
        let busy = std::io::Error::from_raw_os_error(WINDOWS_ERROR_PIPE_BUSY);
        let other = std::io::Error::from_raw_os_error(2);

        assert!(is_pipe_busy_error(&busy));
        assert!(!is_pipe_busy_error(&other));
        assert!(!is_pipe_busy_error(&std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing"
        )));
    }

    #[test]
    fn retries_transient_pipe_busy_errors_until_open_succeeds() {
        let mut attempts = 0usize;
        let mut wait_durations = Vec::new();

        let result = open_with_pipe_busy_retry(
            Duration::from_secs(1),
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(std::io::Error::from_raw_os_error(WINDOWS_ERROR_PIPE_BUSY))
                } else {
                    Ok("connected")
                }
            },
            |duration| wait_durations.push(duration),
        )
        .unwrap();

        assert_eq!(result, "connected");
        assert_eq!(attempts, 3);
        assert_eq!(wait_durations.len(), 2);
        assert!(wait_durations.iter().all(|duration| *duration <= PIPE_BUSY_MAX_WAIT));
    }

    #[test]
    fn does_not_retry_non_busy_errors() {
        let mut attempts = 0usize;
        let mut waits = 0usize;

        let error = open_with_pipe_busy_retry::<()>(
            Duration::from_secs(1),
            || {
                attempts += 1;
                Err(std::io::Error::new(std::io::ErrorKind::NotFound, "pipe missing"))
            },
            |_| waits += 1,
        )
        .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(attempts, 1);
        assert_eq!(waits, 0);
    }

    #[test]
    fn returns_pipe_busy_error_when_retry_budget_expires() {
        let mut attempts = 0usize;

        let error = open_with_pipe_busy_retry::<()>(
            Duration::from_millis(30),
            || {
                attempts += 1;
                Err(std::io::Error::from_raw_os_error(WINDOWS_ERROR_PIPE_BUSY))
            },
            |duration| std::thread::sleep(duration.min(Duration::from_millis(10))),
        )
        .unwrap_err();

        assert!(is_pipe_busy_error(&error));
        assert!(attempts >= 2);
    }
}

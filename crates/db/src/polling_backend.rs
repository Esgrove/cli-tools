//! Storage backend for `redb` databases on Windows that waits for file locks without blocking the file.
//!
//! Windows runs one operation at a time on an ordinary file handle,
//! and a lock request that waits counts as an operation.
//! While one thread waits for the write lock of the database, no other thread of the process can read through the handle.
//! A reader stuck like that keeps its own lock, which the current writer in the other process needs to commit,
//! so both processes would wait for each other forever.
//! [`PollingBackend`] asks for a lock again and again instead, and the handle is free between the attempts.

use std::fs::File;
use std::ops::Bound;
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use redb::backends::FileBackend;
use redb::{BackendError, StorageBackend};

/// Attempts that only yield to other threads, since most locks are held for a moment.
const YIELD_ATTEMPTS: u32 = 20;

/// Pause between the later attempts. A commit takes several milliseconds.
const RETRY_DELAY: Duration = Duration::from_millis(1);

/// A file whose lock requests never wait inside the operating system.
#[derive(Debug)]
pub struct PollingBackend {
    /// The file.
    file: FileBackend,
    /// Held for each lock operation.
    ///
    /// [`FileBackend`] takes a helper lock of its own for some of them,
    /// and two threads that need it at once would block the handle in the same way.
    lock_operation: Mutex<()>,
}

impl PollingBackend {
    /// Use an open file.
    pub fn new(file: File) -> Self {
        Self {
            file: FileBackend::new(file),
            lock_operation: Mutex::default(),
        }
    }

    /// Run a lock operation while no other thread runs one.
    fn exclusively<T>(&self, operation: impl FnOnce(&FileBackend) -> T) -> T {
        let _guard = self.lock_operation.lock().unwrap_or_else(PoisonError::into_inner);
        operation(&self.file)
    }

    /// Repeat an attempt to lock until it succeeds or fails for another reason than a conflicting lock.
    fn wait_for_lock(&self, attempt: impl Fn(&FileBackend) -> Result<bool, BackendError>) -> Result<(), BackendError> {
        let mut attempts = 0;
        while !self.exclusively(&attempt)? {
            if attempts < YIELD_ATTEMPTS {
                attempts += 1;
                thread::yield_now();
            } else {
                thread::sleep(RETRY_DELAY);
            }
        }
        Ok(())
    }
}

impl StorageBackend for PollingBackend {
    fn len(&self) -> Result<u64, BackendError> {
        self.file.len()
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.file.read(offset, out)
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.file.set_len(len)
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        self.file.sync_data()
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.file.write(offset, data)
    }

    fn close(&self) -> Result<(), BackendError> {
        self.exclusively(StorageBackend::close)
    }

    fn try_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.exclusively(|file| file.try_lock_range(start, end))
    }

    fn try_lock_shared_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.exclusively(|file| file.try_lock_shared_range(start, end))
    }

    fn lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.wait_for_lock(|file| file.try_lock_range(start, end))
    }

    fn lock_shared_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.wait_for_lock(|file| file.try_lock_shared_range(start, end))
    }

    fn unlock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.exclusively(|file| file.unlock_range(start, end))
    }

    fn query_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.exclusively(|file| file.query_lock_range(start, end))
    }
}

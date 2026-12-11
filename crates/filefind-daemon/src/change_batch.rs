//! The index writes of one poll of file system changes, committed a bounded chunk at a time.
//!
//! Every `redb` commit is an fsync, so [`ChangeBatch`] collects the index changes of journal records
//! and watcher events in one write transaction instead of committing each change on its own.
//! A commit advances the index revision once,
//! and the changes of the commit reach the in-memory index as one delta for that revision.
//! The write transaction is the only one any process can have open on the index,
//! so [`ChangeBatchLimits`] bounds how many changes and how much time one transaction takes.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use filefind_common::database::BatchInsertError;
use filefind_common::{Database, DirectoryMoveOutcome, FileEntry, IndexScope, IndexWriteBatch};
use tracing::{error, warn};

use crate::ipc_server::IpcServerState;

/// Changes one write transaction takes by default before it is committed.
const DEFAULT_MAX_CHANGES: usize = 1024;

/// Time one write transaction stays open by default before it is committed.
const DEFAULT_MAX_OPEN_TIME: Duration = Duration::from_millis(100);

/// Bounds on one write transaction of a [`ChangeBatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeBatchLimits {
    /// Changes after which the open transaction is committed.
    pub max_changes: usize,
    /// Time after which the open transaction is committed,
    /// so tools that queue their changes never wait long for the write lock.
    pub max_open_time: Duration,
}

/// The index writes of one poll, applied to the database in bounded transactions.
///
/// The write transaction opens with the first write and closes with [`Self::flush`],
/// so a poll that changes nothing takes no write lock.
/// Reads go through the open transaction, so a change sees the changes before it in the same poll.
pub struct ChangeBatch {
    /// The index database, or `None` while the daemon has none open.
    database: Option<Arc<Database>>,
    /// Shared state holding the in-memory index that follows the committed revisions.
    ipc_state: Arc<IpcServerState>,
    /// Bounds on one write transaction.
    limits: ChangeBatchLimits,
    /// The open write transaction, if a write has happened since the last commit.
    open: Option<OpenWrites>,
    /// Whether a commit has failed since the last [`Self::take_commit_failure`].
    commit_failed: bool,
}

/// An open write transaction with the counters its limits are checked against.
struct OpenWrites {
    /// The write batch holding the transaction.
    writer: IndexWriteBatch,
    /// When the transaction was opened.
    opened_at: Instant,
    /// Changes finished since the transaction was opened.
    changes: usize,
}

impl Default for ChangeBatchLimits {
    fn default() -> Self {
        Self {
            max_changes: DEFAULT_MAX_CHANGES,
            max_open_time: DEFAULT_MAX_OPEN_TIME,
        }
    }
}

impl ChangeBatch {
    /// Create a batch with no open transaction.
    pub const fn new(
        database: Option<Arc<Database>>,
        ipc_state: Arc<IpcServerState>,
        limits: ChangeBatchLimits,
    ) -> Self {
        Self {
            database,
            ipc_state,
            limits,
            open: None,
            commit_failed: false,
        }
    }

    /// Whether the daemon has an index database open.
    pub const fn has_database(&self) -> bool {
        self.database.is_some()
    }

    /// Fetch the entry stored at exactly `path`, including the uncommitted changes of this batch.
    ///
    /// # Errors
    /// Returns an error if the daemon has no database open or the lookup fails.
    pub fn get_file_by_path(&self, path: &str) -> Result<Option<FileEntry>> {
        match &self.open {
            Some(open) => open.writer.get_file_by_path(path),
            None => self.database()?.get_file_by_path(path),
        }
    }

    /// Find an indexed path by volume and MFT reference, including the uncommitted changes of this batch.
    ///
    /// # Errors
    /// Returns an error if the daemon has no database open or the lookup fails.
    pub fn get_path_by_mft_reference(&self, volume_id: i64, reference: u64) -> Result<Option<String>> {
        match &self.open {
            Some(open) => open.writer.get_path_by_mft_reference(volume_id, reference),
            None => self.database()?.get_path_by_mft_reference(volume_id, reference),
        }
    }

    /// Insert or replace a file entry, returning its entry identifier.
    ///
    /// # Errors
    /// Returns an error if the daemon has no database open or the write transaction cannot be opened,
    /// or if the volume of `file` is not indexed. A failed insert leaves the transaction as it was.
    pub fn insert_file(&mut self, file: &FileEntry) -> Result<i64> {
        self.writer()?.insert_file(file)
    }

    /// Insert file entries one at a time, keeping the entries before the first failed insert.
    ///
    /// # Errors
    /// Returns the failed insert with its path, or an error without a path
    /// if the daemon has no database open or the write transaction cannot be opened.
    pub fn insert_files_until_error(&mut self, files: &[FileEntry]) -> std::result::Result<usize, BatchInsertError> {
        match self.writer() {
            Ok(writer) => writer.insert_files_until_error(files),
            Err(error) => Err(BatchInsertError {
                failed_path: None,
                error,
            }),
        }
    }

    /// Delete the entry stored at exactly `path`, returning whether an entry was removed.
    ///
    /// # Errors
    /// Returns an error if the daemon has no database open or the write transaction cannot be opened,
    /// or if the delete fails.
    pub fn delete_file_by_path(&mut self, path: &str) -> Result<bool> {
        self.writer()?.delete_file_by_path(path)
    }

    /// Delete the entry at `path` and every entry under it, returning the number of deleted entries.
    ///
    /// # Errors
    /// Returns an error if the daemon has no database open or the write transaction cannot be opened,
    /// or if the delete fails.
    pub fn delete_files_under_path(&mut self, path: &str) -> Result<usize> {
        self.writer()?.delete_files_under_path(path)
    }

    /// Delete the entry of `volume_id` stored under the MFT `reference`, returning the number of deleted entries.
    ///
    /// # Errors
    /// Returns an error if the daemon has no database open or the write transaction cannot be opened,
    /// or if the delete fails.
    pub fn delete_file_by_mft_reference(&mut self, volume_id: i64, reference: u64) -> Result<usize> {
        self.writer()?.delete_files_by_mft_references(volume_id, &[reference])
    }

    /// Move a file entry to `new_path`, replacing any entry stored there, and store `mft_reference` on it.
    ///
    /// # Errors
    /// Returns an error if the daemon has no database open or the write transaction cannot be opened,
    /// or if `new_path` is not inside an indexed volume.
    pub fn reconcile_moved_file(
        &mut self,
        old_path: &str,
        new_path: &str,
        new_name: &str,
        mft_reference: Option<u64>,
    ) -> Result<bool> {
        self.writer()?
            .reconcile_moved_file(old_path, new_path, new_name, mft_reference)
    }

    /// Rebase a directory subtree to `new_path`, pruning the descendants that `scope` excludes there.
    ///
    /// # Errors
    /// Returns an error if the daemon has no database open or the write transaction cannot be opened,
    /// or if `new_path` is not inside an indexed volume.
    pub fn reconcile_moved_directory_in_scope(
        &mut self,
        old_path: &str,
        new_path: &str,
        new_name: &str,
        scope: &IndexScope,
    ) -> Result<DirectoryMoveOutcome> {
        self.writer()?
            .reconcile_moved_directory_in_scope(old_path, new_path, new_name, scope)
    }

    /// Update the last USN value of the volumes mounted at `drive_letter`.
    ///
    /// # Errors
    /// Returns an error if the daemon has no database open or the write transaction cannot be opened,
    /// or if the update fails.
    pub fn update_volume_usn_by_drive(&mut self, drive_letter: char, usn: i64) -> Result<bool> {
        self.writer()?.update_volume_usn_by_drive(drive_letter, usn)
    }

    /// Mark one change as finished, and commit the open transaction when it has reached a limit.
    pub fn end_change(&mut self) {
        if let Some(open) = self.open.as_mut() {
            open.changes += 1;
        }
        self.flush_if_due();
    }

    /// Commit the open transaction when it has reached the change or the time limit.
    ///
    /// Slow work between two writes, such as a directory walk, calls this so it does not hold the write lock.
    pub fn flush_if_due(&mut self) {
        let due = self.open.as_ref().is_some_and(|open| {
            open.changes >= self.limits.max_changes || open.opened_at.elapsed() >= self.limits.max_open_time
        });
        if due {
            self.flush();
        }
    }

    /// Commit the open transaction and publish its changes to the in-memory index.
    ///
    /// Returns false when the commit failed, which discards the changes written since the last commit.
    pub fn flush(&mut self) -> bool {
        let Some(open) = self.open.take() else {
            return true;
        };
        let committed = match open.writer.commit() {
            Ok(committed) => committed,
            Err(error) => {
                error!("Failed to commit {} index change(s): {error:#}", open.changes);
                self.commit_failed = true;
                return false;
            }
        };
        if let Some(database) = self.database.as_ref()
            && let Some(revision) = committed.revision()
            && let Err(error) = self
                .ipc_state
                .publish_delta_or_reload(database, Some(revision), |index| committed.apply_to(index))
        {
            warn!("Failed to publish in-memory index delta: {error:#}");
        }
        true
    }

    /// Return whether a commit has failed since the last call, and forget the failure.
    pub const fn take_commit_failure(&mut self) -> bool {
        let failed = self.commit_failed;
        self.commit_failed = false;
        failed
    }

    /// Commit the open transaction, returning false when this or an earlier commit of the batch failed.
    pub fn finish(mut self) -> bool {
        self.flush();
        !self.take_commit_failure()
    }

    /// The index database, or an error while the daemon has none open.
    fn database(&self) -> Result<&Arc<Database>> {
        self.database
            .as_ref()
            .ok_or_else(|| anyhow!("The index database is not open"))
    }

    /// The open write batch, beginning the write transaction when none is open.
    fn writer(&mut self) -> Result<&mut IndexWriteBatch> {
        let open = match self.open.take() {
            Some(open) => open,
            None => OpenWrites {
                writer: self.database()?.begin_write_batch()?,
                opened_at: Instant::now(),
                changes: 0,
            },
        };
        Ok(&mut self.open.insert(open).writer)
    }
}

//! Embedded `redb` database operations for filefind.
//!
//! Handles storing and querying the file index using `ConcurrencyMode::MultiWriter`.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use cli_tools_db::store;
use redb::{Database as RedbDatabase, ReadableDatabase, ReadableMultimapTable, ReadableTable, ReadableTableMetadata};
use tracing::debug;

use crate::scope::{VolumeMount, find_most_specific_volume};
use crate::types::{FileEntry, IndexedVolume, VolumeType};
use crate::{extract_drive_letter_from_str, is_drive_root, normalize_drive_root};

pub(crate) mod duplicates;
pub(crate) mod schema;
pub(crate) mod search;
mod subtree;
mod write_batch;
pub(crate) mod write_scope;

pub use duplicates::{DuplicateMatch, DuplicateOptions};
pub use schema::{DEFAULT_DATABASE_FILENAME, INDEX_SCHEMA_COMPONENT, INDEX_SCHEMA_VERSION};
pub use write_batch::{CommittedIndexBatch, IndexWriteBatch};
pub(crate) use write_scope::DatabaseWriteSession;

#[cfg(test)]
use schema::unix_to_system_time;
use schema::{
    FILES_BY_FOLDED_PATH_TABLE, FILES_BY_MFT_TABLE, FILES_TABLE, META_NEXT_BATCH_ID, META_NEXT_FILE_ID,
    META_NEXT_VOLUME_ID, META_SECONDARY_INDEXES_DROPPED, META_TABLE, PENDING_PATH_CHANGES_TABLE, RAW_PENDING_TABLES,
    StoredFile, StoredPendingBatch, StoredVolume, VOLUME_BY_SERIAL_TABLE, VOLUMES_TABLE, bump_index_revision_in_write,
    decode_pending_batch, fold_path_key, read_index_revision_in_read, remove_folded_paths,
    secondary_indexes_active_in_write, unique_stored_path_ignoring_case,
};
#[cfg(test)]
use write_scope::is_unix_path_key;

/// Monotonic counter assigning a unique instance identifier to every opened [`Database`].
static NEXT_DATABASE_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// Per-thread tracker capturing the revision committed by a single `redb` write transaction.
    static COMMIT_TRACKER: Cell<Option<(u64, CommittedRevision)>> = const { Cell::new(None) };
}

/// Database wrapper for file index operations.
pub struct Database {
    database: RedbDatabase,
    instance_id: u64,
}

/// Statistics about the database contents.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DatabaseStats {
    /// Total number of indexed files.
    pub total_files: u64,
    /// Total number of indexed directories.
    pub total_directories: u64,
    /// Number of indexed volumes.
    pub volume_count: u64,
    /// Total size of all indexed files in bytes.
    pub total_size: u64,
}

/// Statistics about a single volume.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VolumeStats {
    /// Total number of indexed files on this volume.
    pub file_count: u64,
    /// Total number of indexed directories on this volume.
    pub directory_count: u64,
    /// Total size of all indexed files on this volume in bytes.
    pub total_size: u64,
}

/// Directory path and MFT reference paired with its owning volume mount point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryMftEntry {
    /// Mount point of the volume holding this directory.
    pub mount_point: String,
    /// NTFS MFT reference number of this directory.
    pub mft_reference: u64,
    /// Stored full path of this directory.
    pub full_path: String,
}

/// Lightweight entry projection for pruning and consistency checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSummary {
    /// Database entry identifier.
    pub id: i64,
    /// Owning volume identifier.
    pub volume_id: i64,
    /// Stored full path of the entry.
    pub full_path: String,
    /// Whether the entry is a directory.
    pub is_directory: bool,
}

/// A failed [`Database::insert_files_until_error`] call.
#[derive(Debug)]
pub struct BatchInsertError {
    /// Full path of the entry whose insert failed, or `None` when the transaction could not begin or commit.
    pub failed_path: Option<String>,
    /// The database error.
    pub error: anyhow::Error,
}

/// Outcome of reconciling a moved directory subtree against an [`crate::IndexScope`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DirectoryMoveOutcome {
    /// Number of rebased entries retained under the destination subtree.
    pub moved: usize,
    /// Number of rebased entries pruned because their new path or an ancestor became excluded.
    pub pruned: usize,
    /// Rebased paths of indexed directories that were pruned, for keeping directory path caches consistent.
    pub pruned_directories: Vec<String>,
}

/// One resolved file move in a simultaneous batch, such as a staged rename swap or chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimultaneousFileMove {
    /// Stored index key of the source file before the batch ran.
    pub old_path: String,
    /// Stored index key of the destination file, or `None` when the destination is outside the index scope.
    pub new_path: Option<String>,
    /// New file name for `new_path` when it stays in scope.
    pub new_name: String,
    /// Current NTFS file reference at the destination, when the destination sits on an NTFS volume.
    pub mft_reference: Option<u64>,
}

/// Counts of index updates performed by [`Database::reconcile_simultaneous_file_moves`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SimultaneousMoveCounts {
    /// Indexed entries relocated to an in-scope destination.
    pub moved: usize,
    /// Indexed entries removed because their destination fell out of scope.
    pub removed: usize,
    /// Sources that were not present in the index.
    pub not_indexed: usize,
}

/// Receiver of the one consistent index snapshot that [`Database::read_snapshot`] reads.
pub(crate) trait SnapshotVisitor {
    /// Take the durable revision, every volume, and the number of file rows that follow.
    fn begin(&mut self, revision: u64, volumes: Vec<IndexedVolume>, file_count: usize);

    /// Take one file row. The rows arrive in ascending `full_path` order.
    fn file(&mut self, full_path: &str, file: StoredFile);
}

/// RAII guard restoring the previous thread-local commit tracker state when [`Database::with_committed_revision`] exits.
struct CommitTrackerGuard {
    previous: Option<(u64, CommittedRevision)>,
}

/// Outcome of resetting a filefind index database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResetOutcome {
    /// The database file did not exist.
    NotFound,
    /// The database file was deleted.
    Deleted {
        /// Path of the deleted database file.
        path: PathBuf,
    },
}

/// Revision commits observed on the current thread for one [`Database`] instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommittedRevision {
    None,
    Single(u64),
    Multiple,
}

impl Database {
    /// Open or create a database at the specified path.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or initialized.
    pub fn open(path: &Path) -> Result<Self> {
        let database = store::open_at(path).with_context(|| format!("Failed to open database: {}", path.display()))?;
        schema::initialize_schema(&database)?;
        debug!("Database schema initialized");
        Ok(Self {
            database,
            instance_id: next_database_instance_id(),
        })
    }

    /// Open an in-memory database (useful for testing).
    ///
    /// # Errors
    /// Returns an error if the database cannot be created.
    pub fn open_in_memory() -> Result<Self> {
        let database = store::open_in_memory().context("Failed to open in-memory database")?;
        schema::initialize_schema(&database)?;
        debug!("In-memory database schema initialized");
        Ok(Self {
            database,
            instance_id: next_database_instance_id(),
        })
    }

    /// Execute `operation` on this database and return the exact durable revision committed
    /// when it advanced `index_revision` in a single transaction,
    /// or `None` for no-op or multi-transaction writes.
    ///
    /// # Errors
    /// Propagates any error returned by `operation`.
    pub fn with_committed_revision<T, E>(
        &self,
        operation: impl FnOnce() -> std::result::Result<T, E>,
    ) -> std::result::Result<(T, Option<u64>), E> {
        let previous = COMMIT_TRACKER.replace(Some((self.instance_id, CommittedRevision::None)));
        let guard = CommitTrackerGuard { previous };
        let value = operation()?;
        let observed = COMMIT_TRACKER.get();
        drop(guard);
        let revision = match observed {
            Some((id, CommittedRevision::Single(revision))) if id == self.instance_id => Some(revision),
            _ => None,
        };
        Ok((value, revision))
    }

    /// Add or update a volume in the database.
    ///
    /// An online volume takes its mount point from the volume that was mounted there before.
    /// A volume with another serial number is marked offline and keeps its entries,
    /// as the entries of a disconnected drive do.
    /// The volumes that a directory walk stored for paths of a drive describe the same disk as the drive,
    /// so a volume with a real serial number at the drive root replaces them, and their entries are removed.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn upsert_volume(&self, volume: &IndexedVolume) -> Result<i64> {
        let write_transaction = self
            .database
            .begin_write()
            .context("Failed to begin volume upsert transaction")?;
        let volume_id = {
            let mut serial_table = write_transaction.open_table(VOLUME_BY_SERIAL_TABLE)?;
            let mut volumes_table = write_transaction.open_table(VOLUMES_TABLE)?;

            if let Some(existing_id_guard) = serial_table.get(volume.serial_number.as_str())? {
                let existing_id = existing_id_guard.value();
                drop(existing_id_guard);
                let existing_usn = volumes_table.get(existing_id)?.and_then(|guard| guard.value().last_usn);
                let mut stored = StoredVolume::from_volume(volume);
                stored.last_usn = stored.last_usn.or(existing_usn);
                volumes_table.insert(existing_id, stored)?;
                existing_id
            } else {
                let mut meta_table = write_transaction.open_table(META_TABLE)?;
                let next_id = meta_table.get(META_NEXT_VOLUME_ID)?.map_or(1, |guard| guard.value());
                meta_table.insert(META_NEXT_VOLUME_ID, next_id.saturating_add(1))?;
                drop(meta_table);

                volumes_table.insert(next_id, StoredVolume::from_volume(volume))?;
                serial_table.insert(volume.serial_number.as_str(), next_id)?;
                next_id
            }
        };
        if volume.is_online {
            retire_replaced_volumes_in_write(&write_transaction, volume_id, volume)?;
        }
        let revision = bump_index_revision_in_write(&write_transaction)?;
        write_transaction.commit().context("Failed to commit volume upsert")?;
        record_committed_revision(self.instance_id, revision);
        Ok(volume_id)
    }

    /// Return the monotonic durable revision counter incremented on every query-visible write.
    ///
    /// Enqueue-only and rolled-back transactions do not advance this counter.
    ///
    /// # Errors
    /// Returns an error if the metadata table cannot be read.
    pub fn index_revision(&self) -> Result<u64> {
        let read_transaction = self
            .database
            .begin_read()
            .context("Failed to begin index revision read")?;
        read_index_revision_in_read(&read_transaction)
    }

    /// Load the durable revision, all volumes, and all file entries in a single consistent read transaction.
    ///
    /// # Errors
    /// Returns an error if reading metadata, volumes, or files fails.
    pub fn load_snapshot_with_revision(&self) -> Result<(u64, Vec<IndexedVolume>, Vec<FileEntry>)> {
        let read_transaction = self
            .database
            .begin_read()
            .context("Failed to begin snapshot read transaction")?;
        let revision = read_index_revision_in_read(&read_transaction)?;

        let volumes_table = read_transaction.open_table(VOLUMES_TABLE)?;
        let mut volumes = Vec::new();
        for row in volumes_table.iter()? {
            let (id_guard, volume_guard) = row?;
            volumes.push(volume_guard.value().into_volume(id_guard.value()));
        }

        let files_table = read_transaction.open_table(FILES_TABLE)?;
        let mut files = Vec::new();
        for row in files_table.iter()? {
            let (path_guard, file_guard) = row?;
            files.push(file_guard.value().into_entry(path_guard.value().to_string()));
        }

        Ok((revision, volumes, files))
    }

    /// Pass the durable revision, all volumes, and every file row to `visitor` in one consistent read transaction.
    ///
    /// The rows are handed over as stored, without building a [`FileEntry`] with two owned strings for each,
    /// so a visitor that copies them into its own storage reads a large index much faster than
    /// [`Self::load_snapshot_with_revision`].
    ///
    /// # Errors
    /// Returns an error if reading metadata, volumes, or files fails.
    pub(crate) fn read_snapshot(&self, visitor: &mut impl SnapshotVisitor) -> Result<()> {
        let read_transaction = self
            .database
            .begin_read()
            .context("Failed to begin snapshot read transaction")?;
        let revision = read_index_revision_in_read(&read_transaction)?;

        let volumes_table = read_transaction.open_table(VOLUMES_TABLE)?;
        let mut volumes = Vec::new();
        for row in volumes_table.iter()? {
            let (id_guard, volume_guard) = row?;
            volumes.push(volume_guard.value().into_volume(id_guard.value()));
        }

        let files_table = read_transaction.open_table(FILES_TABLE)?;
        let file_count = usize::try_from(files_table.len()?).unwrap_or(0);
        visitor.begin(revision, volumes, file_count);
        for row in files_table.iter()? {
            let (path_guard, file_guard) = row?;
            visitor.file(path_guard.value(), file_guard.value());
        }
        Ok(())
    }

    /// Get a volume by its serial number.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_volume_by_serial(&self, serial_number: &str) -> Result<Option<IndexedVolume>> {
        let read_transaction = self.database.begin_read().context("Failed to begin volume query")?;
        let serial_table = read_transaction.open_table(VOLUME_BY_SERIAL_TABLE)?;
        let Some(id_guard) = serial_table.get(serial_number)? else {
            return Ok(None);
        };
        let id = id_guard.value();
        let volumes_table = read_transaction.open_table(VOLUMES_TABLE)?;
        Ok(volumes_table.get(id)?.map(|guard| guard.value().into_volume(id)))
    }

    /// Get all indexed volumes.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_all_volumes(&self) -> Result<Vec<IndexedVolume>> {
        let read_transaction = self.database.begin_read().context("Failed to begin volume query")?;
        let volumes_table = read_transaction.open_table(VOLUMES_TABLE)?;
        let mut volumes = Vec::new();
        for row in volumes_table.iter()? {
            let (id_guard, value_guard) = row?;
            volumes.push(value_guard.value().into_volume(id_guard.value()));
        }
        Ok(volumes)
    }

    /// Find the most specific indexed volume containing a path.
    ///
    /// # Errors
    /// Returns an error if the volume query fails.
    pub fn get_volume_id_for_path(&self, path: &str) -> Result<Option<i64>> {
        let volumes = self.get_all_volumes()?;
        Ok(crate::scope::find_volume_id_for_path(path, &volumes))
    }

    /// Return whether `volume_id` is an NTFS volume, whose entries store their MFT references.
    ///
    /// # Errors
    /// Returns an error if the volume query fails.
    pub fn is_ntfs_volume(&self, volume_id: i64) -> Result<bool> {
        let read_transaction = self.database.begin_read().context("Failed to begin volume query")?;
        let volumes_table = read_transaction.open_table(VOLUMES_TABLE)?;
        Ok(volumes_table
            .get(volume_id)?
            .is_some_and(|guard| guard.value().volume_type == VolumeType::Ntfs))
    }

    /// Return whether the most specific indexed volume containing `path` is an NTFS volume,
    /// whose entries store their MFT references.
    ///
    /// # Errors
    /// Returns an error if the volume query fails.
    pub fn is_on_ntfs_volume(&self, path: &str) -> Result<bool> {
        self.get_volume_id_for_path(path)?
            .map_or(Ok(false), |volume_id| self.is_ntfs_volume(volume_id))
    }

    /// Find the most specific indexed volume mount containing a path.
    ///
    /// # Errors
    /// Returns an error if the volume query fails.
    pub fn get_volume_for_path(&self, path: &str) -> Result<Option<VolumeMount>> {
        let volumes: Vec<VolumeMount> = self
            .get_all_volumes()?
            .iter()
            .filter_map(VolumeMount::from_volume)
            .collect();
        Ok(find_most_specific_volume(path, &volumes).cloned())
    }

    /// Insert a file entry into the database.
    ///
    /// # Errors
    /// Returns an error if `file.volume_id` does not exist or the database operation fails.
    pub fn insert_file(&self, file: &FileEntry) -> Result<i64> {
        let session = self.begin_write_session()?;
        let assigned_id = session.insert_file(file)?;
        session.commit()?;
        Ok(assigned_id)
    }

    /// Insert file entries one at a time in a single transaction, stopping at the first failed insert.
    ///
    /// The entries inserted before a failure are committed, as with a series of [`Self::insert_file`] calls,
    /// and the entries after it are not inserted.
    /// Returns the number of inserted entries.
    ///
    /// # Errors
    /// Returns a [`BatchInsertError`] naming the entry that failed,
    /// or without a path when the transaction cannot begin or commit.
    pub fn insert_files_until_error(&self, files: &[FileEntry]) -> std::result::Result<usize, BatchInsertError> {
        if files.is_empty() {
            return Ok(0);
        }

        let write_transaction = self.database.begin_write().map_err(|error| {
            batch_tx_error(anyhow::Error::new(error).context("Failed to begin the insert transaction"))
        })?;

        let secondary_active = secondary_indexes_active_in_write(&write_transaction).map_err(batch_tx_error)?;
        let valid_volumes = read_volume_id_set(&write_transaction).map_err(batch_tx_error)?;

        let (inserted, failure) =
            insert_files_until_error_in_tx(&write_transaction, files, &valid_volumes, secondary_active)?;

        if let Some(err) = failure {
            if inserted > 0 {
                if let Err(revision_error) = bump_index_revision_in_write(&write_transaction) {
                    debug!(
                        "Failed to advance index revision before partial commit for {:?}: {revision_error}",
                        err.failed_path
                    );
                } else if let Err(commit_error) = write_transaction.commit() {
                    debug!(
                        "Failed to commit the entries inserted before {:?}: {commit_error}",
                        err.failed_path
                    );
                }
            }
            return Err(err);
        }

        let committed_revision = if inserted > 0 {
            Some(bump_index_revision_in_write(&write_transaction).map_err(batch_tx_error)?)
        } else {
            None
        };
        write_transaction.commit().map_err(|error| {
            batch_tx_error(anyhow::Error::new(error).context("Failed to commit the inserted files"))
        })?;
        if let Some(revision) = committed_revision {
            record_committed_revision(self.instance_id, revision);
        }
        Ok(inserted)
    }

    /// Insert multiple file entries in a single transaction, sorted by path for sequential B+tree writes.
    ///
    /// # Errors
    /// Returns an error if any volume ID does not exist or the database operation fails.
    pub fn insert_files_batch(&mut self, files: &[FileEntry]) -> Result<usize> {
        if files.is_empty() {
            return Ok(0);
        }

        let write_transaction = self
            .database
            .begin_write()
            .context("Failed to begin batch insert transaction")?;
        let secondary_active = secondary_indexes_active_in_write(&write_transaction)?;
        let valid_volumes = read_volume_id_set(&write_transaction)?;

        for file in files {
            if !valid_volumes.contains(&file.volume_id) {
                anyhow::bail!(
                    "FOREIGN KEY constraint failed: volume {} does not exist",
                    file.volume_id
                );
            }
        }

        // Stable sort of references by `full_path` keeps sequential B+tree inserts while preserving last-write-wins order.
        let mut ordered: Vec<&FileEntry> = files.iter().collect();
        if ordered.len() > 1 && !ordered.is_sorted_by(|left, right| left.full_path <= right.full_path) {
            ordered.sort_by(|left, right| left.full_path.cmp(&right.full_path));
        }

        // Collapse repeated `full_path` entries to their final occurrence
        // so primary rows and `FILES_BY_MFT_TABLE` never retain superseded in-batch MFT references.
        let mut deduplicated: Vec<&FileEntry> = Vec::with_capacity(ordered.len());
        for file in ordered {
            if let Some(last) = deduplicated.last_mut()
                && last.full_path == file.full_path
            {
                *last = file;
            } else {
                deduplicated.push(file);
            }
        }

        let mut mft_removals: Vec<((i64, u64), &str)> = Vec::new();
        let mut mft_insertions: Vec<((i64, u64), &str)> = Vec::new();
        let mut folded_insertions: Vec<(Cow<'_, str>, &str)> = Vec::new();

        {
            let mut meta_table = write_transaction.open_table(META_TABLE)?;
            let mut next_file_id = meta_table.get(META_NEXT_FILE_ID)?.map_or(1, |guard| guard.value());
            let mut files_table = write_transaction.open_table(FILES_TABLE)?;

            for file in deduplicated {
                let previous = files_table.get(file.full_path.as_str())?.map(|guard| guard.value());
                let previous_is_absent = previous.is_none();
                let entry_id = allocate_entry_id(previous.as_ref(), &mut next_file_id);

                files_table.insert(file.full_path.as_str(), StoredFile::from_entry(entry_id, file))?;

                if secondary_active {
                    if let Some(old_entry) = previous
                        && let Some(old_ref) = old_entry.mft_reference
                        && (old_entry.volume_id != file.volume_id || old_entry.mft_reference != file.mft_reference)
                    {
                        mft_removals.push(((old_entry.volume_id, old_ref), file.full_path.as_str()));
                    }
                    if let Some(new_ref) = file.mft_reference {
                        mft_insertions.push(((file.volume_id, new_ref), file.full_path.as_str()));
                    }
                    if previous_is_absent {
                        folded_insertions.push((fold_path_key(&file.full_path), file.full_path.as_str()));
                    }
                }
            }

            meta_table.insert(META_NEXT_FILE_ID, next_file_id)?;
        }

        if !folded_insertions.is_empty() {
            folded_insertions.sort_unstable();
            let mut folded_table = write_transaction.open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
            for (folded_path, full_path) in folded_insertions {
                folded_table.insert(folded_path.as_ref(), full_path)?;
            }
        }

        if secondary_active && (!mft_removals.is_empty() || !mft_insertions.is_empty()) {
            mft_insertions.sort_unstable_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(right.1)));
            let mut mft_table = write_transaction.open_multimap_table(FILES_BY_MFT_TABLE)?;
            for (key, full_path) in mft_removals {
                mft_table.remove(key, full_path)?;
            }
            for (key, full_path) in mft_insertions {
                mft_table.insert(key, full_path)?;
            }
        }

        let revision = bump_index_revision_in_write(&write_transaction)?;
        write_transaction
            .commit()
            .context("Failed to commit batch file insert")?;
        record_committed_revision(self.instance_id, revision);
        debug!("Inserted {} files to database", files.len());
        Ok(files.len())
    }

    /// Read every indexed file and directory in ascending `full_path` order.
    ///
    /// # Errors
    /// Returns an error if the database read fails.
    pub fn get_all_files(&self) -> Result<Vec<FileEntry>> {
        let read_transaction = self.database.begin_read().context("Failed to begin files read")?;
        let files_table = read_transaction.open_table(FILES_TABLE)?;
        let mut entries = Vec::new();
        for row in files_table.iter()? {
            let (path_guard, file_guard) = row?;
            entries.push(file_guard.value().into_entry(path_guard.value().to_string()));
        }
        Ok(entries)
    }

    /// Return all directories of online volumes that have an MFT reference, paired with their volume mount point.
    ///
    /// The references of an offline volume belong to a disk that another one may have replaced at its mount point.
    ///
    /// # Errors
    /// Returns an error if the database read fails.
    pub fn get_directory_mft_paths(&self) -> Result<Vec<DirectoryMftEntry>> {
        let read_transaction = self
            .database
            .begin_read()
            .context("Failed to begin directory MFT read")?;
        let volumes_table = read_transaction.open_table(VOLUMES_TABLE)?;
        let mut mount_points: HashMap<i64, String> = HashMap::new();
        for row in volumes_table.iter()? {
            let (id_guard, vol_guard) = row?;
            let volume = vol_guard.value();
            if volume.is_online {
                mount_points.insert(id_guard.value(), volume.mount_point);
            }
        }

        let files_table = read_transaction.open_table(FILES_TABLE)?;
        let mut directories = Vec::new();
        for row in files_table.iter()? {
            let (path_guard, file_guard) = row?;
            let stored = file_guard.value();
            if stored.is_directory
                && let Some(mft_reference) = stored.mft_reference
                && let Some(mount_point) = mount_points.get(&stored.volume_id)
            {
                directories.push(DirectoryMftEntry {
                    mount_point: mount_point.clone(),
                    mft_reference,
                    full_path: path_guard.value().to_string(),
                });
            }
        }
        Ok(directories)
    }

    /// Return lightweight summaries for all entries, optionally filtered by `volume_id` and `id <= max_id`.
    ///
    /// # Errors
    /// Returns an error if the database read fails.
    pub fn get_file_summaries(&self, volume_id: Option<i64>, max_id: Option<i64>) -> Result<Vec<FileSummary>> {
        let read_transaction = self
            .database
            .begin_read()
            .context("Failed to begin file summaries read")?;
        let files_table = read_transaction.open_table(FILES_TABLE)?;
        let mut summaries = Vec::new();
        for row in files_table.iter()? {
            let (path_guard, file_guard) = row?;
            let stored = file_guard.value();
            if volume_id.is_some_and(|target| stored.volume_id != target) {
                continue;
            }
            if max_id.is_some_and(|limit| stored.id > limit) {
                continue;
            }
            summaries.push(FileSummary {
                id: stored.id,
                volume_id: stored.volume_id,
                full_path: path_guard.value().to_string(),
                is_directory: stored.is_directory,
            });
        }
        Ok(summaries)
    }

    /// Delete multiple file entries by their stored full paths in one transaction.
    ///
    /// # Errors
    /// Returns an error if the write transaction fails.
    pub fn delete_files_by_paths(&self, paths: &[String]) -> Result<usize> {
        if paths.is_empty() {
            return Ok(0);
        }
        let session = self.begin_write_session()?;
        let mut deleted = 0usize;
        for path in paths {
            if session.delete_file_by_path(path)? {
                deleted += 1;
            }
        }
        session.commit()?;
        Ok(deleted)
    }

    /// Get the indexed entry stored at exactly `path`.
    ///
    /// # Errors
    /// Returns an error if the database query fails.
    pub fn get_file_by_path(&self, path: &str) -> Result<Option<FileEntry>> {
        let read_transaction = self.database.begin_read().context("Failed to begin file lookup")?;
        let files_table = read_transaction.open_table(FILES_TABLE)?;
        Ok(files_table
            .get(path)?
            .map(|guard| guard.value().into_entry(path.to_string())))
    }

    /// Get the one entry whose path matches `path` when letter case is ignored.
    ///
    /// Windows paths are case-insensitive, so a tool can report a path spelled differently from the index.
    /// The lookup reads the folded path index, and scans the files table only while a clean scan has it dropped.
    /// Returns nothing when several entries differ only by case.
    ///
    /// # Errors
    /// Returns an error if the database query fails.
    pub fn get_file_by_path_ignoring_case(&self, path: &str) -> Result<Option<FileEntry>> {
        let read_transaction = self
            .database
            .begin_read()
            .context("Failed to begin case-insensitive file lookup")?;
        let files_table = read_transaction.open_table(FILES_TABLE)?;
        let secondary_dropped = read_transaction
            .open_table(META_TABLE)?
            .get(META_SECONDARY_INDEXES_DROPPED)?
            .is_some_and(|guard| guard.value() != 0);
        if secondary_dropped {
            return write_scope::scan_for_path_ignoring_case(&files_table, path);
        }
        let folded_table = read_transaction.open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
        let Some(stored_path) = unique_stored_path_ignoring_case(&folded_table, path)? else {
            return Ok(None);
        };
        Ok(files_table
            .get(stored_path.as_str())?
            .map(|guard| guard.value().into_entry(stored_path)))
    }

    /// Delete a file entry by its path.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn delete_file_by_path(&self, path: &str) -> Result<bool> {
        let session = self.begin_write_session()?;
        let deleted = session.delete_file_by_path(path)?;
        session.commit()?;
        Ok(deleted)
    }

    /// Delete all files for a specific volume.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn delete_files_for_volume(&self, volume_id: i64) -> Result<usize> {
        let write_transaction = self
            .database
            .begin_write()
            .context("Failed to begin volume file deletion")?;
        let count = delete_volume_files_in_write(&write_transaction, volume_id)?;
        let committed_revision = if count > 0 {
            Some(bump_index_revision_in_write(&write_transaction)?)
        } else {
            None
        };
        write_transaction
            .commit()
            .context("Failed to commit volume file deletion")?;
        if let Some(revision) = committed_revision {
            record_committed_revision(self.instance_id, revision);
        }

        debug!("Deleted {} files for volume {}", count, volume_id);
        Ok(count)
    }

    /// Delete a volume and all of its file entries in one transaction.
    ///
    /// Returns the number of deleted file entries,
    /// or `None` when no volume has the id, in which case nothing changes.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn delete_volume(&self, volume_id: i64) -> Result<Option<usize>> {
        let write_transaction = self.database.begin_write().context("Failed to begin volume deletion")?;
        let Some(count) = delete_volume_in_write(&write_transaction, volume_id)? else {
            write_transaction.abort().context("Failed to abort volume deletion")?;
            return Ok(None);
        };
        let revision = bump_index_revision_in_write(&write_transaction)?;
        write_transaction.commit().context("Failed to commit volume deletion")?;
        record_committed_revision(self.instance_id, revision);
        Ok(Some(count))
    }

    /// Drop the secondary indexes of the files table before rewriting whole volumes.
    ///
    /// The primary `full_path` table stays active, so upserts keep working.
    /// Opening the database recreates missing indexes, so a crash never leaves them dropped for good.
    ///
    /// # Errors
    /// Returns an error if an index cannot be dropped.
    pub fn drop_secondary_file_indexes(&self) -> Result<()> {
        schema::drop_secondary_file_indexes(&self.database)
    }

    /// Create the secondary indexes of the files table that do not exist.
    ///
    /// # Errors
    /// Returns an error if an index cannot be created.
    pub fn create_secondary_file_indexes(&self) -> Result<()> {
        schema::create_secondary_file_indexes(&self.database)
    }

    /// Names of the secondary indexes of the files table that do not exist.
    ///
    /// # Errors
    /// Returns an error if the schema cannot be read.
    pub fn missing_secondary_file_indexes(&self) -> Result<Vec<&'static str>> {
        schema::missing_secondary_file_indexes(&self.database)
    }

    /// Return whether any entry is indexed at `path` or strictly beneath it.
    ///
    /// # Errors
    /// Returns an error if the database query fails.
    pub fn has_entries_under_path(&self, path: &str) -> Result<bool> {
        let read_transaction = self
            .database
            .begin_read()
            .context("Failed to begin subtree existence check")?;
        let files_table = read_transaction.open_table(FILES_TABLE)?;
        write_scope::has_subtree_entries(&files_table, path)
    }

    /// Delete a directory and all files under it by path prefix.
    ///
    /// This deletes the directory entry itself
    /// and all entries whose path starts with the directory path followed by a path separator.
    /// Unix paths only treat `/` as a separator so literal backslashes in filenames never match.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn delete_files_under_path(&self, path: &str) -> Result<usize> {
        let session = self.begin_write_session()?;
        let deleted = session.delete_files_under_path(path)?;
        session.commit()?;
        debug!("Deleted {} entries under path {}", deleted, path);
        Ok(deleted)
    }

    /// Set the MFT reference of a directory and every entry under it to the reference `reference_of` returns.
    ///
    /// `reference_of` receives each stored full path and returns its current reference,
    /// or `None` to clear it.
    /// Returns the number of updated entries.
    ///
    /// # Errors
    /// Returns an error if the database query or the update transaction fails.
    pub fn refresh_mft_references_under_path(
        &self,
        path: &str,
        reference_of: impl Fn(&str) -> Option<u64>,
    ) -> Result<usize> {
        let session = self.begin_write_session()?;
        let updated = session.refresh_mft_references_under_path(path, reference_of)?;
        session.commit()?;
        Ok(updated)
    }

    /// Move the indexed directory and its descendants to a new path.
    ///
    /// # Errors
    /// Returns an error if the update conflicts with another indexed path.
    pub fn rebase_files_under_path(&self, old_path: &str, new_path: &str, new_name: &str) -> Result<usize> {
        let session = self.begin_write_session()?;
        let updated = session.rebase_files_under_path(old_path, new_path, new_name)?;
        session.commit()?;
        Ok(updated)
    }

    /// Replace stale destination entries, rebase a directory subtree, and update volume ownership in one transaction.
    ///
    /// Handles subtrees even when the parent directory row itself was not indexed.
    /// Preserves `mft_reference` on same-volume moves and clears it on cross-volume moves.
    /// Returns `0` without modifying destination entries if no source row or descendant is indexed.
    ///
    /// # Errors
    /// Returns an error if the destination is not inside an indexed volume
    /// or if the database transaction cannot be committed.
    pub fn reconcile_moved_directory(&self, old_path: &str, new_path: &str, new_name: &str) -> Result<usize> {
        let session = self.begin_write_session()?;
        let updated = session.reconcile_moved_directory(old_path, new_path, new_name)?;
        session.commit()?;
        Ok(updated)
    }

    /// Replace stale destination entries, rebase a directory subtree, update volume ownership,
    /// and prune any rebased descendants that `scope` now excludes, all in one transaction.
    ///
    /// # Errors
    /// Returns an error if the destination is not inside an indexed volume
    /// or if the database transaction cannot be committed.
    pub fn reconcile_moved_directory_in_scope(
        &self,
        old_path: &str,
        new_path: &str,
        new_name: &str,
        scope: &crate::IndexScope,
    ) -> Result<DirectoryMoveOutcome> {
        let session = self.begin_write_session()?;
        let outcome = session.reconcile_moved_directory_in_scope(old_path, new_path, new_name, scope)?;
        session.commit()?;
        Ok(outcome)
    }

    /// Delete files by their MFT reference numbers for a specific volume.
    ///
    /// This is used for incremental cleanup based on USN journal changes.
    /// Only deletes entries that match both the `volume_id` and one of the MFT references.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn delete_files_by_mft_references(&self, volume_id: i64, mft_references: &[u64]) -> Result<usize> {
        if mft_references.is_empty() {
            return Ok(0);
        }

        let session = self.begin_write_session()?;
        let total_deleted = session.delete_files_by_mft_references(volume_id, mft_references)?;
        session.commit()?;

        if total_deleted > 0 {
            debug!(
                "Deleted {} entries by MFT reference for volume {}",
                total_deleted, volume_id
            );
        }

        Ok(total_deleted)
    }

    /// Delete stale rows on `volume_id` whose MFT reference belongs only to other paths in `entries`.
    ///
    /// Entries without an MFT reference are skipped.
    /// Several entries with one reference are the names of a hard-linked file, and all of them stay.
    /// Returns the number of stale rows removed.
    ///
    /// # Errors
    /// Returns an error if the database transaction fails.
    pub fn delete_stale_mft_paths(&self, volume_id: i64, entries: &[FileEntry]) -> Result<usize> {
        let write_transaction = self
            .database
            .begin_write()
            .context("Failed to begin stale MFT cleanup transaction")?;
        let secondary_active = secondary_indexes_active_in_write(&write_transaction)?;
        let mut stale: Vec<(String, u64)> = Vec::new();
        let mut expected_paths: HashMap<u64, HashSet<&str>> = HashMap::with_capacity(entries.len());
        for entry in entries {
            if let Some(reference) = entry.mft_reference {
                expected_paths
                    .entry(reference)
                    .or_default()
                    .insert(entry.full_path.as_str());
            }
        }

        if secondary_active {
            let mft_table = write_transaction.open_multimap_table(FILES_BY_MFT_TABLE)?;
            for (&reference, expected) in &expected_paths {
                for value in mft_table.get((volume_id, reference))? {
                    let guard = value?;
                    let existing_path = guard.value();
                    if !expected.contains(existing_path) {
                        stale.push((existing_path.to_string(), reference));
                    }
                }
            }
        } else if !expected_paths.is_empty() {
            let files_table = write_transaction.open_table(FILES_TABLE)?;
            for row in files_table.iter()? {
                let (path_guard, file_guard) = row?;
                let stored = file_guard.value();
                let existing_path = path_guard.value();
                if stored.volume_id == volume_id
                    && let Some(reference) = stored.mft_reference
                    && expected_paths
                        .get(&reference)
                        .is_some_and(|expected| !expected.contains(existing_path))
                {
                    stale.push((existing_path.to_string(), reference));
                }
            }
        }

        let total_deleted = stale.len();
        if total_deleted > 0 {
            {
                let mut files_table = write_transaction.open_table(FILES_TABLE)?;
                for (full_path, _) in &stale {
                    let _ = files_table.remove(full_path.as_str())?;
                }
            }
            if secondary_active {
                let mut mft_table = write_transaction.open_multimap_table(FILES_BY_MFT_TABLE)?;
                for (full_path, reference) in &stale {
                    mft_table.remove((volume_id, *reference), full_path.as_str())?;
                }
                drop(mft_table);
                remove_folded_paths(
                    &write_transaction,
                    stale.iter().map(|(full_path, _)| full_path.as_str()),
                )?;
            }
        }

        let committed_revision = if total_deleted > 0 {
            Some(bump_index_revision_in_write(&write_transaction)?)
        } else {
            None
        };
        write_transaction
            .commit()
            .context("Failed to commit stale MFT cleanup")?;
        if let Some(revision) = committed_revision {
            record_committed_revision(self.instance_id, revision);
        }
        Ok(total_deleted)
    }

    /// Find an indexed path by volume and MFT reference.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn get_path_by_mft_reference(&self, volume_id: i64, reference: u64) -> Result<Option<String>> {
        let read_transaction = self.database.begin_read().context("Failed to begin MFT lookup")?;
        if let Ok(mft_table) = read_transaction.open_multimap_table(FILES_BY_MFT_TABLE) {
            if let Some(first) = mft_table.get((volume_id, reference))?.next() {
                return Ok(Some(first?.value().to_string()));
            }
            return Ok(None);
        }

        let files_table = read_transaction.open_table(FILES_TABLE)?;
        for row in files_table.iter()? {
            let (path_guard, file_guard) = row?;
            let stored = file_guard.value();
            if stored.volume_id == volume_id && stored.mft_reference == Some(reference) {
                return Ok(Some(path_guard.value().to_string()));
            }
        }
        Ok(None)
    }

    /// Get database statistics.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_stats(&self) -> Result<DatabaseStats> {
        let read_transaction = self.database.begin_read().context("Failed to begin stats read")?;
        let files_table = read_transaction.open_table(FILES_TABLE)?;
        let mut total_files = 0_u64;
        let mut total_directories = 0_u64;
        let mut total_size = 0_u64;

        for row in files_table.iter()? {
            let (_, file_guard) = row?;
            let stored = file_guard.value();
            if stored.is_directory {
                total_directories += 1;
            } else {
                total_files += 1;
                total_size = total_size.saturating_add(stored.size);
            }
        }

        let volumes_table = read_transaction.open_table(VOLUMES_TABLE)?;
        let volume_count = volumes_table.len()?;

        Ok(DatabaseStats {
            total_files,
            total_directories,
            volume_count,
            total_size,
        })
    }

    /// Get statistics for a specific volume.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_volume_stats(&self, volume_id: i64) -> Result<VolumeStats> {
        let read_transaction = self
            .database
            .begin_read()
            .context("Failed to begin volume stats read")?;
        let files_table = read_transaction.open_table(FILES_TABLE)?;
        let mut file_count = 0_u64;
        let mut directory_count = 0_u64;
        let mut total_size = 0_u64;

        for row in files_table.iter()? {
            let (_, file_guard) = row?;
            let stored = file_guard.value();
            if stored.volume_id == volume_id {
                if stored.is_directory {
                    directory_count += 1;
                } else {
                    file_count += 1;
                    total_size = total_size.saturating_add(stored.size);
                }
            }
        }

        Ok(VolumeStats {
            file_count,
            directory_count,
            total_size,
        })
    }

    /// Update the last USN value for a volume.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn update_volume_usn(&self, volume_id: i64, usn: i64) -> Result<()> {
        let mut session = self.begin_write_session()?;
        session.update_volume_usn(volume_id, usn)?;
        session.commit()
    }

    /// Update the last USN value for a volume by drive letter.
    ///
    /// Returns whether at least one matching volume row was updated.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn update_volume_usn_by_drive(&self, drive_letter: char, usn: i64) -> Result<bool> {
        let mut session = self.begin_write_session()?;
        let updated = session.update_volume_usn_by_drive(drive_letter, usn)?;
        session.commit()?;
        Ok(updated)
    }

    /// Get the last USN value of one volume, or `None` when it has no bookmark or does not exist.
    ///
    /// Several volumes can share a mount point, for example two disks that take turns on one drive letter,
    /// so a caller that knows the mounted volume reads its bookmark by id.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_volume_usn(&self, volume_id: i64) -> Result<Option<i64>> {
        let read_transaction = self.database.begin_read().context("Failed to begin volume USN query")?;
        let volumes_table = read_transaction.open_table(VOLUMES_TABLE)?;
        Ok(volumes_table.get(volume_id)?.and_then(|guard| guard.value().last_usn))
    }

    /// Get the last USN value for a volume by drive letter.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_volume_last_usn(&self, drive_letter: char) -> Result<Option<i64>> {
        let mount_point = format!("{}:", drive_letter.to_ascii_uppercase());
        let mount_point_with_slash = format!("{mount_point}\\");

        let read_transaction = self.database.begin_read().context("Failed to begin volume USN query")?;
        let volumes_table = read_transaction.open_table(VOLUMES_TABLE)?;
        for row in volumes_table.iter()? {
            let (_, vol_guard) = row?;
            let stored = vol_guard.value();
            if stored.mount_point == mount_point || stored.mount_point == mount_point_with_slash {
                return Ok(stored.last_usn);
            }
        }
        Ok(None)
    }

    /// Mark a volume as online or offline.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn set_volume_online(&self, volume_id: i64, is_online: bool) -> Result<()> {
        let write_transaction = self
            .database
            .begin_write()
            .context("Failed to begin volume online status update")?;
        let updated = {
            let mut volumes_table = write_transaction.open_table(VOLUMES_TABLE)?;
            let existing = volumes_table.get(volume_id)?.map(|guard| guard.value());
            if let Some(mut stored) = existing {
                stored.is_online = is_online;
                volumes_table.insert(volume_id, stored)?;
                true
            } else {
                false
            }
        };
        let committed_revision = if updated {
            Some(bump_index_revision_in_write(&write_transaction)?)
        } else {
            None
        };
        write_transaction
            .commit()
            .context("Failed to commit volume online status update")?;
        if let Some(revision) = committed_revision {
            record_committed_revision(self.instance_id, revision);
        }
        Ok(())
    }

    /// Get the maximum file ID in the database.
    ///
    /// Returns 0 if the database is empty.
    /// This is useful for tracking which entries existed before a scan,
    /// so the pruner can skip newly inserted entries.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_max_file_id(&self) -> Result<i64> {
        let read_transaction = self.database.begin_read().context("Failed to begin max ID query")?;
        let files_table = read_transaction.open_table(FILES_TABLE)?;
        let mut max_id = 0_i64;
        for row in files_table.iter()? {
            let (_, file_guard) = row?;
            max_id = max_id.max(file_guard.value().id);
        }
        Ok(max_id)
    }

    /// Update a file entry's path after it has been moved to a new location.
    ///
    /// Updates the full path, filename, and clears the MFT reference (which is no longer valid on a different volume).
    /// The volume ID is left unchanged.
    /// The daemon's next scan will correct it if the file moved to a different volume.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn update_file_path(&self, old_path: &str, new_path: &str, new_name: &str) -> Result<bool> {
        let session = self.begin_write_session()?;
        let updated = session.update_file_path(old_path, new_path, new_name)?;
        session.commit()?;
        Ok(updated)
    }

    /// Reconcile a moved file and optionally replace the indexed destination in one transaction.
    ///
    /// The moved entry takes `mft_reference`, the file reference at its new path,
    /// which the journal reports for the move or the caller reads from the file system.
    /// `None` clears the reference, for a destination where it is unknown or not an NTFS reference.
    /// Returns false without changing the index if the source row is missing.
    ///
    /// # Errors
    /// Returns an error if the destination is not inside an indexed volume
    /// or if the database update cannot be committed.
    pub fn reconcile_moved_file(
        &self,
        old_path: &str,
        new_path: &str,
        new_name: &str,
        overwrite: bool,
        mft_reference: Option<u64>,
    ) -> Result<bool> {
        let session = self.begin_write_session()?;
        let updated = session.reconcile_moved_file(old_path, new_path, new_name, overwrite, mft_reference)?;
        session.commit()?;
        Ok(updated)
    }

    /// Reconcile a file moved over the file that is indexed at `replaced_path`, a spelling other than `new_path`.
    ///
    /// Both names are the same file on disk, so the entry at `replaced_path` is removed in the same transaction.
    /// Returns false and changes nothing when the source has no entry.
    ///
    /// # Errors
    /// Returns an error if the destination volume is not indexed or the transaction fails.
    pub fn reconcile_moved_file_over(
        &self,
        old_path: &str,
        new_path: &str,
        new_name: &str,
        replaced_path: &str,
        mft_reference: Option<u64>,
    ) -> Result<bool> {
        let session = self.begin_write_session()?;
        let updated = session.reconcile_moved_file(old_path, new_path, new_name, true, mft_reference)?;
        if updated {
            session.delete_file_by_path(replaced_path)?;
        }
        session.commit()?;
        Ok(updated)
    }

    /// Spell `destination` the way the index stores it, for an entry that is about to move there.
    ///
    /// Windows paths ignore letter case, and later updates of a directory compare the stored paths exactly.
    /// The directories take the spelling of the nearest one the index knows, or of the mount point of their volume.
    /// The final name is kept, and other platforms keep `destination` unchanged.
    ///
    /// # Errors
    /// Returns an error if the index cannot be read.
    pub fn stored_destination_spelling(&self, destination: &str) -> Result<String> {
        if !cfg!(windows) {
            return Ok(destination.to_string());
        }
        let session = self.begin_write_session()?;
        Ok(session
            .spell_stored_directories(destination)?
            .or_else(|| session.spell_stored_mount_point(destination))
            .unwrap_or_else(|| destination.to_string()))
    }

    /// Reconcile a simultaneous batch of file moves in one transaction, snapshotting every indexed source row
    /// before removing or rewriting any destination row so cycles and chains never lose entries or swap metadata.
    ///
    /// Unindexed sources are never inserted,
    /// and moves whose resolved source and destination match are treated as no-ops.
    ///
    /// # Errors
    /// Returns an error if duplicate resolved source or destination paths appear in `moves`,
    /// if an in-scope destination does not belong to an indexed volume, or if the transaction fails.
    pub fn reconcile_simultaneous_file_moves(&self, moves: &[SimultaneousFileMove]) -> Result<SimultaneousMoveCounts> {
        let session = self.begin_write_session()?;
        let counts = session.reconcile_simultaneous_file_moves(moves)?;
        session.commit()?;
        Ok(counts)
    }

    /// Remove the source index entry after verifying the destination contains identical bytes.
    ///
    /// # Errors
    /// Returns an error if the database transaction fails or the destination volume is not indexed.
    pub fn reconcile_identical_file(&self, old_path: &str, new_path: &str, new_name: &str) -> Result<bool> {
        let session = self.begin_write_session()?;
        let updated = session.reconcile_identical_file(old_path, new_path, new_name)?;
        session.commit()?;
        Ok(updated)
    }

    /// Begin a write batch that applies many index changes in one transaction.
    ///
    /// The batch holds the one write transaction of the database until it is committed or dropped,
    /// so every other writer, in this process or another, waits for it.
    ///
    /// # Errors
    /// Returns an error if the write transaction cannot be opened.
    pub fn begin_write_batch(&self) -> Result<IndexWriteBatch> {
        IndexWriteBatch::begin(self)
    }

    /// Begin a scoped write session for batching multiple mutations in one transaction.
    pub(crate) fn begin_write_session(&self) -> Result<DatabaseWriteSession> {
        DatabaseWriteSession::begin(self.instance_id, &self.database)
    }

    /// Append one batch of pending path changes to the queue in one atomic transaction.
    ///
    /// # Errors
    /// Returns an error if the queue transaction fails.
    pub(crate) fn enqueue_pending_batch(&self, batch: StoredPendingBatch) -> Result<u64> {
        let write_transaction = self.database.begin_write().context("Failed to begin queuing changes")?;
        let batch_id = {
            let mut meta_table = write_transaction.open_table(META_TABLE)?;
            let next_raw = meta_table
                .get(META_NEXT_BATCH_ID)?
                .map_or(1, |guard| guard.value().max(1));
            meta_table.insert(META_NEXT_BATCH_ID, next_raw + 1)?;
            u64::try_from(next_raw).unwrap_or(1)
        };
        {
            let mut pending_table = write_transaction.open_table(PENDING_PATH_CHANGES_TABLE)?;
            pending_table.insert(batch_id, batch)?;
        }
        write_transaction
            .commit()
            .context("Failed to commit the queued changes")?;
        Ok(batch_id)
    }

    /// Return whether the pending change queue contains any batch.
    ///
    /// # Errors
    /// Returns an error if the queue table cannot be read.
    pub(crate) fn has_pending_batches(&self) -> Result<bool> {
        let read_transaction = self
            .database
            .begin_read()
            .context("Failed to check the pending index changes")?;
        for definition in RAW_PENDING_TABLES {
            let pending_table = read_transaction
                .open_table(definition)
                .context("Failed to check the pending index changes")?;
            if !pending_table.is_empty()? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Return the total number of individual changes across all queued batches.
    ///
    /// A batch that cannot be decoded counts as one change.
    ///
    /// # Errors
    /// Returns an error if the queue table cannot be read.
    pub(crate) fn pending_change_count(&self) -> Result<usize> {
        let read_transaction = self
            .database
            .begin_read()
            .context("Failed to count the pending index changes")?;
        let mut total = 0usize;
        for definition in RAW_PENDING_TABLES {
            let pending_table = read_transaction
                .open_table(definition)
                .context("Failed to count the pending index changes")?;
            for row in pending_table.iter()? {
                let (_, value_guard) = row?;
                total += decode_pending_batch(value_guard.value()).map_or(1, |batch| batch.changes.len());
            }
        }
        Ok(total)
    }

    /// Access the underlying `redb` database handle for internal crate modules.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn inner(&self) -> &RedbDatabase {
        &self.database
    }

    /// Reset the filefind index at `path` by deleting the database file.
    ///
    /// # Errors
    /// Returns an error if `path` is a directory or the database file cannot be deleted.
    pub fn reset_at(path: &Path) -> Result<ResetOutcome> {
        if store::inspect_database_file(path)? == store::DatabaseFileFormat::Missing {
            return Ok(ResetOutcome::NotFound);
        }
        match std::fs::remove_file(path) {
            Ok(()) => Ok(ResetOutcome::Deleted {
                path: path.to_path_buf(),
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(ResetOutcome::NotFound),
            Err(error) => Err(error).context("Failed to delete database"),
        }
    }
}

impl Drop for CommitTrackerGuard {
    fn drop(&mut self) {
        COMMIT_TRACKER.set(self.previous);
    }
}

/// Return a canonical string identifying a `filefind` database destination across processes.
///
/// Canonicalizes symlinks on the file or its longest existing ancestor,
/// so callers targeting the same index via different path forms agree on its identity.
#[must_use]
pub fn database_identity(path: &Path) -> String {
    let target = path.to_path_buf();
    let canonical = std::fs::canonicalize(&target).unwrap_or_else(|_| {
        let mut current = target;
        let mut tail = Vec::new();
        while !current.exists() {
            let Some(name) = current.file_name().map(std::ffi::OsStr::to_os_string) else {
                break;
            };
            tail.push(name);
            if !current.pop() {
                break;
            }
        }
        let mut base = std::fs::canonicalize(&current).unwrap_or(current);
        for component in tail.into_iter().rev() {
            base.push(component);
        }
        base
    });

    let normalized = canonical.to_string_lossy();
    #[cfg(windows)]
    {
        normalized
            .strip_prefix(r"\\?\")
            .unwrap_or(&normalized)
            .to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        normalized.into_owned()
    }
}

/// Record a newly committed revision on the current thread when [`Database::with_committed_revision`] is active.
fn record_committed_revision(database_instance_id: u64, revision: u64) {
    if let Some((tracked_id, state)) = COMMIT_TRACKER.get()
        && tracked_id == database_instance_id
    {
        let next = match state {
            CommittedRevision::None => CommittedRevision::Single(revision),
            CommittedRevision::Single(_) | CommittedRevision::Multiple => CommittedRevision::Multiple,
        };
        COMMIT_TRACKER.set(Some((tracked_id, next)));
    }
}

/// Allocate a unique process-local identifier for a newly opened [`Database`].
fn next_database_instance_id() -> u64 {
    NEXT_DATABASE_INSTANCE_ID.fetch_add(1, Ordering::Relaxed)
}

/// Reuse the existing file identifier when replacing a path, or allocate a fresh one.
fn allocate_entry_id(previous: Option<&StoredFile>, next_file_id: &mut i64) -> i64 {
    previous.map_or_else(
        || {
            let id = *next_file_id;
            *next_file_id = next_file_id.saturating_add(1);
            id
        },
        |existing| existing.id,
    )
}

/// Build a transaction-level [`BatchInsertError`] not tied to a single path.
const fn batch_tx_error(error: anyhow::Error) -> BatchInsertError {
    BatchInsertError {
        failed_path: None,
        error,
    }
}

/// Insert `files` one by one inside an open write transaction, returning the inserted count and first failure.
fn insert_files_until_error_in_tx(
    write_transaction: &redb::WriteTransaction,
    files: &[FileEntry],
    valid_volumes: &HashSet<i64>,
    secondary_active: bool,
) -> std::result::Result<(usize, Option<BatchInsertError>), BatchInsertError> {
    let mut meta_table = write_transaction
        .open_table(META_TABLE)
        .map_err(|error| batch_tx_error(anyhow::Error::new(error)))?;
    let mut next_file_id = meta_table
        .get(META_NEXT_FILE_ID)
        .map_err(|error| batch_tx_error(anyhow::Error::new(error)))?
        .map_or(1, |guard| guard.value());
    let mut files_table = write_transaction
        .open_table(FILES_TABLE)
        .map_err(|error| batch_tx_error(anyhow::Error::new(error)))?;
    let mut mft_table = if secondary_active {
        Some(
            write_transaction
                .open_multimap_table(FILES_BY_MFT_TABLE)
                .map_err(|error| batch_tx_error(anyhow::Error::new(error)))?,
        )
    } else {
        None
    };
    let mut folded_table = if secondary_active {
        Some(
            write_transaction
                .open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)
                .map_err(|error| batch_tx_error(anyhow::Error::new(error)))?,
        )
    } else {
        None
    };

    let mut inserted = 0usize;
    let mut failure: Option<BatchInsertError> = None;

    for file in files {
        if !valid_volumes.contains(&file.volume_id) {
            failure = Some(BatchInsertError {
                failed_path: Some(file.full_path.clone()),
                error: anyhow::anyhow!(
                    "FOREIGN KEY constraint failed: volume {} does not exist",
                    file.volume_id
                ),
            });
            break;
        }

        let previous = match files_table.get(file.full_path.as_str()) {
            Ok(option) => option.map(|guard| guard.value()),
            Err(error) => {
                failure = Some(BatchInsertError {
                    failed_path: Some(file.full_path.clone()),
                    error: anyhow::Error::new(error),
                });
                break;
            }
        };
        let entry_id = allocate_entry_id(previous.as_ref(), &mut next_file_id);

        if let Err(error) = files_table.insert(file.full_path.as_str(), StoredFile::from_entry(entry_id, file)) {
            failure = Some(BatchInsertError {
                failed_path: Some(file.full_path.clone()),
                error: anyhow::Error::new(error),
            });
            break;
        }

        if let Some(ref mut mft) = mft_table {
            if let Some(old_entry) = previous
                && let Some(old_ref) = old_entry.mft_reference
                && (old_entry.volume_id != file.volume_id || old_entry.mft_reference != file.mft_reference)
            {
                let _ = mft.remove((old_entry.volume_id, old_ref), file.full_path.as_str());
            }
            if let Some(new_ref) = file.mft_reference
                && let Err(error) = mft.insert((file.volume_id, new_ref), file.full_path.as_str())
            {
                failure = Some(BatchInsertError {
                    failed_path: Some(file.full_path.clone()),
                    error: anyhow::Error::new(error),
                });
                break;
            }
        }
        if let Some(ref mut folded) = folded_table
            && let Err(error) = folded.insert(fold_path_key(&file.full_path).as_ref(), file.full_path.as_str())
        {
            failure = Some(BatchInsertError {
                failed_path: Some(file.full_path.clone()),
                error: anyhow::Error::new(error),
            });
            break;
        }
        inserted += 1;
    }

    if let Err(error) = meta_table.insert(META_NEXT_FILE_ID, next_file_id)
        && failure.is_none()
    {
        failure = Some(batch_tx_error(anyhow::Error::new(error)));
    }

    Ok((inserted, failure))
}

/// Collect the set of existing volume identifiers inside an open write transaction.
fn read_volume_id_set(write_transaction: &redb::WriteTransaction) -> Result<HashSet<i64>> {
    let volumes_table = write_transaction.open_table(VOLUMES_TABLE)?;
    let mut ids = HashSet::new();
    for row in volumes_table.iter()? {
        let (id_guard, _) = row?;
        ids.insert(id_guard.value());
    }
    Ok(ids)
}

/// Mark the volumes offline that `mounted` took its mount point from, and remove the walk volumes it replaces.
fn retire_replaced_volumes_in_write(
    write_transaction: &redb::WriteTransaction,
    mounted_id: i64,
    mounted: &IndexedVolume,
) -> Result<()> {
    let mut replaced = Vec::new();
    {
        let mut volumes_table = write_transaction.open_table(VOLUMES_TABLE)?;
        let mut disconnected = Vec::new();
        for row in volumes_table.iter()? {
            let (id_guard, volume_guard) = row?;
            let volume_id = id_guard.value();
            let other = volume_guard.value().into_volume(volume_id);
            if volume_id == mounted_id {
                continue;
            }
            if replaces_walk_volume(mounted, &other) {
                replaced.push(volume_id);
            } else if other.is_online && is_same_mount_point(&mounted.mount_point, &other.mount_point) {
                disconnected.push((volume_id, other));
            }
        }
        for (volume_id, mut other) in disconnected {
            debug!("Volume {volume_id} is no longer mounted at {}", other.mount_point);
            other.is_online = false;
            volumes_table.insert(volume_id, StoredVolume::from_volume(&other))?;
        }
    }
    for volume_id in replaced {
        delete_volume_in_write(write_transaction, volume_id)?;
    }
    Ok(())
}

/// Whether `other` is a directory walk of the drive that `mounted` is the root volume of.
///
/// A mapped network drive is never such a walk, since a share and a disk are different volumes.
fn replaces_walk_volume(mounted: &IndexedVolume, other: &IndexedVolume) -> bool {
    !mounted.is_walked()
        && is_drive_root(Path::new(&mounted.mount_point))
        && other.is_walked()
        && other.volume_type != VolumeType::Network
        && extract_drive_letter_from_str(&other.mount_point) == extract_drive_letter_from_str(&mounted.mount_point)
}

/// Whether two stored mount points name the same place, however a drive root is spelled.
fn is_same_mount_point(left: &str, right: &str) -> bool {
    normalize_drive_root(Path::new(left)) == normalize_drive_root(Path::new(right))
}

/// Remove a volume, its serial mapping, and all of its entries inside an open write transaction.
///
/// Returns the number of removed entries, or `None` when the volume does not exist.
fn delete_volume_in_write(write_transaction: &redb::WriteTransaction, volume_id: i64) -> Result<Option<usize>> {
    let removed_volume = {
        let mut volumes_table = write_transaction.open_table(VOLUMES_TABLE)?;
        volumes_table.remove(volume_id)?.map(|guard| guard.value())
    };
    let Some(volume) = removed_volume else {
        return Ok(None);
    };
    {
        let mut serial_table = write_transaction.open_table(VOLUME_BY_SERIAL_TABLE)?;
        let maps_to_volume = serial_table
            .get(volume.serial_number.as_str())?
            .is_some_and(|guard| guard.value() == volume_id);
        if maps_to_volume {
            serial_table.remove(volume.serial_number.as_str())?;
        }
    }
    let count = delete_volume_files_in_write(write_transaction, volume_id)?;
    debug!("Deleted volume {volume_id} ({}) and {count} files", volume.mount_point);
    Ok(Some(count))
}

/// Remove every file entry of a volume and its secondary index rows inside an open write transaction.
///
/// Returns the number of removed entries. The caller bumps the index revision and commits.
fn delete_volume_files_in_write(write_transaction: &redb::WriteTransaction, volume_id: i64) -> Result<usize> {
    let secondary_active = secondary_indexes_active_in_write(write_transaction)?;
    let to_delete: Vec<(String, Option<u64>)> = {
        let files_table = write_transaction.open_table(FILES_TABLE)?;
        let mut entries = Vec::new();
        for row in files_table.iter()? {
            let (path_guard, file_guard) = row?;
            let stored = file_guard.value();
            if stored.volume_id == volume_id {
                entries.push((path_guard.value().to_string(), stored.mft_reference));
            }
        }
        entries
    };

    if !to_delete.is_empty() {
        {
            let mut files_table = write_transaction.open_table(FILES_TABLE)?;
            for (full_path, _) in &to_delete {
                let _ = files_table.remove(full_path.as_str())?;
            }
        }
        if secondary_active {
            let mut mft_table = write_transaction.open_multimap_table(FILES_BY_MFT_TABLE)?;
            for (full_path, mft_reference) in &to_delete {
                if let Some(reference) = mft_reference {
                    mft_table.remove((volume_id, *reference), full_path.as_str())?;
                }
            }
            drop(mft_table);
            remove_folded_paths(
                write_transaction,
                to_delete.iter().map(|(full_path, _)| full_path.as_str()),
            )?;
        }
    }
    Ok(to_delete.len())
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use cli_tools_common::system_time_to_unix_seconds;

    use super::*;

    /// Helper to create a test volume.
    fn create_test_volume(serial: &str, mount_point: &str) -> IndexedVolume {
        IndexedVolume {
            id: None,
            serial_number: serial.to_string(),
            label: Some(format!("Test Volume {serial}")),
            mount_point: mount_point.to_string(),
            volume_type: VolumeType::Ntfs,
            last_scan_time: None,
            last_usn: None,
            is_online: true,
        }
    }

    /// Helper to create a test file entry.
    fn create_test_file(volume_id: i64, name: &str, path: &str, size: u64) -> FileEntry {
        FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: name.to_string(),
            full_path: path.to_string(),
            is_directory: false,
            size,
            created_time: Some(SystemTime::now()),
            modified_time: Some(SystemTime::now()),
            mft_reference: None,
        }
    }

    /// Helper to create a test directory entry.
    fn create_test_directory(volume_id: i64, name: &str, path: &str) -> FileEntry {
        FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: name.to_string(),
            full_path: path.to_string(),
            is_directory: true,
            size: 0,
            created_time: Some(SystemTime::now()),
            modified_time: Some(SystemTime::now()),
            mft_reference: None,
        }
    }

    #[test]
    fn test_open_in_memory() {
        let database = Database::open_in_memory().unwrap();
        let stats = database.get_stats().unwrap();
        assert_eq!(stats.total_files, 0);
        assert_eq!(stats.volume_count, 0);
    }

    #[test]
    fn test_open_with_temp_file() {
        let temp_dir = std::env::temp_dir();
        let db_path = temp_dir.join(format!("test_filefind_{}.db", std::process::id()));

        // Open/create database
        let database = Database::open(&db_path).unwrap();
        let stats = database.get_stats().unwrap();
        assert_eq!(stats.total_files, 0);

        // Clean up
        drop(database);
        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn test_insert_and_search_file() {
        let database = Database::open_in_memory().unwrap();

        // Insert a volume first
        let volume = create_test_volume("TEST123", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert a file
        let file = create_test_file(volume_id, "test_document.pdf", "C:\\Documents\\test_document.pdf", 1024);
        database.insert_file(&file).unwrap();

        // Search for the file
        let results = database.search_by_name("document", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "test_document.pdf");
    }

    #[test]
    fn test_glob_matches_wildcards_and_literals() {
        assert!(search::glob_matches("report.txt", "*.txt"));
        assert!(search::glob_matches("file1.txt", "file?.txt"));
        assert!(!search::glob_matches("file10.txt", "file?.txt"));
        assert!(search::glob_matches("test%file", "test%file"));
        assert!(search::glob_matches("test_file", "test_file"));
        assert!(search::glob_matches("Movie [1080p].mkv", "Movie *[1080p]*.mkv"));
        assert!(search::glob_matches("abc", "???"));
        assert!(search::glob_matches("file", "file"));
        assert!(search::glob_matches("", ""));
    }

    #[test]
    fn test_delete_files_under_path_with_forward_slashes() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("FWD_SLASH_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert files with backslash paths (as stored in the database)
        database
            .insert_file(&create_test_directory(volume_id, "Docs", "C:\\Docs"))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "a.txt", "C:\\Docs\\a.txt", 100))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "b.txt", "C:\\Docs\\b.txt", 200))
            .unwrap();

        // Delete using forward slashes — exercises the Cow::Owned normalization branch
        let deleted = database.delete_files_under_path("C:/Docs").unwrap();
        assert_eq!(deleted, 3);

        let results = database.search_by_name("Docs", 10).unwrap();
        assert_eq!(results, []);
    }

    #[test]
    fn test_search_by_glob() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("TEST456", "D:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert test files
        for name in ["report.txt", "report.pdf", "data.txt", "image.png"] {
            let file = create_test_file(volume_id, name, &format!("D:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Search with glob pattern
        let results = database.search_by_glob("*.txt", 10).unwrap();
        assert_eq!(results.len(), 2);

        let results = database.search_by_glob("report.*", 10).unwrap();
        assert_eq!(results.len(), 2);

        let results = database.search_by_glob("data.???", 10).unwrap();
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn test_search_by_regex() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("REGEX_VOL", "R:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert test files
        let files = [
            "IMG_0001.jpg",
            "IMG_0002.jpg",
            "IMG_1234.png",
            "photo_001.jpg",
            "document.pdf",
            "report2024.txt",
        ];

        for name in files {
            let file = create_test_file(volume_id, name, &format!("R:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Search for IMG_ followed by digits
        let results = database.search_by_regex(r"IMG_\d+", false, 10).unwrap();
        assert_eq!(results.len(), 3);

        // Search for files ending in .jpg
        let results = database.search_by_regex(r"\.jpg$", false, 10).unwrap();
        assert_eq!(results.len(), 3);

        // Search for files with exactly 4 digits
        let results = database.search_by_regex(r"\d{4}", false, 10).unwrap();
        assert_eq!(results.len(), 4); // IMG_0001, IMG_0002, IMG_1234, report2024

        // Search for files starting with photo or IMG
        let results = database.search_by_regex(r"^(photo|IMG)", false, 10).unwrap();
        assert_eq!(results.len(), 4);
    }

    #[test]
    fn test_search_by_regex_case_sensitivity() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("CASE_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let files = ["README.md", "readme.txt", "ReadMe.doc", "other.txt"];

        for name in files {
            let file = create_test_file(volume_id, name, &format!("C:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Case-insensitive search (default)
        let results = database.search_by_regex(r"^readme", false, 10).unwrap();
        assert_eq!(results.len(), 3);

        // Case-sensitive search
        let results = database.search_by_regex(r"^readme", true, 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "readme.txt");

        // Case-sensitive search for uppercase
        let results = database.search_by_regex(r"^README", true, 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "README.md");
    }

    #[test]
    fn test_search_by_regex_invalid_pattern() {
        let database = Database::open_in_memory().unwrap();

        // Invalid regex pattern (unclosed bracket)
        let result = database.search_by_regex(r"[invalid", false, 10);
        assert!(result.is_err());

        // Invalid regex pattern (bad repetition)
        let result = database.search_by_regex(r"*invalid", false, 10);
        assert!(result.is_err());
    }

    #[test]
    fn test_search_by_regex_no_results() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("EMPTY_VOL", "E:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let file = create_test_file(volume_id, "document.txt", "E:\\document.txt", 100);
        database.insert_file(&file).unwrap();

        // Search for pattern that won't match
        let results = database.search_by_regex(r"^xyz\d+\.pdf$", false, 10).unwrap();
        assert_eq!(results, []);
    }

    #[test]
    fn test_search_by_regex_special_characters() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("SPECIAL_VOL", "S:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let files = [
            "file.test.txt",
            "file-test.txt",
            "file_test.txt",
            "file(1).txt",
            "file[2].txt",
        ];

        for name in files {
            let file = create_test_file(volume_id, name, &format!("S:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Search for literal dot (escaped)
        let results = database.search_by_regex(r"file\.test", false, 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "file.test.txt");

        // Search for parentheses (escaped)
        let results = database.search_by_regex(r"\(\d\)", false, 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "file(1).txt");

        // Search for brackets (escaped)
        let results = database.search_by_regex(r"\[\d\]", false, 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "file[2].txt");
    }

    #[test]
    fn test_search_by_glob_with_special_characters() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("SPECIAL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert files with special characters in names
        let files = ["file_with_underscore.txt", "file%with%percent.txt", "normal.txt"];

        for name in files {
            let file = create_test_file(volume_id, name, &format!("C:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Searching for literal underscore should match only files with underscore
        let results = database.search_by_glob("*_*", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "file_with_underscore.txt");

        // Searching for literal percent should match only files with percent
        let results = database.search_by_glob("*%*", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "file%with%percent.txt");
    }

    #[test]
    fn test_database_stats() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("STATS123", "E:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert files and directories
        let file = create_test_file(volume_id, "file.txt", "E:\\file.txt", 1000);
        database.insert_file(&file).unwrap();

        let directory = create_test_directory(volume_id, "folder", "E:\\folder");
        database.insert_file(&directory).unwrap();

        let stats = database.get_stats().unwrap();
        assert_eq!(stats.total_files, 1);
        assert_eq!(stats.total_directories, 1);
        assert_eq!(stats.volume_count, 1);
        assert_eq!(stats.total_size, 1000);
    }

    #[test]
    fn test_database_stats_empty() {
        let database = Database::open_in_memory().unwrap();

        let stats = database.get_stats().unwrap();
        assert_eq!(stats.total_files, 0);
        assert_eq!(stats.total_directories, 0);
        assert_eq!(stats.volume_count, 0);
        assert_eq!(stats.total_size, 0);
    }

    #[test]
    fn test_database_stats_with_multiple_volumes() {
        let database = Database::open_in_memory().unwrap();

        // Create multiple volumes
        let volume1 = create_test_volume("VOL1", "C:");
        let volume2 = create_test_volume("VOL2", "D:");
        let volume_id1 = database.upsert_volume(&volume1).unwrap();
        let volume_id2 = database.upsert_volume(&volume2).unwrap();

        // Add files to both volumes
        database
            .insert_file(&create_test_file(volume_id1, "file1.txt", "C:\\file1.txt", 500))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id1, "file2.txt", "C:\\file2.txt", 300))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id2, "file3.txt", "D:\\file3.txt", 200))
            .unwrap();

        let stats = database.get_stats().unwrap();
        assert_eq!(stats.total_files, 3);
        assert_eq!(stats.volume_count, 2);
        assert_eq!(stats.total_size, 1000);
    }

    #[test]
    fn test_get_volume_stats() {
        let database = Database::open_in_memory().unwrap();

        // Create two volumes
        let volume1 = create_test_volume("VOL1", "C:");
        let volume2 = create_test_volume("VOL2", "D:");
        let volume_id1 = database.upsert_volume(&volume1).unwrap();
        let volume_id2 = database.upsert_volume(&volume2).unwrap();

        // Add files and directories to volume 1
        database
            .insert_file(&create_test_file(volume_id1, "file1.txt", "C:\\file1.txt", 500))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id1, "file2.txt", "C:\\file2.txt", 300))
            .unwrap();
        database
            .insert_file(&create_test_directory(volume_id1, "folder", "C:\\folder"))
            .unwrap();

        // Add files to volume 2
        database
            .insert_file(&create_test_file(volume_id2, "file3.txt", "D:\\file3.txt", 1000))
            .unwrap();

        // Check stats for volume 1
        let stats1 = database.get_volume_stats(volume_id1).unwrap();
        assert_eq!(stats1.file_count, 2);
        assert_eq!(stats1.directory_count, 1);
        assert_eq!(stats1.total_size, 800);

        // Check stats for volume 2
        let stats2 = database.get_volume_stats(volume_id2).unwrap();
        assert_eq!(stats2.file_count, 1);
        assert_eq!(stats2.directory_count, 0);
        assert_eq!(stats2.total_size, 1000);
    }

    #[test]
    fn test_get_volume_stats_empty_volume() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("EMPTY", "E:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let stats = database.get_volume_stats(volume_id).unwrap();
        assert_eq!(stats.file_count, 0);
        assert_eq!(stats.directory_count, 0);
        assert_eq!(stats.total_size, 0);
    }

    #[test]
    fn test_upsert_volume_insert() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("NEW_VOL", "F:");
        let volume_id = database.upsert_volume(&volume).unwrap();
        assert!(volume_id > 0);

        let retrieved = database.get_volume_by_serial("NEW_VOL").unwrap();
        assert!(retrieved.is_some());

        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.serial_number, "NEW_VOL");
        assert_eq!(retrieved.mount_point, "F:");
        assert!(retrieved.is_online);
    }

    #[test]
    fn test_upsert_volume_update() {
        let database = Database::open_in_memory().unwrap();

        // Insert initial volume
        let mut volume = create_test_volume("UPDATE_VOL", "G:");
        volume.label = Some("Original Label".to_string());
        database.upsert_volume(&volume).unwrap();

        // Update the same volume with new data
        volume.label = Some("Updated Label".to_string());
        volume.mount_point = "H:".to_string();
        database.upsert_volume(&volume).unwrap();

        // Verify update
        let retrieved = database.get_volume_by_serial("UPDATE_VOL").unwrap().unwrap();
        assert_eq!(retrieved.label, Some("Updated Label".to_string()));
        assert_eq!(retrieved.mount_point, "H:");

        // Should still be only one volume
        let all_volumes = database.get_all_volumes().unwrap();
        assert_eq!(all_volumes.len(), 1);
    }

    #[test]
    fn test_upsert_volume_without_bookmark_preserves_last_usn() {
        let database = Database::open_in_memory().expect("open database");
        let mut volume = create_test_volume("USN-PRESERVE", "C:");
        volume.last_usn = Some(120);
        database.upsert_volume(&volume).expect("insert volume");
        volume.last_usn = None;
        database.upsert_volume(&volume).expect("refresh volume");

        assert_eq!(database.get_volume_last_usn('C').expect("read bookmark"), Some(120));
    }

    #[test]
    fn test_upsert_volume_returns_correct_id_on_update() {
        let database = Database::open_in_memory().unwrap();

        // Insert initial volume and get its ID
        let volume = create_test_volume("ID_CHECK_VOL", "I:");
        let first_id = database.upsert_volume(&volume).unwrap();
        assert!(first_id > 0, "First insert should return a valid ID");

        // Update the same volume and verify we get the same ID back
        let mut updated_volume = create_test_volume("ID_CHECK_VOL", "I:");
        updated_volume.label = Some("Updated".to_string());
        let second_id = database.upsert_volume(&updated_volume).unwrap();

        assert_eq!(
            first_id, second_id,
            "upsert_volume should return the same ID on update, not 0"
        );
        assert!(second_id > 0, "ID should not be 0 after update");

        // Verify the ID can be used as a foreign key
        let file = create_test_file(second_id, "test.txt", "I:\\test.txt", 100);
        let insert_result = database.insert_file(&file);
        assert!(
            insert_result.is_ok(),
            "Should be able to insert file with volume_id from upsert: {:?}",
            insert_result.err()
        );
    }

    #[test]
    fn test_get_volume_by_serial_not_found() {
        let database = Database::open_in_memory().unwrap();

        let result = database.get_volume_by_serial("NONEXISTENT").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_get_all_volumes() {
        let database = Database::open_in_memory().unwrap();

        // Start empty
        let volumes = database.get_all_volumes().unwrap();
        assert_eq!(volumes, []);

        // Add some volumes
        database.upsert_volume(&create_test_volume("VOL_A", "A:")).unwrap();
        database.upsert_volume(&create_test_volume("VOL_B", "B:")).unwrap();
        database.upsert_volume(&create_test_volume("VOL_C", "C:")).unwrap();

        let volumes = database.get_all_volumes().unwrap();
        assert_eq!(volumes.len(), 3);

        let serials: Vec<_> = volumes.iter().map(|volume| volume.serial_number.as_str()).collect();
        assert!(serials.contains(&"VOL_A"));
        assert!(serials.contains(&"VOL_B"));
        assert!(serials.contains(&"VOL_C"));
    }

    #[test]
    fn test_insert_files_batch() {
        let mut database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("BATCH_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let files: Vec<FileEntry> = (0..100)
            .map(|index| {
                create_test_file(
                    volume_id,
                    &format!("file{index}.txt"),
                    &format!("C:\\file{index}.txt"),
                    100,
                )
            })
            .collect();

        let count = database.insert_files_batch(&files).unwrap();
        assert_eq!(count, 100);

        let stats = database.get_stats().unwrap();
        assert_eq!(stats.total_files, 100);
    }

    #[test]
    fn test_insert_files_batch_empty() {
        let mut database = Database::open_in_memory().unwrap();

        let files: Vec<FileEntry> = vec![];
        let count = database.insert_files_batch(&files).unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn test_delete_file_by_path() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("DELETE_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let file_path = "C:\\to_delete.txt";
        database
            .insert_file(&create_test_file(volume_id, "to_delete.txt", file_path, 100))
            .unwrap();

        // Verify file exists
        let results = database.search_by_name("to_delete", 10).unwrap();
        assert_eq!(results.len(), 1);

        // Delete the file
        let deleted = database.delete_file_by_path(file_path).unwrap();
        assert!(deleted);

        // Verify file is gone
        let results = database.search_by_name("to_delete", 10).unwrap();
        assert_eq!(results, []);
    }

    #[test]
    fn test_delete_file_by_path_not_found() {
        let database = Database::open_in_memory().unwrap();

        let deleted = database.delete_file_by_path("C:\\nonexistent.txt").unwrap();
        assert!(!deleted);
    }

    #[test]
    fn test_delete_files_for_volume() {
        let database = Database::open_in_memory().unwrap();

        let volume1 = create_test_volume("VOL_DEL1", "C:");
        let volume2 = create_test_volume("VOL_DEL2", "D:");
        let volume_id1 = database.upsert_volume(&volume1).unwrap();
        let volume_id2 = database.upsert_volume(&volume2).unwrap();

        // Add files to both volumes
        for index in 0..5 {
            database
                .insert_file(&create_test_file(
                    volume_id1,
                    &format!("file{index}.txt"),
                    &format!("C:\\file{index}.txt"),
                    100,
                ))
                .unwrap();
        }
        for index in 0..3 {
            database
                .insert_file(&create_test_file(
                    volume_id2,
                    &format!("other{index}.txt"),
                    &format!("D:\\other{index}.txt"),
                    100,
                ))
                .unwrap();
        }

        // Delete files for volume 1
        let deleted_count = database.delete_files_for_volume(volume_id1).unwrap();
        assert_eq!(deleted_count, 5);

        // Volume 2 files should remain
        let stats = database.get_stats().unwrap();
        assert_eq!(stats.total_files, 3);
    }

    #[test]
    fn test_delete_volume_removes_the_volume_and_only_its_files() {
        let database = Database::open_in_memory().unwrap();
        let kept_id = database.upsert_volume(&create_test_volume("VOL_KEEP", "C:")).unwrap();
        let removed_id = database
            .upsert_volume(&create_test_volume("VOL_GONE", r"D:\scratch\root"))
            .unwrap();
        database
            .insert_file(&create_test_file(kept_id, "keep.txt", r"C:\keep.txt", 10))
            .unwrap();
        for index in 0..3 {
            database
                .insert_file(&create_test_file(
                    removed_id,
                    &format!("gone{index}.txt"),
                    &format!(r"D:\scratch\root\gone{index}.txt"),
                    10,
                ))
                .unwrap();
        }
        let revision_before = database.index_revision().unwrap();

        assert_eq!(database.delete_volume(removed_id).unwrap(), Some(3));

        let volumes = database.get_all_volumes().unwrap();
        assert_eq!(volumes.len(), 1);
        assert_eq!(volumes[0].id, Some(kept_id));
        assert!(database.get_volume_by_serial("VOL_GONE").unwrap().is_none());
        assert!(
            database
                .get_file_by_path(r"D:\scratch\root\gone0.txt")
                .unwrap()
                .is_none()
        );
        assert!(
            database
                .get_file_by_path_ignoring_case(r"d:\scratch\root\gone1.txt")
                .unwrap()
                .is_none()
        );
        assert!(database.get_file_by_path(r"C:\keep.txt").unwrap().is_some());
        assert_eq!(database.get_stats().unwrap().total_files, 1);
        assert!(database.index_revision().unwrap() > revision_before);
    }

    #[test]
    fn test_delete_volume_without_files_still_removes_the_volume() {
        let database = Database::open_in_memory().unwrap();
        let volume_id = database.upsert_volume(&create_test_volume("VOL_EMPTY", "E:")).unwrap();

        assert_eq!(database.delete_volume(volume_id).unwrap(), Some(0));
        assert_eq!(database.get_all_volumes().unwrap().len(), 0);
    }

    #[test]
    fn test_delete_volume_with_unknown_id_changes_nothing() {
        let database = Database::open_in_memory().unwrap();
        database.upsert_volume(&create_test_volume("VOL_ONLY", "C:")).unwrap();
        let revision_before = database.index_revision().unwrap();

        assert_eq!(database.delete_volume(9999).unwrap(), None);
        assert_eq!(database.get_all_volumes().unwrap().len(), 1);
        assert_eq!(database.index_revision().unwrap(), revision_before);
    }

    #[test]
    fn test_deleted_serial_gets_a_new_volume_id_when_indexed_again() {
        let database = Database::open_in_memory().unwrap();
        let first_id = database.upsert_volume(&create_test_volume("VOL_AGAIN", "F:")).unwrap();
        database.delete_volume(first_id).unwrap();

        let second_id = database.upsert_volume(&create_test_volume("VOL_AGAIN", "F:")).unwrap();
        assert_ne!(first_id, second_id);
        assert_eq!(database.get_all_volumes().unwrap().len(), 1);
    }

    #[test]
    fn test_delete_files_by_mft_references() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("MFT_DEL_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Create files with MFT references
        let mut file1 = create_test_file(volume_id, "file1.txt", "C:\\file1.txt", 100);
        file1.mft_reference = Some(1001);
        database.insert_file(&file1).unwrap();

        let mut file2 = create_test_file(volume_id, "file2.txt", "C:\\file2.txt", 200);
        file2.mft_reference = Some(1002);
        database.insert_file(&file2).unwrap();

        let mut file3 = create_test_file(volume_id, "file3.txt", "C:\\file3.txt", 300);
        file3.mft_reference = Some(1003);
        database.insert_file(&file3).unwrap();

        let mut file4 = create_test_file(volume_id, "file4.txt", "C:\\file4.txt", 400);
        file4.mft_reference = None; // No MFT reference
        database.insert_file(&file4).unwrap();

        // Verify all files exist
        let stats = database.get_stats().unwrap();
        assert_eq!(stats.total_files, 4);

        // Delete files by MFT references (1001 and 1003)
        let deleted = database
            .delete_files_by_mft_references(volume_id, &[1001, 1003])
            .unwrap();
        assert_eq!(deleted, 2);

        // Verify correct files remain
        let stats = database.get_stats().unwrap();
        assert_eq!(stats.total_files, 2);

        // file2 (mft_ref 1002) should still exist
        let results = database.search_by_name("file2", 10).unwrap();
        assert_eq!(results.len(), 1);

        // file4 (no mft_ref) should still exist
        let results = database.search_by_name("file4", 10).unwrap();
        assert_eq!(results.len(), 1);

        // file1 and file3 should be gone
        let results = database.search_by_name("file1", 10).unwrap();
        assert_eq!(results, []);
        let results = database.search_by_name("file3", 10).unwrap();
        assert_eq!(results, []);
    }

    #[test]
    fn test_delete_files_by_mft_references_empty_list() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("MFT_EMPTY_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Should return 0 and not error with empty list
        let deleted = database.delete_files_by_mft_references(volume_id, &[]).unwrap();
        assert_eq!(deleted, 0);
    }

    #[test]
    fn test_delete_files_under_path() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("UNDER_PATH_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Create a directory and files under it
        database
            .insert_file(&create_test_directory(volume_id, "MyFolder", "C:\\MyFolder"))
            .unwrap();
        database
            .insert_file(&create_test_file(
                volume_id,
                "file1.txt",
                "C:\\MyFolder\\file1.txt",
                100,
            ))
            .unwrap();
        database
            .insert_file(&create_test_file(
                volume_id,
                "file2.txt",
                "C:\\MyFolder\\file2.txt",
                200,
            ))
            .unwrap();
        database
            .insert_file(&create_test_directory(
                volume_id,
                "SubFolder",
                "C:\\MyFolder\\SubFolder",
            ))
            .unwrap();
        database
            .insert_file(&create_test_file(
                volume_id,
                "nested.txt",
                "C:\\MyFolder\\SubFolder\\nested.txt",
                50,
            ))
            .unwrap();

        // Create a file outside the folder
        database
            .insert_file(&create_test_file(volume_id, "other.txt", "C:\\other.txt", 300))
            .unwrap();

        // Verify all entries exist
        let stats = database.get_stats().unwrap();
        assert_eq!(stats.total_files, 4);
        assert_eq!(stats.total_directories, 2);

        // Delete the folder and everything under it
        let deleted = database.delete_files_under_path("C:\\MyFolder").unwrap();
        assert_eq!(deleted, 5); // 1 dir + 2 files + 1 subdir + 1 nested file

        // Verify the folder and its contents are gone
        let results = database.search_by_name("MyFolder", 10).unwrap();
        assert_eq!(results, []);
        let results = database.search_by_name("file1", 10).unwrap();
        assert_eq!(results, []);
        let results = database.search_by_name("nested", 10).unwrap();
        assert_eq!(results, []);

        // The other file should still exist
        let results = database.search_by_name("other", 10).unwrap();
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn test_delete_files_under_path_not_found() {
        let database = Database::open_in_memory().unwrap();

        // Should return 0 and not error when path doesn't exist
        let deleted = database.delete_files_under_path("C:\\NonExistent").unwrap();
        assert_eq!(deleted, 0);
    }

    #[test]
    fn test_delete_files_under_path_only_directory() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("ONLY_DIR_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Create only a directory (no files under it)
        database
            .insert_file(&create_test_directory(volume_id, "EmptyFolder", "C:\\EmptyFolder"))
            .unwrap();

        // Delete the folder
        let deleted = database.delete_files_under_path("C:\\EmptyFolder").unwrap();
        assert_eq!(deleted, 1);

        // Verify it's gone
        let results = database.search_by_name("EmptyFolder", 10).unwrap();
        assert_eq!(results, []);
    }

    #[test]
    fn test_delete_files_under_path_with_similar_names() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("SIMILAR_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Create folders with similar names
        database
            .insert_file(&create_test_directory(volume_id, "Test", "C:\\Test"))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "file.txt", "C:\\Test\\file.txt", 100))
            .unwrap();
        database
            .insert_file(&create_test_directory(volume_id, "Testing", "C:\\Testing"))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "file.txt", "C:\\Testing\\file.txt", 200))
            .unwrap();
        database
            .insert_file(&create_test_directory(volume_id, "TestData", "C:\\TestData"))
            .unwrap();

        // Delete only C:\Test (not C:\Testing or C:\TestData)
        let deleted = database.delete_files_under_path("C:\\Test").unwrap();
        assert_eq!(deleted, 2); // C:\Test and C:\Test\file.txt

        // C:\Testing and its file should still exist
        let results = database.search_by_path("Testing", 10).unwrap();
        assert_eq!(results.len(), 2);

        // C:\TestData should still exist
        let results = database.search_by_path("TestData", 10).unwrap();
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn test_delete_files_by_mft_references_wrong_volume() {
        let database = Database::open_in_memory().unwrap();

        let volume1 = create_test_volume("VOL1", "C:");
        let volume2 = create_test_volume("VOL2", "D:");
        let volume_id1 = database.upsert_volume(&volume1).unwrap();
        let volume_id2 = database.upsert_volume(&volume2).unwrap();

        // Create file on volume 1
        let mut file = create_test_file(volume_id1, "file.txt", "C:\\file.txt", 100);
        file.mft_reference = Some(1001);
        database.insert_file(&file).unwrap();

        // Try to delete using volume 2's ID - should not delete anything
        let deleted = database.delete_files_by_mft_references(volume_id2, &[1001]).unwrap();
        assert_eq!(deleted, 0);

        // File should still exist
        let results = database.search_by_name("file", 10).unwrap();
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn test_search_by_name_case_insensitive() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("CASE_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        database
            .insert_file(&create_test_file(volume_id, "Document.PDF", "C:\\Document.PDF", 100))
            .unwrap();

        // Search should be case-insensitive
        let results = database.search_by_name("document", 10).unwrap();
        assert_eq!(results.len(), 1);

        let results = database.search_by_name("DOCUMENT", 10).unwrap();
        assert_eq!(results.len(), 1);

        let results = database.search_by_name("pdf", 10).unwrap();
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn test_search_by_name_limit() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("LIMIT_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert many matching files
        for index in 0..50 {
            database
                .insert_file(&create_test_file(
                    volume_id,
                    &format!("document{index}.txt"),
                    &format!("C:\\document{index}.txt"),
                    100,
                ))
                .unwrap();
        }

        // Search with limit
        let results = database.search_by_name("document", 10).unwrap();
        assert_eq!(results.len(), 10);

        let results = database.search_by_name("document", 25).unwrap();
        assert_eq!(results.len(), 25);

        let results = database.search_by_name("document", 100).unwrap();
        assert_eq!(results.len(), 50);
    }

    #[test]
    fn test_search_by_exact_name() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("EXACT_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        database
            .insert_file(&create_test_file(volume_id, "readme.txt", "C:\\readme.txt", 100))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "README.txt", "C:\\docs\\README.txt", 200))
            .unwrap();
        database
            .insert_file(&create_test_file(
                volume_id,
                "readme_backup.txt",
                "C:\\readme_backup.txt",
                150,
            ))
            .unwrap();

        // Exact name search should only match exact names (case-insensitive)
        let results = database.search_by_exact_name("readme.txt", 10).unwrap();
        assert_eq!(results.len(), 2); // readme.txt and README.txt

        // Should not match partial names
        let results = database.search_by_exact_name("readme", 10).unwrap();
        assert_eq!(results, []);
    }

    #[test]
    fn test_search_by_path() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("PATH_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        database
            .insert_file(&create_test_file(
                volume_id,
                "file.txt",
                "C:\\Users\\test\\Documents\\file.txt",
                100,
            ))
            .unwrap();
        database
            .insert_file(&create_test_file(
                volume_id,
                "other.txt",
                "C:\\Users\\admin\\Documents\\other.txt",
                100,
            ))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "readme.txt", "C:\\readme.txt", 100))
            .unwrap();

        // Search by path fragment
        let results = database.search_by_path("Documents", 10).unwrap();
        assert_eq!(results.len(), 2);

        let results = database.search_by_path("Users\\test", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "file.txt");
    }

    #[test]
    fn test_update_volume_usn() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("USN_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Update USN
        database.update_volume_usn(volume_id, 12345).unwrap();

        // Verify update
        let retrieved = database.get_volume_by_serial("USN_VOL").unwrap().unwrap();
        assert_eq!(retrieved.last_usn, Some(12345));
        assert!(retrieved.last_scan_time.is_some());
    }

    #[test]
    fn test_update_volume_usn_by_drive() {
        let database = Database::open_in_memory().unwrap();

        // Test with mount point without trailing slash
        let mut volume1 = create_test_volume("DRIVE_USN1", "C:");
        volume1.mount_point = "C:".to_string();
        database.upsert_volume(&volume1).unwrap();

        // Test with mount point with trailing slash
        let mut volume2 = create_test_volume("DRIVE_USN2", "D:\\");
        volume2.mount_point = "D:\\".to_string();
        database.upsert_volume(&volume2).unwrap();

        // Update USN by drive letter
        database.update_volume_usn_by_drive('C', 111).unwrap();
        database.update_volume_usn_by_drive('D', 222).unwrap();

        // Verify updates
        let vol1 = database.get_volume_by_serial("DRIVE_USN1").unwrap().unwrap();
        assert_eq!(vol1.last_usn, Some(111));

        let vol2 = database.get_volume_by_serial("DRIVE_USN2").unwrap().unwrap();
        assert_eq!(vol2.last_usn, Some(222));
    }

    #[test]
    fn test_get_volume_last_usn() {
        let database = Database::open_in_memory().unwrap();

        // No volume yet
        let usn = database.get_volume_last_usn('X').unwrap();
        assert!(usn.is_none());

        // Add volume with USN
        let mut volume = create_test_volume("USN_GET", "X:");
        volume.last_usn = Some(99999);
        database.upsert_volume(&volume).unwrap();

        let usn = database.get_volume_last_usn('X').unwrap();
        assert_eq!(usn, Some(99999));

        // Test lowercase drive letter
        let usn = database.get_volume_last_usn('x').unwrap();
        assert_eq!(usn, Some(99999));
    }

    #[test]
    fn test_set_volume_online() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("ONLINE_VOL", "Z:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Initially online
        let vol = database.get_volume_by_serial("ONLINE_VOL").unwrap().unwrap();
        assert!(vol.is_online);

        // Set offline
        database.set_volume_online(volume_id, false).unwrap();
        let vol = database.get_volume_by_serial("ONLINE_VOL").unwrap().unwrap();
        assert!(!vol.is_online);

        // Set back online
        database.set_volume_online(volume_id, true).unwrap();
        let vol = database.get_volume_by_serial("ONLINE_VOL").unwrap().unwrap();
        assert!(vol.is_online);
    }

    #[test]
    fn test_volume_type_preserved() {
        let database = Database::open_in_memory().unwrap();

        let volume_types = [
            (VolumeType::Ntfs, "NTFS_VOL"),
            (VolumeType::Local, "LOCAL_VOL"),
            (VolumeType::Network, "NET_VOL"),
            (VolumeType::Removable, "REM_VOL"),
        ];

        for (volume_type, serial) in volume_types {
            let volume = IndexedVolume {
                id: None,
                serial_number: serial.to_string(),
                label: None,
                mount_point: "X:".to_string(),
                volume_type,
                last_scan_time: None,
                last_usn: None,
                is_online: true,
            };
            database.upsert_volume(&volume).unwrap();

            let retrieved = database.get_volume_by_serial(serial).unwrap().unwrap();
            assert_eq!(retrieved.volume_type, volume_type);
        }
    }

    #[test]
    fn test_file_with_timestamps() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("TIME_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let now = SystemTime::now();
        let created = now - std::time::Duration::from_hours(1);
        let modified = now - std::time::Duration::from_mins(1);

        let file = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "timed_file.txt".to_string(),
            full_path: "C:\\timed_file.txt".to_string(),
            is_directory: false,
            size: 500,
            created_time: Some(created),
            modified_time: Some(modified),
            mft_reference: Some(12345),
        };

        database.insert_file(&file).unwrap();

        let results = database.search_by_exact_name("timed_file.txt", 10).unwrap();
        assert_eq!(results.len(), 1);

        let retrieved = &results[0];
        assert!(retrieved.created_time.is_some());
        assert!(retrieved.modified_time.is_some());
        assert_eq!(retrieved.mft_reference, Some(12345));

        // Verify timestamps are approximately correct (within 1 second due to precision loss)
        let created_diff = retrieved
            .created_time
            .unwrap()
            .duration_since(created)
            .unwrap_or_default();
        assert!(created_diff.as_secs() < 2);
    }

    #[test]
    fn test_file_entry_id_assigned() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("ID_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let file = create_test_file(volume_id, "test.txt", "C:\\test.txt", 100);
        let file_id = database.insert_file(&file).unwrap();
        assert!(file_id > 0);

        let results = database.search_by_exact_name("test.txt", 10).unwrap();
        assert!(results[0].id.is_some());
        assert_eq!(results[0].id.unwrap(), file_id);
    }

    #[test]
    fn test_system_time_conversions() {
        // Test epoch
        let epoch = SystemTime::UNIX_EPOCH;
        let unix = system_time_to_unix_seconds(epoch);
        assert_eq!(unix, 0);

        let back = unix_to_system_time(unix);
        assert_eq!(back, Some(epoch));

        // Test a known timestamp
        let timestamp = 1_700_000_000i64;
        let time = unix_to_system_time(timestamp).expect("valid timestamp");
        let back = system_time_to_unix_seconds(time);
        assert_eq!(back, timestamp);

        // Test negative timestamp returns None
        let negative = unix_to_system_time(-1);
        assert_eq!(negative, None);
    }

    #[test]
    fn test_search_empty_pattern() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("EMPTY_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        database
            .insert_file(&create_test_file(volume_id, "file.txt", "C:\\file.txt", 100))
            .unwrap();

        // Empty pattern matches all (because of %% pattern)
        let results = database.search_by_name("", 10).unwrap();
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn test_search_no_results() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("NO_RES_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        database
            .insert_file(&create_test_file(volume_id, "file.txt", "C:\\file.txt", 100))
            .unwrap();

        let results = database.search_by_name("nonexistent_xyz", 10).unwrap();
        assert_eq!(results, []);

        let results = database.search_by_glob("*.xyz", 10).unwrap();
        assert_eq!(results, []);

        let results = database.search_by_exact_name("nothere.txt", 10).unwrap();
        assert_eq!(results, []);
    }

    #[test]
    fn test_large_file_size() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("LARGE_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Test with a very large file size (10 TB)
        let large_size: u64 = 10 * 1024 * 1024 * 1024 * 1024;
        let file = create_test_file(volume_id, "huge.bin", "C:\\huge.bin", large_size);
        database.insert_file(&file).unwrap();

        let results = database.search_by_exact_name("huge.bin", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].size, large_size);

        let stats = database.get_stats().unwrap();
        assert_eq!(stats.total_size, large_size);
    }

    #[test]
    fn test_unicode_filenames() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("UNICODE_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let unicode_names = [
            "文档.txt",
            "документ.pdf",
            "αρχείο.doc",
            "ファイル.txt",
            "emoji_😀_file.txt",
        ];

        for name in unicode_names {
            let file = create_test_file(volume_id, name, &format!("C:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Search for unicode files
        let results = database.search_by_name("文档", 10).unwrap();
        assert_eq!(results.len(), 1);

        let results = database.search_by_glob("*.txt", 10).unwrap();
        assert_eq!(results.len(), 3);

        let results = database.search_by_name("emoji", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].name.contains("😀"));
    }

    #[test]
    fn test_file_with_parent_id() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("PARENT_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert parent directory
        let parent_dir = create_test_directory(volume_id, "Documents", "C:\\Documents");
        let parent_id = database.insert_file(&parent_dir).unwrap();

        // Insert child file with parent reference
        let mut child_file = create_test_file(volume_id, "file.txt", "C:\\Documents\\file.txt", 100);
        child_file.parent_id = Some(parent_id);
        database.insert_file(&child_file).unwrap();

        // Search and verify parent_id is preserved
        let results = database.search_by_exact_name("file.txt", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].parent_id, Some(parent_id));
    }

    #[test]
    fn test_database_stats_default() {
        let stats = DatabaseStats::default();
        assert_eq!(stats.total_files, 0);
        assert_eq!(stats.total_directories, 0);
        assert_eq!(stats.volume_count, 0);
        assert_eq!(stats.total_size, 0);
    }

    #[test]
    fn test_directory_mft_paths_and_file_summaries() {
        let database = Database::open_in_memory().unwrap();
        let volume_id = database.upsert_volume(&create_test_volume("DIR_MFT", "C:")).unwrap();

        let mut directory = create_test_directory(volume_id, "Docs", "C:\\Docs");
        directory.mft_reference = Some(77);
        let dir_id = database.insert_file(&directory).unwrap();
        let file_id = database
            .insert_file(&create_test_file(volume_id, "a.txt", "C:\\Docs\\a.txt", 10))
            .unwrap();

        let directories = database.get_directory_mft_paths().unwrap();
        assert_eq!(
            directories,
            vec![DirectoryMftEntry {
                mount_point: "C:".to_string(),
                mft_reference: 77,
                full_path: "C:\\Docs".to_string(),
            }]
        );

        let all = database.get_file_summaries(None, None).unwrap();
        assert_eq!(all.len(), 2);

        let capped = database.get_file_summaries(Some(volume_id), Some(dir_id)).unwrap();
        assert_eq!(capped.len(), 1);
        assert_eq!(capped[0].id, dir_id);

        assert_eq!(
            database
                .delete_files_by_paths(&["C:\\Docs\\a.txt".to_string()])
                .unwrap(),
            1
        );
        assert_eq!(database.get_file_summaries(None, None).unwrap().len(), 1);
        assert!(file_id > dir_id);
    }

    #[test]
    fn test_volume_label_optional() {
        let database = Database::open_in_memory().unwrap();

        // Volume without label
        let mut volume = create_test_volume("NO_LABEL", "X:");
        volume.label = None;
        database.upsert_volume(&volume).unwrap();

        let retrieved = database.get_volume_by_serial("NO_LABEL").unwrap().unwrap();
        assert!(retrieved.label.is_none());
    }

    #[test]
    fn test_glob_single_character_wildcard() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("SINGLE_WILD", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let files = ["file1.txt", "file2.txt", "file10.txt", "fileX.txt"];
        for name in files {
            database
                .insert_file(&create_test_file(volume_id, name, &format!("C:\\{name}"), 100))
                .unwrap();
        }

        // ? should match single character
        let results = database.search_by_glob("file?.txt", 10).unwrap();
        assert_eq!(results.len(), 3); // file1, file2, fileX

        // Multiple ? wildcards
        let results = database.search_by_glob("file??.txt", 10).unwrap();
        assert_eq!(results.len(), 1); // file10
    }

    #[test]
    fn test_negative_timestamp_returns_none() {
        // Negative timestamps (before Unix epoch) should return None
        assert_eq!(unix_to_system_time(-1), None);
        assert_eq!(unix_to_system_time(-1000), None);
        assert_eq!(unix_to_system_time(i64::MIN), None);

        // Zero and positive timestamps should work
        assert!(unix_to_system_time(0).is_some());
        assert!(unix_to_system_time(1).is_some());
        assert!(unix_to_system_time(1_700_000_000).is_some());

        // Very large timestamps (far future) - use a reasonable upper bound
        // Year 3000 is approximately 32503680000 seconds from epoch
        assert!(unix_to_system_time(32_503_680_000).is_some());
    }

    #[test]
    fn test_file_with_epoch_and_large_u64_fields() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("EDGE_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let mut file = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "edge.bin".to_string(),
            full_path: "C:\\edge.bin".to_string(),
            is_directory: false,
            size: u64::MAX,
            created_time: Some(SystemTime::UNIX_EPOCH),
            modified_time: None,
            mft_reference: Some(u64::MAX),
        };
        database.insert_file(&file).unwrap();

        let retrieved = database.get_file_by_path("C:\\edge.bin").unwrap().unwrap();
        assert_eq!(retrieved.size, u64::MAX);
        assert_eq!(retrieved.created_time, Some(SystemTime::UNIX_EPOCH));
        assert_eq!(retrieved.modified_time, None);
        assert_eq!(retrieved.mft_reference, Some(u64::MAX));
        assert_eq!(
            database
                .get_path_by_mft_reference(volume_id, u64::MAX)
                .unwrap()
                .as_deref(),
            Some("C:\\edge.bin")
        );

        file.size = 123;
        file.mft_reference = Some(12345);
        database.insert_file(&file).unwrap();
        assert_eq!(
            database.get_path_by_mft_reference(volume_id, 12345).unwrap().as_deref(),
            Some("C:\\edge.bin")
        );
        assert_eq!(database.get_path_by_mft_reference(volume_id, u64::MAX).unwrap(), None);
    }

    #[test]
    fn test_search_by_names_all() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("AND_NAME_VOL", "A:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert test files - designed to test AND logic thoroughly:
        // - Files with "config" only
        // - Files with "backup" only
        // - Files with "json" only
        // - Files with combinations of two terms
        // - Files with all three terms
        // - Unrelated files
        let files = [
            // Has: config, backup, json (all three)
            "config_backup.json",
            // Has: config, json (two terms)
            "config_settings.json",
            "my_config_file.json",
            // Has: config, backup (two terms)
            "config_backup.yaml",
            "config_backup.xml",
            // Has: backup, json (two terms)
            "data_backup.json",
            "system_backup.json",
            // Has: config only
            "config.yaml",
            "config.toml",
            "myconfig.txt",
            "app_config_settings.ini",
            // Has: backup only
            "backup.zip",
            "full_backup.tar",
            "backup_2024.db",
            // Has: json only
            "data.json",
            "settings.json",
            "package.json",
            // Has: none of the terms
            "readme.txt",
            "document.pdf",
            "image.png",
        ];

        for name in files {
            let file = create_test_file(volume_id, name, &format!("A:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Test 1: "config" AND "backup" AND "json" - should match only 1 file
        let patterns = vec!["config".to_string(), "backup".to_string(), "json".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "config_backup.json");

        // Test 2: "config" AND "backup" - should match files with both terms
        let patterns = vec!["config".to_string(), "backup".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 3); // config_backup.json, config_backup.yaml, config_backup.xml

        // Test 3: "config" AND "json" - should match files with both terms
        let patterns = vec!["config".to_string(), "json".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 3); // config_backup.json, config_settings.json, my_config_file.json

        // Test 4: "backup" AND "json" - should match files with both terms
        let patterns = vec!["backup".to_string(), "json".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 3); // config_backup.json, data_backup.json, system_backup.json

        // Test 5: Single pattern "config" - should match all files containing config config_backup.json,
        // config_settings.json, my_config_file.json, config_backup.yaml, config_backup.xml,
        // config.yaml, config.toml, myconfig.txt, app_config_settings.ini
        let patterns = vec!["config".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 9); // All files with "config" in name

        // Test 6: No matches - "config" AND "pdf"
        let patterns = vec!["config".to_string(), "pdf".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results, []);

        // Test 7: No matches - "backup" AND "png"
        let patterns = vec!["backup".to_string(), "png".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results, []);

        // Test 8: Empty patterns should return empty results
        let patterns: Vec<String> = vec![];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results, []);

        // Test 9: Four patterns - very restrictive
        let patterns = vec![
            "config".to_string(),
            "backup".to_string(),
            "json".to_string(),
            "xyz".to_string(),
        ];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results, []); // No file has all four terms
    }

    #[test]
    fn test_search_by_globs_all() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("AND_GLOB_VOL", "G:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert test files - designed to test glob AND logic:
        // - Various combinations of: report/summary, 2024/2023, draft/final, pdf/txt/xlsx
        let files = [
            // report + 2024 + final + pdf (all four criteria)
            "report_2024_final.pdf",
            // report + 2024 + draft + pdf
            "report_2024_draft.pdf",
            // report + 2024 + pdf (missing final/draft distinction)
            "report_2024.pdf",
            // report + 2023 + final + pdf
            "report_2023_final.pdf",
            // report + 2023 + draft + pdf
            "report_2023_draft.pdf",
            // summary + 2024 + final + pdf
            "summary_2024_final.pdf",
            // summary + 2024 + pdf
            "summary_2024.pdf",
            // summary + 2023 + pdf
            "summary_2023.pdf",
            // report + 2024 + txt (different extension)
            "report_2024_notes.txt",
            "report_2024_final.txt",
            // report + 2024 + xlsx
            "report_2024_data.xlsx",
            // Just 2024
            "calendar_2024.pdf",
            "notes_2024.txt",
            // Just report
            "report_template.docx",
            "report_old.pdf",
            // Just final
            "final_submission.pdf",
            "final_draft.txt",
            // Unrelated
            "readme.md",
            "config.json",
            "data.csv",
        ];

        for name in files {
            let file = create_test_file(volume_id, name, &format!("G:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Test 1: "report*" AND "*2024*" AND "*final*" AND "*.pdf"
        let patterns = vec![
            "report*".to_string(),
            "*2024*".to_string(),
            "*final*".to_string(),
            "*.pdf".to_string(),
        ];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "report_2024_final.pdf");

        // Test 2: "report*" AND "*2024*" AND "*.pdf" - more results
        let patterns = vec!["report*".to_string(), "*2024*".to_string(), "*.pdf".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 3); // report_2024_final.pdf, report_2024_draft.pdf, report_2024.pdf

        // Test 3: "report*" AND "*final*" - across years
        let patterns = vec!["report*".to_string(), "*final*".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 3); // report_2024_final.pdf, report_2023_final.pdf, report_2024_final.txt

        // Test 4: "*2024*" AND "*.pdf" - reports and summaries report_2024_final.pdf, report_2024_draft.pdf,
        // report_2024.pdf, summary_2024_final.pdf, summary_2024.pdf, calendar_2024.pdf
        let patterns = vec!["*2024*".to_string(), "*.pdf".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 6); // All 2024 PDFs

        // Test 5: "*final*" AND "*.pdf" - final PDFs from any category
        let patterns = vec!["*final*".to_string(), "*.pdf".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 4); // report_2024_final.pdf, report_2023_final.pdf, summary_2024_final.pdf, final_submission.pdf

        // Test 6: "summary*" AND "*2024*" - summaries from 2024
        let patterns = vec!["summary*".to_string(), "*2024*".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 2); // summary_2024_final.pdf, summary_2024.pdf

        // Test 7: No matches - "report*" AND "*2025*"
        let patterns = vec!["report*".to_string(), "*2025*".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results, []);

        // Test 8: No matches - "summary*" AND "*.xlsx"
        let patterns = vec!["summary*".to_string(), "*.xlsx".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results, []);

        // Test 9: Single character wildcard - "report_202?_final.pdf"
        let patterns = vec!["report_202?_final.pdf".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 2); // report_2024_final.pdf, report_2023_final.pdf

        // Test 10: Empty patterns
        let patterns: Vec<String> = vec![];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results, []);
    }

    #[test]
    fn test_search_by_regexes_all() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("AND_REGEX_VOL", "R:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert test files - designed to test regex AND logic:
        // Pattern components: IMG/photo/scan prefix, 3/4 digit numbers, edited/raw/original suffix, jpg/png/tiff extension
        let files = [
            // IMG + 4 digits + edited + jpg (all criteria)
            "IMG_0001_edited.jpg",
            "IMG_1234_edited.jpg",
            // IMG + 4 digits + raw + jpg
            "IMG_0002_raw.jpg",
            "IMG_5678_raw.jpg",
            // IMG + 4 digits + edited + png (different extension)
            "IMG_0003_edited.png",
            "IMG_9999_edited.png",
            // IMG + 4 digits + original + tiff
            "IMG_0004_original.tiff",
            // IMG + 3 digits (fewer digits)
            "IMG_001_edited.jpg",
            "IMG_999_raw.jpg",
            // photo + 4 digits + edited + jpg (different prefix)
            "photo_0001_edited.jpg",
            "photo_1234_edited.jpg",
            // photo + 3 digits + edited + jpg
            "photo_001_edited.jpg",
            "photo_999_raw.jpg",
            // scan + 4 digits + jpg
            "scan_0001_processed.jpg",
            "scan_1234_final.jpg",
            // No digits
            "IMG_test_edited.jpg",
            "photo_summer_raw.jpg",
            // Different patterns entirely
            "document_v1.pdf",
            "report_2024.docx",
            "readme.txt",
            "data_export_12345.csv",
        ];

        for name in files {
            let file = create_test_file(volume_id, name, &format!("R:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Test 1: "^IMG_" AND "\d{4}" AND "edited" AND "\.jpg$" - most restrictive
        let patterns = vec![
            r"^IMG_".to_string(),
            r"\d{4}".to_string(),
            r"edited".to_string(),
            r"\.jpg$".to_string(),
        ];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results.len(), 2); // IMG_0001_edited.jpg, IMG_1234_edited.jpg

        // Test 2: "^IMG_" AND "\d{4}" AND "\.jpg$" - without edited requirement
        let patterns = vec![r"^IMG_".to_string(), r"\d{4}".to_string(), r"\.jpg$".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results.len(), 4); // All IMG with 4 digits and .jpg

        // Test 3: "\d{4}" AND "edited" - 4 digits and edited, any prefix/extension
        // IMG_0001_edited.jpg, IMG_1234_edited.jpg, IMG_0003_edited.png, IMG_9999_edited.png,
        // photo_0001_edited.jpg, photo_1234_edited.jpg
        let patterns = vec![r"\d{4}".to_string(), r"edited".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results.len(), 6); // IMG and photo with 4 digits and edited

        // Test 4: "^IMG_" AND "edited" - IMG prefix with edited, any digit count
        // IMG_0001_edited.jpg, IMG_1234_edited.jpg, IMG_0003_edited.png, IMG_9999_edited.png,
        // IMG_001_edited.jpg, IMG_test_edited.jpg
        let patterns = vec![r"^IMG_".to_string(), r"edited".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results.len(), 6); // All IMG_*_edited.* files

        // Test 5: "\.jpg$" AND "raw" - raw JPGs from any source
        // IMG_0002_raw.jpg, IMG_5678_raw.jpg, IMG_999_raw.jpg, photo_999_raw.jpg, photo_summer_raw.jpg
        let patterns = vec![r"\.jpg$".to_string(), r"raw".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results.len(), 5);

        // Test 6: "^photo_" AND "\d{4}" AND "\.jpg$" - photo with 4 digits, jpg
        let patterns = vec![r"^photo_".to_string(), r"\d{4}".to_string(), r"\.jpg$".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results.len(), 2); // photo_0001_edited.jpg, photo_1234_edited.jpg

        // Test 7: "\d{5}" - 5+ consecutive digits
        let patterns = vec![r"\d{5}".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results.len(), 1); // data_export_12345.csv

        // Test 8: "^scan_" AND "\.jpg$" - scan JPGs
        let patterns = vec![r"^scan_".to_string(), r"\.jpg$".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results.len(), 2); // scan_0001_processed.jpg, scan_1234_final.jpg

        // Test 9: No matches - "^IMG_" AND "\.pdf$"
        let patterns = vec![r"^IMG_".to_string(), r"\.pdf$".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results, []);

        // Test 10: No matches - "^photo_" AND "\d{4}" AND "\.tiff$"
        let patterns = vec![r"^photo_".to_string(), r"\d{4}".to_string(), r"\.tiff$".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results, []);

        // Test 11: Empty patterns
        let patterns: Vec<String> = vec![];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results, []);

        // Test 12: Invalid regex should return error
        let patterns = vec![r"[invalid".to_string()];
        let result = database.search_by_regexes_all(&patterns, false, 100);
        assert!(result.is_err());
    }

    #[test]
    fn test_search_by_names_all_single_pattern() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("SINGLE_VOL", "S:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let file = create_test_file(volume_id, "test_file.txt", "S:\\test_file.txt", 100);
        database.insert_file(&file).unwrap();

        // Single pattern should work like regular search
        let patterns = vec!["test".to_string()];
        let results = database.search_by_names_all(&patterns, 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "test_file.txt");
    }

    #[test]
    fn test_search_by_names_all_case_insensitive() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("CASE_AND_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Files with various case combinations
        let files = [
            "Config_Settings.json",
            "CONFIG_BACKUP.JSON",
            "config_data.json",
            "MyConfig.yaml",
            "SETTINGS_config.xml",
            "Config.txt",
            "settings.json",
            "backup.json",
            "other.txt",
        ];
        for name in files {
            let file = create_test_file(volume_id, name, &format!("C:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Test 1: Case-insensitive AND search - "CONFIG" AND "json"
        let patterns = vec!["CONFIG".to_string(), "json".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 3); // Config_Settings.json, CONFIG_BACKUP.JSON, config_data.json

        // Test 2: Mixed case patterns - "config" AND "SETTINGS"
        let patterns = vec!["config".to_string(), "SETTINGS".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 2); // Config_Settings.json, SETTINGS_config.xml

        // Test 3: "JSON" alone (uppercase)
        let patterns = vec!["JSON".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 5); // All .json files
    }

    #[test]
    fn test_search_by_names_all_with_limit() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("LIMIT_AND_VOL", "L:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert many matching files
        for i in 0..10 {
            let name = format!("config_settings_{i}.json");
            let file = create_test_file(volume_id, &name, &format!("L:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Search with limit
        let patterns = vec!["config".to_string(), "settings".to_string()];
        let results = database.search_by_names_all(&patterns, 5).unwrap();
        assert_eq!(results.len(), 5);
    }

    #[test]
    fn test_search_by_names_all_three_patterns() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("THREE_PAT_VOL", "T:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Files designed to test three-pattern AND logic
        // Each file has different combinations of: app, config, backup, data
        let files = [
            // Has all three: app, config, backup
            "app_config_backup.json",
            "app_backup_config.yaml",
            // Has app + config (missing backup)
            "app_config.json",
            "app_config_settings.yaml",
            "my_app_config.toml",
            // Has app + backup (missing config)
            "app_backup.json",
            "app_data_backup.zip",
            // Has config + backup (missing app)
            "config_backup.json",
            "system_config_backup.tar",
            // Has only app
            "app.exe",
            "myapp.dll",
            "app_launcher.bat",
            // Has only config
            "config.yaml",
            "nginx_config.conf",
            // Has only backup
            "backup.zip",
            "daily_backup.tar.gz",
            // Has none
            "readme.txt",
            "document.pdf",
            "data.csv",
        ];
        for name in files {
            let file = create_test_file(volume_id, name, &format!("T:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Test 1: Three patterns - "app" AND "config" AND "backup"
        let patterns = vec!["app".to_string(), "config".to_string(), "backup".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 2); // app_config_backup.json, app_backup_config.yaml

        // Test 2: Two of the three - "app" AND "config"
        let patterns = vec!["app".to_string(), "config".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 5); // All files with both app and config

        // Test 3: Two of the three - "app" AND "backup"
        let patterns = vec!["app".to_string(), "backup".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 4); // All files with both app and backup

        // Test 4: Two of the three - "config" AND "backup"
        let patterns = vec!["config".to_string(), "backup".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 4); // All files with both config and backup

        // Test 5: Four patterns with impossible fourth term
        let patterns = vec![
            "app".to_string(),
            "config".to_string(),
            "backup".to_string(),
            "xyz".to_string(),
        ];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results, []);
    }

    #[test]
    fn test_search_by_names_all_no_matches() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("NO_MATCH_VOL", "N:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let file = create_test_file(volume_id, "document.txt", "N:\\document.txt", 100);
        database.insert_file(&file).unwrap();

        // Patterns that can't all match
        let patterns = vec!["document".to_string(), "xyz".to_string()];
        let results = database.search_by_names_all(&patterns, 10).unwrap();
        assert_eq!(results, []);
    }

    #[test]
    fn test_search_by_globs_all_with_limit() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("GLOB_LIMIT_VOL", "G:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        for i in 0..10 {
            let name = format!("report_{i}_final.pdf");
            let file = create_test_file(volume_id, &name, &format!("G:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        let patterns = vec!["report*".to_string(), "*final*".to_string()];
        let results = database.search_by_globs_all(&patterns, 3).unwrap();
        assert_eq!(results.len(), 3);
    }

    #[test]
    fn test_search_by_globs_all_question_mark() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("GLOB_Q_VOL", "Q:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let files = ["file1.txt", "file2.txt", "file10.txt", "data1.txt"];
        for name in files {
            let file = create_test_file(volume_id, name, &format!("Q:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // file?.txt matches single char, *.txt matches all
        let patterns = vec!["file?.txt".to_string(), "*.txt".to_string()];
        let results = database.search_by_globs_all(&patterns, 10).unwrap();
        assert_eq!(results.len(), 2); // file1.txt and file2.txt (file10 has 2 chars)
    }

    #[test]
    fn test_search_by_regexes_all_case_sensitive() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("REGEX_CASE_VOL", "R:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let files = ["README.txt", "readme.md", "ReadMe.html"];
        for name in files {
            let file = create_test_file(volume_id, name, &format!("R:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Case-sensitive: only README matches ^README
        let patterns = vec![r"^README".to_string()];
        let results = database.search_by_regexes_all(&patterns, true, 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "README.txt");

        // Case-insensitive: all match ^readme
        let patterns = vec![r"^readme".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 10).unwrap();
        assert_eq!(results.len(), 3);
    }

    #[test]
    fn test_search_by_regexes_all_complex_patterns() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("REGEX_COMPLEX_VOL", "X:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Files with various combinations of:
        // type (report/summary/invoice), year (2023/2024), month (01-12), format (pdf/xlsx/docx)
        let files = [
            // report + 2024 + various months + pdf
            "report_2024_01.pdf",
            "report_2024_02.pdf",
            "report_2024_06.pdf",
            "report_2024_12.pdf",
            // report + 2024 + xlsx
            "report_2024_01.xlsx",
            "report_2024_q1.xlsx",
            // report + 2023 + pdf
            "report_2023_01.pdf",
            "report_2023_12.pdf",
            // summary + 2024 + pdf
            "summary_2024_01.pdf",
            "summary_2024_annual.pdf",
            // summary + 2023 + pdf
            "summary_2023_q4.pdf",
            // invoice + 2024 + pdf
            "invoice_2024_001.pdf",
            "invoice_2024_002.pdf",
            // invoice + 2024 + docx
            "invoice_2024_draft.docx",
            // Mixed/other
            "report_template.docx",
            "2024_calendar.pdf",
            "notes_2024.txt",
            "readme.md",
        ];
        for name in files {
            let file = create_test_file(volume_id, name, &format!("X:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Test 1: "^report" AND "2024" AND "\.pdf$" - 2024 report PDFs
        let patterns = vec![r"^report".to_string(), r"2024".to_string(), r"\.pdf$".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results.len(), 4); // report_2024_01/02/06/12.pdf

        // Test 2: "^report" AND "2024" - 2024 reports in any format
        let patterns = vec![r"^report".to_string(), r"2024".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results.len(), 6); // All report_2024_* files

        // Test 3: "2024" AND "\.pdf$" - all 2024 PDFs
        let patterns = vec![r"2024".to_string(), r"\.pdf$".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results.len(), 9); // All *2024*.pdf files

        // Test 4: "^invoice" AND "2024" AND "\.pdf$"
        let patterns = vec![r"^invoice".to_string(), r"2024".to_string(), r"\.pdf$".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results.len(), 2); // invoice_2024_001.pdf, invoice_2024_002.pdf

        // Test 5: Month pattern - "_0[1-6]\." AND "2024" (first half of year)
        let patterns = vec![r"_0[1-6]\.".to_string(), r"2024".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results.len(), 5); // Files with months 01-06 and 2024

        // Test 6: "^(report|summary)" AND "2024" AND "\.pdf$" - reports or summaries
        let patterns = vec![
            r"^(report|summary)".to_string(),
            r"2024".to_string(),
            r"\.pdf$".to_string(),
        ];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results.len(), 6); // 4 reports + 2 summaries

        // Test 7: No matches - "^invoice" AND "2023"
        let patterns = vec![r"^invoice".to_string(), r"2023".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert_eq!(results, []);
    }

    #[test]
    fn test_search_by_regexes_all_multiple_invalid() {
        let database = Database::open_in_memory().unwrap();

        // Second pattern is invalid
        let patterns = vec![r"valid".to_string(), r"[invalid".to_string()];
        let result = database.search_by_regexes_all(&patterns, false, 10);
        assert!(result.is_err());
    }

    #[test]
    fn test_search_by_names_all_overlapping_patterns() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("OVERLAP_VOL", "O:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Files with overlapping/repeated substrings
        let files = [
            "configconfig.txt",       // config appears twice
            "config.txt",             // config once
            "myconfig.txt",           // config once
            "config_config_file.txt", // config twice with separator
            "testtest.txt",           // test appears twice
            "test.txt",               // test once
            "other.txt",              // no config or test
        ];
        for name in files {
            let file = create_test_file(volume_id, name, &format!("O:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Test 1: Both patterns are "config" - should match all files with "config"
        let patterns = vec!["config".to_string(), "config".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 4);

        // Test 2: "config" AND "file" - only one file has both
        let patterns = vec!["config".to_string(), "file".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "config_config_file.txt");

        // Test 3: "test" twice - matches files with "test"
        let patterns = vec!["test".to_string(), "test".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 2); // testtest.txt, test.txt

        // Test 4: "config" AND "test" - no file has both
        let patterns = vec!["config".to_string(), "test".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results, []);
    }

    #[test]
    fn test_search_by_names_all_special_sql_characters() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("SQL_CHAR_VOL", "S:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Files with SQL special characters
        let files = ["100%_complete.txt", "test_file.txt", "100%_done.txt"];
        for name in files {
            let file = create_test_file(volume_id, name, &format!("S:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Search for files with "100" and "%" - the % in the search is literal
        let patterns = vec!["100".to_string(), "%".to_string()];
        let results = database.search_by_names_all(&patterns, 10).unwrap();
        assert_eq!(results.len(), 2); // 100%_complete.txt and 100%_done.txt
    }

    #[test]
    fn test_search_by_globs_all_no_matches() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("GLOB_NO_MATCH", "G:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Files with various extensions and prefixes
        let files = [
            "document.pdf",
            "report.pdf",
            "notes.txt",
            "readme.txt",
            "data.csv",
            "image.png",
            "photo.jpg",
        ];
        for name in files {
            let file = create_test_file(volume_id, name, &format!("G:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Test 1: Impossible - same file can't have two different extensions
        let patterns = vec!["*.pdf".to_string(), "*.txt".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results, []);

        // Test 2: Impossible - "report*" AND "*.txt" (report files are PDFs)
        let patterns = vec!["report*".to_string(), "*.txt".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results, []);

        // Test 3: Impossible - "data*" AND "*.pdf"
        let patterns = vec!["data*".to_string(), "*.pdf".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results, []);

        // Test 4: Pattern that matches nothing at all
        let patterns = vec!["xyz*".to_string(), "*.abc".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results, []);
    }

    #[test]
    fn test_search_by_names_all_unicode() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("UNICODE_AND_VOL", "U:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Files with various unicode characters from different languages
        let files = [
            // Japanese + config
            "日本語_config.txt",
            "設定_config.json",
            // Chinese + config
            "config_设置.txt",
            "中文_config.yaml",
            // Japanese + Chinese + config (all three)
            "日本語_设置_config.xml",
            // config only (ASCII)
            "config_test.txt",
            "myconfig.ini",
            // Japanese only
            "日本語_ファイル.txt",
            "設定.yaml",
            // Chinese only
            "设置_文件.txt",
            "中文文档.pdf",
            // Other unicode (Korean, emoji)
            "한국어_config.txt",
            "config_📁_folder.txt",
            // No unicode
            "readme.txt",
            "document.pdf",
        ];
        for name in files {
            let file = create_test_file(volume_id, name, &format!("U:\\{name}"), 100);
            database.insert_file(&file).unwrap();
        }

        // Test 1: "config" AND "日本語" (Japanese)
        let patterns = vec!["config".to_string(), "日本語".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 2); // 日本語_config.txt, 日本語_设置_config.xml

        // Test 2: "config" AND "设置" (Chinese for "settings")
        let patterns = vec!["config".to_string(), "设置".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 2); // config_设置.txt, 日本語_设置_config.xml

        // Test 3: "日本語" AND "设置" AND "config" (Japanese + Chinese + English)
        let patterns = vec!["日本語".to_string(), "设置".to_string(), "config".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "日本語_设置_config.xml");

        // Test 4: "config" AND emoji
        let patterns = vec!["config".to_string(), "📁".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "config_📁_folder.txt");

        // Test 5: Korean AND config
        let patterns = vec!["한국어".to_string(), "config".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "한국어_config.txt");

        // Test 6: No matches - Japanese AND Chinese without config
        let patterns = vec!["日本語".to_string(), "中文".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert_eq!(results, []);
    }

    #[test]
    fn test_get_max_file_id_empty_database() {
        let database = Database::open_in_memory().unwrap();

        let max_id = database.get_max_file_id().unwrap();
        assert_eq!(max_id, 0);
    }

    #[test]
    fn test_get_max_file_id_with_entries() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL001", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert some files
        let file1 = create_test_file(volume_id, "file1.txt", "C:\\file1.txt", 100);
        let file2 = create_test_file(volume_id, "file2.txt", "C:\\file2.txt", 200);
        let file3 = create_test_file(volume_id, "file3.txt", "C:\\file3.txt", 300);

        database.insert_file(&file1).unwrap();
        let max_after_first = database.get_max_file_id().unwrap();
        assert!(max_after_first > 0);

        database.insert_file(&file2).unwrap();
        let max_after_second = database.get_max_file_id().unwrap();
        assert!(max_after_second > max_after_first);

        database.insert_file(&file3).unwrap();
        let max_after_third = database.get_max_file_id().unwrap();
        assert!(max_after_third > max_after_second);
    }

    #[test]
    fn test_get_max_file_id_after_deletion() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL002", "D:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert files
        let file1 = create_test_file(volume_id, "file1.txt", "D:\\file1.txt", 100);
        let file2 = create_test_file(volume_id, "file2.txt", "D:\\file2.txt", 200);

        database.insert_file(&file1).unwrap();
        database.insert_file(&file2).unwrap();

        let max_before_delete = database.get_max_file_id().unwrap();

        // Delete first file - max should remain the same (IDs don't get reused)
        database.delete_file_by_path(&file1.full_path).unwrap();

        let max_after_delete = database.get_max_file_id().unwrap();
        assert_eq!(max_after_delete, max_before_delete);
    }

    #[test]
    fn test_update_file_path() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL010", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let mut file = create_test_file(volume_id, "report.txt", "C:\\docs\\report.txt", 500);
        file.mft_reference = Some(12345);
        database.insert_file(&file).unwrap();

        // Update the path (simulating a move to a different directory)
        let updated = database
            .update_file_path("C:\\docs\\report.txt", "M:\\Data\\report.txt", "report.txt")
            .unwrap();
        assert!(updated);

        // Old path should no longer be found
        let old_results = database.search_by_path("C:\\docs\\report.txt", 10).unwrap();
        assert_eq!(old_results, []);

        // New path should be found
        let new_results = database.search_by_path("M:\\Data\\report.txt", 10).unwrap();
        assert_eq!(new_results.len(), 1);
        assert_eq!(new_results[0].full_path, "M:\\Data\\report.txt");
        assert_eq!(new_results[0].name, "report.txt");
        assert_eq!(new_results[0].size, 500);
        // MFT reference should be cleared since the file moved to a different volume
        assert!(new_results[0].mft_reference.is_none());
    }

    #[test]
    fn test_rebase_directory_preserves_children_and_other_paths() {
        let database = Database::open_in_memory().expect("open database");
        let volume_id = database
            .upsert_volume(&create_test_volume("REBASE", "C:"))
            .expect("insert volume");
        for (name, path) in [
            ("old", "C:\\old"),
            ("child.txt", "C:\\old\\child.txt"),
            ("nested.txt", "C:\\old\\sub\\nested.txt"),
            ("unrelated.txt", "C:\\old_extra\\unrelated.txt"),
        ] {
            database
                .insert_file(&create_test_file(volume_id, name, path, 1))
                .expect("insert file");
        }

        assert_eq!(
            database
                .rebase_files_under_path("C:\\old", "C:\\new", "new")
                .expect("rename directory"),
            3
        );
        assert_eq!(
            database
                .search_by_path("C:\\new\\sub\\nested.txt", 10)
                .expect("search child")
                .len(),
            1
        );
        assert_eq!(
            database
                .search_by_path("C:\\old_extra\\unrelated.txt", 10)
                .expect("search other")
                .len(),
            1
        );
        assert_eq!(
            database.search_by_path("C:\\old\\child.txt", 10).expect("search old"),
            []
        );
    }

    #[test]
    fn test_reconcile_moved_file_replaces_indexed_destination() {
        let database = Database::open_in_memory().expect("open database");
        let source_volume = database
            .upsert_volume(&create_test_volume("MOVE-SOURCE", "C:"))
            .expect("source volume");
        let dest_volume = database
            .upsert_volume(&create_test_volume("MOVE-DEST", "D:"))
            .expect("dest volume");
        database
            .insert_file(&create_test_file(source_volume, "data.txt", "C:\\data.txt", 12))
            .expect("source");
        database
            .insert_file(&create_test_file(dest_volume, "data.txt", "D:\\data.txt", 4))
            .expect("dest");

        assert!(
            database
                .reconcile_moved_file("C:\\data.txt", "D:\\data.txt", "data.txt", true, None)
                .expect("reconcile")
        );
        assert_eq!(database.search_by_path("C:\\data.txt", 10).expect("search source"), []);
        let destination = database.search_by_path("D:\\data.txt", 10).expect("search dest");
        assert_eq!(destination.len(), 1);
        assert_eq!(destination[0].size, 12);
        assert_eq!(destination[0].volume_id, dest_volume);
    }

    #[test]
    fn test_reconcile_moved_file_uses_indexed_destination_volume_without_destination_row() {
        let database = Database::open_in_memory().expect("open database");
        let source_volume = database
            .upsert_volume(&create_test_volume("SOURCE", "C:"))
            .expect("source volume");
        let destination_volume = database
            .upsert_volume(&create_test_volume("DESTINATION", "D:"))
            .expect("destination volume");
        database
            .insert_file(&create_test_file(source_volume, "data.txt", "C:\\data.txt", 12))
            .expect("source");

        assert!(
            database
                .reconcile_moved_file("C:\\data.txt", "D:\\new\\data.txt", "data.txt", false, None)
                .expect("reconcile")
        );
        let moved = database.search_by_path("D:\\new\\data.txt", 10).expect("search moved");
        assert_eq!(moved[0].volume_id, destination_volume);
    }

    #[test]
    fn test_reconcile_moved_file_rejects_unindexed_destination_volume() {
        let database = Database::open_in_memory().expect("open database");
        let volume_id = database
            .upsert_volume(&create_test_volume("SOURCE-ONLY", "C:"))
            .expect("source volume");
        database
            .insert_file(&create_test_file(volume_id, "data.txt", "C:\\data.txt", 12))
            .expect("source");

        assert!(
            database
                .reconcile_moved_file("C:\\data.txt", "D:\\data.txt", "data.txt", false, None)
                .is_err()
        );
        assert_eq!(
            database.search_by_path("C:\\data.txt", 1).expect("search source").len(),
            1
        );
        assert_eq!(
            database.search_by_path("D:\\data.txt", 1).expect("search destination"),
            []
        );
    }

    #[test]
    fn test_reconcile_moved_file_uses_indexed_destination_row_when_mount_differs() {
        let database = Database::open_in_memory().expect("open database");
        let source_volume = database
            .upsert_volume(&create_test_volume("ROW-SOURCE", "C:"))
            .expect("source volume");
        let destination_volume = database
            .upsert_volume(&create_test_volume("ROW-DESTINATION", "X:"))
            .expect("destination volume");
        database
            .insert_file(&create_test_file(source_volume, "data.txt", "C:\\data.txt", 12))
            .expect("source");
        database
            .insert_file(&create_test_file(destination_volume, "data.txt", "D:\\data.txt", 8))
            .expect("destination");

        assert!(
            database
                .reconcile_moved_file("C:\\data.txt", "D:\\data.txt", "data.txt", true, None)
                .expect("reconcile")
        );
        assert_eq!(
            database.search_by_path("D:\\data.txt", 1).expect("search destination")[0].volume_id,
            destination_volume
        );
    }

    #[test]
    fn test_reconcile_moved_file_replaces_stale_destination_row_without_overwrite() {
        let database = Database::open_in_memory().expect("open database");
        let volume_id = database
            .upsert_volume(&create_test_volume("MOVE-STALE", "C:"))
            .expect("volume");
        database
            .insert_file(&create_test_file(volume_id, "data.txt", "C:\\source\\data.txt", 12))
            .expect("source");
        database
            .insert_file(&create_test_file(volume_id, "data.txt", "C:\\dest\\data.txt", 4))
            .expect("stale destination");

        assert!(
            database
                .reconcile_moved_file("C:\\source\\data.txt", "C:\\dest\\data.txt", "data.txt", false, None)
                .expect("reconcile")
        );
        assert_eq!(
            database
                .search_by_path("C:\\source\\data.txt", 10)
                .expect("search source"),
            []
        );
        let destination = database.search_by_path("C:\\dest\\data.txt", 10).expect("search dest");
        assert_eq!(destination.len(), 1);
        assert_eq!(destination[0].size, 12);
    }

    #[test]
    fn test_reconcile_identical_file_keeps_indexed_destination() {
        let database = Database::open_in_memory().expect("open database");
        let volume = database
            .upsert_volume(&create_test_volume("SAME", "C:"))
            .expect("volume");
        database
            .insert_file(&create_test_file(volume, "data.txt", "C:\\source\\data.txt", 12))
            .expect("source");
        database
            .insert_file(&create_test_file(volume, "data.txt", "C:\\dest\\data.txt", 42))
            .expect("destination");

        assert!(
            database
                .reconcile_identical_file("C:\\source\\data.txt", "C:\\dest\\data.txt", "data.txt")
                .expect("reconcile")
        );
        assert_eq!(
            database
                .search_by_path("C:\\source\\data.txt", 1)
                .expect("search source"),
            []
        );
        assert_eq!(
            database
                .search_by_path("C:\\dest\\data.txt", 1)
                .expect("search destination")[0]
                .size,
            42
        );
    }

    #[test]
    fn test_reconcile_moved_file_missing_source_preserves_destination() {
        let database = Database::open_in_memory().expect("open database");
        let volume_id = database
            .upsert_volume(&create_test_volume("MOVE-MISSING", "C:"))
            .expect("volume");
        database
            .insert_file(&create_test_file(volume_id, "data.txt", "C:\\dest\\data.txt", 4))
            .expect("dest");

        assert!(
            !database
                .reconcile_moved_file("C:\\missing\\data.txt", "C:\\dest\\data.txt", "data.txt", true, None)
                .expect("reconcile")
        );
        assert_eq!(
            database.search_by_path("C:\\dest\\data.txt", 10).expect("search dest")[0].size,
            4
        );
    }

    #[test]
    fn test_reconcile_moved_file_conflict_rolls_back() {
        let database = Database::open_in_memory().expect("open database");
        let volume_id = database
            .upsert_volume(&create_test_volume("MOVE-CONFLICT", "C:"))
            .expect("volume");
        database
            .insert_file(&create_test_file(volume_id, "data.txt", "C:\\source\\data.txt", 12))
            .expect("source");
        database
            .insert_file(&create_test_file(volume_id, "data.txt", "C:\\dest\\data.txt", 4))
            .expect("dest");

        assert!(
            database
                .reconcile_moved_file("C:\\source\\data.txt", "C:\\dest\\data.txt", "data.txt", false, None)
                .expect("reconcile")
        );
        assert_eq!(
            database
                .search_by_path("C:\\source\\data.txt", 10)
                .expect("search source"),
            []
        );
        assert_eq!(
            database.search_by_path("C:\\dest\\data.txt", 10).expect("search dest")[0].size,
            12
        );
    }

    #[test]
    fn test_update_file_path_not_found() {
        let database = Database::open_in_memory().unwrap();

        let updated = database
            .update_file_path("C:\\nonexistent.txt", "D:\\moved.txt", "moved.txt")
            .unwrap();
        assert!(!updated);
    }

    #[test]
    fn test_update_file_path_preserves_other_fields() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL011", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let file = create_test_file(volume_id, "data.bin", "C:\\old\\data.bin", 1024);
        database.insert_file(&file).unwrap();

        database
            .update_file_path("C:\\old\\data.bin", "D:\\new\\data.bin", "data.bin")
            .unwrap();

        let results = database.search_by_path("D:\\new\\data.bin", 10).unwrap();
        assert_eq!(results.len(), 1);
        // Volume ID is intentionally left unchanged (daemon's next scan will fix it)
        assert_eq!(results[0].volume_id, volume_id);
        assert_eq!(results[0].size, 1024);
        assert!(!results[0].is_directory);
    }

    #[test]
    fn test_update_file_path_with_name_change() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL012", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let file = create_test_file(volume_id, "old_name.txt", "C:\\folder\\old_name.txt", 100);
        database.insert_file(&file).unwrap();

        // Move and rename
        database
            .update_file_path("C:\\folder\\old_name.txt", "D:\\archive\\new_name.txt", "new_name.txt")
            .unwrap();

        let results = database.search_by_path("D:\\archive\\new_name.txt", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "new_name.txt");
        assert_eq!(results[0].full_path, "D:\\archive\\new_name.txt");
    }

    #[test]
    fn test_find_duplicates_empty_database() {
        let database = Database::open_in_memory().unwrap();
        let groups = database.find_duplicates().unwrap();
        assert_eq!(groups, []);
    }

    #[test]
    fn test_find_duplicates_no_duplicates() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL_DUP1", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        database
            .insert_file(&create_test_file(volume_id, "alpha.txt", "C:\\alpha.txt", 100))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "beta.pdf", "C:\\beta.pdf", 200))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "gamma.docx", "C:\\gamma.docx", 300))
            .unwrap();

        let groups = database.find_duplicates().unwrap();
        assert_eq!(groups, []);
    }

    #[test]
    fn test_find_duplicates_same_stem_different_extensions() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL_DUP2", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        database
            .insert_file(&create_test_file(volume_id, "report.txt", "C:\\report.txt", 100))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "report.pdf", "C:\\docs\\report.pdf", 200))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "unique.txt", "C:\\unique.txt", 50))
            .unwrap();

        let groups = database.find_duplicates().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "report");
        assert_eq!(groups[0].1.len(), 2);
    }

    #[test]
    fn test_find_duplicates_case_insensitive() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL_DUP3", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        database
            .insert_file(&create_test_file(volume_id, "Report.txt", "C:\\Report.txt", 100))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "REPORT.pdf", "C:\\docs\\REPORT.pdf", 200))
            .unwrap();
        database
            .insert_file(&create_test_file(
                volume_id,
                "report.docx",
                "C:\\other\\report.docx",
                300,
            ))
            .unwrap();

        let groups = database.find_duplicates().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "report");
        assert_eq!(groups[0].1.len(), 3);
    }

    #[test]
    fn test_find_duplicates_excludes_directories() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL_DUP4", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // File with name "src"
        database
            .insert_file(&create_test_file(volume_id, "src.txt", "C:\\src.txt", 100))
            .unwrap();

        // Directory with name "src" - should NOT be considered
        database
            .insert_file(&create_test_directory(volume_id, "src", "C:\\projects\\src"))
            .unwrap();

        let groups = database.find_duplicates().unwrap();
        // Only one file with stem "src", directory excluded, so no duplicates
        assert_eq!(groups, []);
    }

    #[test]
    fn test_find_duplicates_no_extension() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL_DUP5", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Files without extensions share the whole name as stem
        database
            .insert_file(&create_test_file(volume_id, "Makefile", "C:\\project1\\Makefile", 100))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "Makefile", "C:\\project2\\Makefile", 200))
            .unwrap();

        let groups = database.find_duplicates().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "makefile");
        assert_eq!(groups[0].1.len(), 2);
    }

    #[test]
    fn test_find_duplicates_dotfile_stem() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL_DUP6", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Dotfiles like .gitignore have the whole name as stem (dot at position 0)
        database
            .insert_file(&create_test_file(volume_id, ".gitignore", "C:\\repo1\\.gitignore", 50))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, ".gitignore", "C:\\repo2\\.gitignore", 60))
            .unwrap();

        let groups = database.find_duplicates().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, ".gitignore");
        assert_eq!(groups[0].1.len(), 2);
    }

    #[test]
    fn test_find_duplicates_multiple_dots_uses_last() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL_DUP7", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // "archive.tar.gz" has stem "archive.tar"
        // "archive.tar.bz2" has stem "archive.tar"
        // These should be duplicates
        database
            .insert_file(&create_test_file(
                volume_id,
                "archive.tar.gz",
                "C:\\archive.tar.gz",
                1000,
            ))
            .unwrap();
        database
            .insert_file(&create_test_file(
                volume_id,
                "archive.tar.bz2",
                "C:\\backup\\archive.tar.bz2",
                900,
            ))
            .unwrap();

        let groups = database.find_duplicates().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "archive.tar");
        assert_eq!(groups[0].1.len(), 2);
    }

    #[test]
    fn test_find_duplicates_multiple_groups() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL_DUP8", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Group 1: "report" stem
        database
            .insert_file(&create_test_file(volume_id, "report.txt", "C:\\report.txt", 100))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "report.pdf", "C:\\report.pdf", 200))
            .unwrap();

        // Group 2: "data" stem
        database
            .insert_file(&create_test_file(volume_id, "data.csv", "C:\\data.csv", 300))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "data.json", "C:\\data.json", 400))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "data.xml", "C:\\data.xml", 500))
            .unwrap();

        // No group: unique file
        database
            .insert_file(&create_test_file(volume_id, "readme.md", "C:\\readme.md", 10))
            .unwrap();

        let groups = database.find_duplicates().unwrap();
        assert_eq!(groups.len(), 2);

        // Groups should be ordered alphabetically by stem
        assert_eq!(groups[0].0, "data");
        assert_eq!(groups[0].1.len(), 3);
        assert_eq!(groups[1].0, "report");
        assert_eq!(groups[1].1.len(), 2);
    }

    #[test]
    fn test_find_duplicates_ordered_by_full_path_within_group() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL_DUP9", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        database
            .insert_file(&create_test_file(
                volume_id,
                "config.yaml",
                "C:\\z_project\\config.yaml",
                100,
            ))
            .unwrap();
        database
            .insert_file(&create_test_file(
                volume_id,
                "config.toml",
                "C:\\a_project\\config.toml",
                200,
            ))
            .unwrap();
        database
            .insert_file(&create_test_file(
                volume_id,
                "config.json",
                "C:\\m_project\\config.json",
                300,
            ))
            .unwrap();

        let groups = database.find_duplicates().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].1.len(), 3);

        // Files within a group should be sorted by full_path
        assert_eq!(groups[0].1[0].full_path, "C:\\a_project\\config.toml");
        assert_eq!(groups[0].1[1].full_path, "C:\\m_project\\config.json");
        assert_eq!(groups[0].1[2].full_path, "C:\\z_project\\config.yaml");
    }

    #[test]
    fn test_find_duplicates_across_volumes() {
        let database = Database::open_in_memory().unwrap();

        let volume1 = create_test_volume("SERIAL_DUP10A", "C:");
        let volume_id1 = database.upsert_volume(&volume1).unwrap();

        let volume2 = create_test_volume("SERIAL_DUP10B", "D:");
        let volume_id2 = database.upsert_volume(&volume2).unwrap();

        database
            .insert_file(&create_test_file(volume_id1, "notes.txt", "C:\\notes.txt", 100))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id2, "notes.md", "D:\\notes.md", 200))
            .unwrap();

        let groups = database.find_duplicates().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "notes");
        assert_eq!(groups[0].1.len(), 2);
    }

    #[test]
    fn test_find_duplicates_exact_same_name() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL_DUP11", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Same exact filename in different directories
        database
            .insert_file(&create_test_file(
                volume_id,
                "readme.md",
                "C:\\project1\\readme.md",
                100,
            ))
            .unwrap();
        database
            .insert_file(&create_test_file(
                volume_id,
                "readme.md",
                "C:\\project2\\readme.md",
                200,
            ))
            .unwrap();

        let groups = database.find_duplicates().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "readme");
        assert_eq!(groups[0].1.len(), 2);
    }

    #[test]
    fn test_find_duplicates_unicode_stems() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL_DUP12", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        database
            .insert_file(&create_test_file(
                volume_id,
                "\u{00e9}tude.txt",
                "C:\\\u{00e9}tude.txt",
                100,
            ))
            .unwrap();
        database
            .insert_file(&create_test_file(
                volume_id,
                "\u{00e9}tude.pdf",
                "C:\\docs\\\u{00e9}tude.pdf",
                200,
            ))
            .unwrap();

        let groups = database.find_duplicates().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "\u{00e9}tude");
        assert_eq!(groups[0].1.len(), 2);
    }

    #[test]
    fn test_find_duplicates_single_file_not_duplicate() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL_DUP13", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Each stem appears only once - no duplicates
        database
            .insert_file(&create_test_file(volume_id, "alpha.txt", "C:\\alpha.txt", 100))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "beta.txt", "C:\\beta.txt", 200))
            .unwrap();
        database
            .insert_file(&create_test_file(volume_id, "gamma.txt", "C:\\gamma.txt", 300))
            .unwrap();

        let groups = database.find_duplicates().unwrap();
        assert_eq!(groups, []);
    }

    #[test]
    fn test_find_duplicates_preserves_file_entry_fields() {
        let database = Database::open_in_memory().unwrap();
        let volume = create_test_volume("SERIAL_DUP14", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        let mut file1 = create_test_file(volume_id, "photo.jpg", "C:\\photos\\photo.jpg", 5000);
        file1.mft_reference = Some(99999);
        database.insert_file(&file1).unwrap();

        let file2 = create_test_file(volume_id, "photo.png", "C:\\images\\photo.png", 8000);
        database.insert_file(&file2).unwrap();

        let groups = database.find_duplicates().unwrap();
        assert_eq!(groups.len(), 1);

        let entries = &groups[0].1;
        // Sorted by full_path, so images comes before photos
        assert_eq!(entries[0].name, "photo.png");
        assert_eq!(entries[0].size, 8000);
        assert_eq!(entries[1].name, "photo.jpg");
        assert_eq!(entries[1].size, 5000);
        assert_eq!(entries[1].mft_reference, Some(99999));
    }
}

#[cfg(test)]
mod test_schema_version {
    use cli_tools_db::store::current_component_version;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn new_database_records_the_index_schema_version() {
        let temp = TempDir::new().unwrap();
        let database = Database::open(&temp.path().join("filefind.redb")).unwrap();

        assert_eq!(
            current_component_version(database.inner(), INDEX_SCHEMA_COMPONENT).unwrap(),
            INDEX_SCHEMA_VERSION
        );
    }

    #[test]
    fn in_memory_database_records_the_index_schema_version() {
        let database = Database::open_in_memory().unwrap();

        assert_eq!(
            current_component_version(database.inner(), INDEX_SCHEMA_COMPONENT).unwrap(),
            INDEX_SCHEMA_VERSION
        );
    }

    #[test]
    fn reopening_a_current_database_keeps_the_version_and_entries() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("filefind.redb");
        let database = Database::open(&path).unwrap();
        database
            .upsert_volume(&IndexedVolume {
                id: None,
                serial_number: "REOPEN".into(),
                label: None,
                mount_point: "C:".into(),
                volume_type: VolumeType::Ntfs,
                is_online: true,
                last_scan_time: None,
                last_usn: None,
            })
            .unwrap();
        drop(database);

        let reopened = Database::open(&path).unwrap();

        assert_eq!(
            current_component_version(reopened.inner(), INDEX_SCHEMA_COMPONENT).unwrap(),
            INDEX_SCHEMA_VERSION
        );
        assert_eq!(reopened.get_stats().unwrap().volume_count, 1);
    }
}

#[cfg(test)]
mod test_subtree_paths {
    use super::*;

    fn database_with_entries(paths: &[(&str, bool)]) -> Database {
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume {
                id: None,
                serial_number: "SUBTREE".into(),
                label: None,
                mount_point: "/".into(),
                volume_type: VolumeType::Local,
                is_online: true,
                last_scan_time: None,
                last_usn: None,
            })
            .unwrap();
        for (full_path, is_directory) in paths {
            let name = full_path.rsplit(['/', '\\']).next().unwrap();
            database
                .insert_file(&FileEntry {
                    id: None,
                    volume_id,
                    parent_id: None,
                    name: name.to_string(),
                    full_path: (*full_path).to_string(),
                    is_directory: *is_directory,
                    size: 1,
                    created_time: None,
                    modified_time: None,
                    mft_reference: None,
                })
                .unwrap();
        }
        database
    }

    fn indexed_paths(database: &Database) -> Vec<String> {
        let mut paths: Vec<String> = database
            .search_by_path("", 100)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn deletes_a_forward_slash_directory_and_its_descendants() {
        let database = database_with_entries(&[
            ("/data/dir", true),
            ("/data/dir/a.txt", false),
            ("/data/dir/nested/b.txt", false),
            ("/data/dirx/c.txt", false),
        ]);

        let deleted = database.delete_files_under_path("/data/dir").unwrap();

        assert_eq!(deleted, 3);
        assert_eq!(indexed_paths(&database), vec!["/data/dirx/c.txt"]);
    }

    #[test]
    fn deletes_a_backslash_directory_given_with_forward_slashes() {
        let database = database_with_entries(&[
            (r"C:\data\dir", true),
            (r"C:\data\dir\a.txt", false),
            (r"C:\data\dirx\c.txt", false),
        ]);

        let deleted = database.delete_files_under_path("C:/data/dir").unwrap();

        assert_eq!(deleted, 2);
        assert_eq!(indexed_paths(&database), vec![r"C:\data\dirx\c.txt"]);
    }

    #[test]
    fn get_file_by_path_finds_only_the_exact_path() {
        let database = database_with_entries(&[("/data/dir", true), ("/data/dir/a.txt", false)]);

        let directory = database.get_file_by_path("/data/dir").unwrap().unwrap();
        let file = database.get_file_by_path("/data/dir/a.txt").unwrap().unwrap();

        assert!(directory.is_directory);
        assert!(!file.is_directory);
        assert_eq!(file.name, "a.txt");
        assert!(database.get_file_by_path("/data/di").unwrap().is_none());
        assert!(database.get_file_by_path("/data/dir/missing.txt").unwrap().is_none());
    }
}

#[cfg(test)]
mod test_reconcile_moved_directory {
    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    #[test]
    fn cross_volume_move_updates_volume_id_and_clears_mft_reference() {
        let database = Database::open_in_memory().unwrap();
        let volume_a = database
            .upsert_volume(&IndexedVolume::new("VOL-A".into(), "/data/a".into(), VolumeType::Local))
            .unwrap();
        let volume_b = database
            .upsert_volume(&IndexedVolume::new("VOL-B".into(), "/data/b".into(), VolumeType::Local))
            .unwrap();

        for (volume_id, path, is_directory, mft) in [
            (volume_a, "/data/a/show", true, Some(100)),
            (volume_a, "/data/a/show/ep1.mkv", false, Some(101)),
            (volume_a, "/data/a/show\\literal", false, Some(102)),
            (volume_b, "/data/b/show", true, Some(200)),
            (volume_b, "/data/b/show/stale.mkv", false, Some(201)),
        ] {
            let name = Path::new(path).file_name().unwrap().to_string_lossy().into_owned();
            database
                .insert_file(&FileEntry {
                    id: None,
                    volume_id,
                    parent_id: None,
                    name,
                    full_path: path.into(),
                    is_directory,
                    size: 5,
                    created_time: None,
                    modified_time: None,
                    mft_reference: mft,
                })
                .unwrap();
        }

        let moved = database
            .reconcile_moved_directory("/data/a/show", "/data/b/show", "show")
            .unwrap();
        assert_eq!(moved, 2);

        let moved_dir = database.get_file_by_path("/data/b/show").unwrap().unwrap();
        let moved_file = database.get_file_by_path("/data/b/show/ep1.mkv").unwrap().unwrap();
        assert_eq!(moved_dir.volume_id, volume_b);
        assert_eq!(moved_file.volume_id, volume_b);
        assert_eq!(moved_dir.mft_reference, None);
        assert_eq!(moved_file.mft_reference, None);
        assert!(database.get_file_by_path("/data/b/show/stale.mkv").unwrap().is_none());
        // Literal backslash in Unix filename must stay untouched on volume_a.
        let literal = database.get_file_by_path("/data/a/show\\literal").unwrap().unwrap();
        assert_eq!(literal.volume_id, volume_a);
        assert_eq!(literal.mft_reference, Some(102));
    }

    #[test]
    fn same_volume_move_preserves_mft_reference_and_handles_missing_parent_row() {
        let database = Database::open_in_memory().unwrap();
        let volume = database
            .upsert_volume(&IndexedVolume::new("NTFS-C".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();

        // Only descendants are indexed.
        // Parent directory row C:\old is absent.
        database
            .insert_file(&FileEntry {
                id: None,
                volume_id: volume,
                parent_id: None,
                name: "ep1.mkv".into(),
                full_path: r"C:\old\ep1.mkv".into(),
                is_directory: false,
                size: 10,
                created_time: None,
                modified_time: None,
                mft_reference: Some(777),
            })
            .unwrap();

        let moved = database.reconcile_moved_directory(r"C:\old", r"C:\new", "new").unwrap();
        assert_eq!(moved, 1);

        let entry = database.get_file_by_path(r"C:\new\ep1.mkv").unwrap().unwrap();
        assert_eq!(entry.volume_id, volume);
        assert_eq!(entry.mft_reference, Some(777));
    }

    #[test]
    fn unindexed_cross_volume_destination_rolls_back_without_deleting_destination() {
        let database = Database::open_in_memory().unwrap();
        let volume = database
            .upsert_volume(&IndexedVolume::new("NTFS-C".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();
        database
            .insert_file(&FileEntry::new(volume, "dir".into(), r"C:\dir".into(), true))
            .unwrap();
        database
            .insert_file(&FileEntry::new(volume, "a.txt".into(), r"C:\dir\a.txt".into(), false))
            .unwrap();

        let result = database.reconcile_moved_directory(r"C:\dir", r"Z:\dir", "dir");
        assert!(result.is_err());
        assert!(database.get_file_by_path(r"C:\dir").unwrap().is_some());
        assert!(database.get_file_by_path(r"C:\dir\a.txt").unwrap().is_some());
    }
}

#[cfg(test)]
mod test_insert_files_until_error {
    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    fn database_with_volume() -> (Database, i64) {
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("VOL".into(), "/data".into(), VolumeType::Local))
            .unwrap();
        (database, volume_id)
    }

    fn entry(volume_id: i64, path: &str) -> FileEntry {
        let name = path.rsplit('/').next().unwrap().to_string();
        FileEntry::new(volume_id, name, path.to_string(), false)
    }

    #[test]
    fn inserts_every_entry() {
        let (database, volume_id) = database_with_volume();
        let files = vec![entry(volume_id, "/data/a.txt"), entry(volume_id, "/data/sub/b.txt")];
        assert_eq!(database.insert_files_until_error(&files).unwrap(), 2);
        assert!(database.get_file_by_path("/data/a.txt").unwrap().is_some());
        assert!(database.get_file_by_path("/data/sub/b.txt").unwrap().is_some());
    }

    #[test]
    fn empty_batch_inserts_nothing() {
        let (database, _) = database_with_volume();
        assert_eq!(database.insert_files_until_error(&[]).unwrap(), 0);
    }

    #[test]
    fn keeps_entries_before_the_failure_and_skips_the_rest() {
        let (database, volume_id) = database_with_volume();
        let missing_volume = volume_id + 100;
        let files = vec![
            entry(volume_id, "/data/first.txt"),
            entry(missing_volume, "/data/broken.txt"),
            entry(volume_id, "/data/after.txt"),
        ];
        let failure = database.insert_files_until_error(&files).unwrap_err();
        assert_eq!(failure.failed_path.as_deref(), Some("/data/broken.txt"));
        assert!(database.get_file_by_path("/data/first.txt").unwrap().is_some());
        assert!(database.get_file_by_path("/data/broken.txt").unwrap().is_none());
        assert!(database.get_file_by_path("/data/after.txt").unwrap().is_none());

        // The connection is usable again after the failed batch
        database.insert_file(&entry(volume_id, "/data/later.txt")).unwrap();
        assert!(database.get_file_by_path("/data/later.txt").unwrap().is_some());
    }

    #[test]
    fn matches_a_series_of_single_inserts() {
        let (batched, volume_id) = database_with_volume();
        let (single, _) = database_with_volume();
        let files = vec![
            entry(volume_id, "/data/one.txt"),
            entry(volume_id, "/data/one.txt"),
            entry(volume_id + 7, "/data/bad.txt"),
            entry(volume_id, "/data/two.txt"),
        ];
        let _ = batched.insert_files_until_error(&files);
        for file in &files {
            if single.insert_file(file).is_err() {
                break;
            }
        }
        for file in &files {
            assert_eq!(
                batched.get_file_by_path(&file.full_path).unwrap().is_some(),
                single.get_file_by_path(&file.full_path).unwrap().is_some(),
                "{}",
                file.full_path
            );
        }
    }
}

#[cfg(test)]
mod test_find_duplicates_stems {
    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    fn database_with(paths: &[(&str, &str)]) -> Database {
        let mut database = Database::open_in_memory().unwrap();
        let drive_c = database
            .upsert_volume(&IndexedVolume::new("C".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();
        let drive_d = database
            .upsert_volume(&IndexedVolume::new("D".into(), "D:".into(), VolumeType::Ntfs))
            .unwrap();
        let entries: Vec<FileEntry> = paths
            .iter()
            .map(|(name, path)| {
                let volume_id = if path.starts_with('D') { drive_d } else { drive_c };
                FileEntry::new(volume_id, (*name).to_string(), (*path).to_string(), false)
            })
            .collect();
        database.insert_files_batch(&entries).unwrap();
        database
    }

    /// Duplicate groups as stems with their file paths.
    fn groups(database: &Database) -> Vec<(String, Vec<String>)> {
        database
            .find_duplicates()
            .unwrap()
            .into_iter()
            .map(|(stem, files)| (stem, files.into_iter().map(|file| file.full_path).collect()))
            .collect()
    }

    fn group(stem: &str, paths: &[&str]) -> (String, Vec<String>) {
        (stem.to_string(), paths.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn mixed_case_names_share_a_lowercase_stem() {
        let database = database_with(&[
            ("Movie.MKV", "C:\\b\\Movie.MKV"),
            ("movie.srt", "C:\\a\\movie.srt"),
            ("MOVIE.nfo", "D:\\MOVIE.nfo"),
            ("unique.txt", "C:\\unique.txt"),
        ]);
        assert_eq!(
            groups(&database),
            vec![group(
                "movie",
                &["C:\\a\\movie.srt", "C:\\b\\Movie.MKV", "D:\\MOVIE.nfo"]
            )]
        );
    }

    #[test]
    fn non_ascii_stems_lowercase_with_a_final_sigma() {
        let database = database_with(&[
            ("ΟΔΟΣ.txt", "C:\\ΟΔΟΣ.txt"),
            ("οδος.mp3", "C:\\x\\οδος.mp3"),
            ("οδοσ.doc", "C:\\y\\οδοσ.doc"),
            ("Ärger.TXT", "C:\\Ärger.TXT"),
            ("äRGER.md", "D:\\äRGER.md"),
        ]);
        assert_eq!(
            groups(&database),
            vec![
                group("ärger", &["C:\\Ärger.TXT", "D:\\äRGER.md"]),
                group("οδος", &["C:\\x\\οδος.mp3", "C:\\ΟΔΟΣ.txt"]),
            ]
        );
    }

    #[test]
    fn names_without_extensions_and_dotfiles_use_the_whole_name() {
        let database = database_with(&[
            ("README", "C:\\a\\README"),
            ("readme.md", "C:\\b\\readme.md"),
            (".env", "C:\\a\\.env"),
            (".ENV", "D:\\.ENV"),
            ("archive.tar.gz", "C:\\archive.tar.gz"),
            ("archive.tar", "D:\\archive.tar"),
        ]);
        assert_eq!(
            groups(&database),
            vec![
                group(".env", &["C:\\a\\.env", "D:\\.ENV"]),
                group("readme", &["C:\\a\\README", "C:\\b\\readme.md"]),
            ]
        );
    }

    #[test]
    fn groups_span_drives_and_keep_entry_fields() {
        let database = database_with(&[("clip.mp4", "C:\\clip.mp4"), ("clip.mov", "D:\\clip.mov")]);
        let duplicates = database.find_duplicates().unwrap();
        assert_eq!(duplicates.len(), 1);
        let (stem, files) = &duplicates[0];
        assert_eq!(stem, "clip");
        assert_eq!(files[0].name, "clip.mp4");
        assert!(files[0].id.is_some());
        assert_ne!(files[0].volume_id, files[1].volume_id);
    }

    #[test]
    fn directories_are_ignored() {
        let mut database = database_with(&[("data.txt", "C:\\data.txt")]);
        let volume_id = database.get_volume_id_for_path("C:\\").unwrap().unwrap();
        database
            .insert_files_batch(&[FileEntry::new(volume_id, "data".into(), "C:\\data".into(), true)])
            .unwrap();
        assert_eq!(groups(&database), Vec::new());
    }
}

#[cfg(test)]
mod test_unix_out_of_root_reconciliation {
    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    fn unix_database_with_root(root: &str) -> (Database, i64) {
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("UNIX-ROOT".into(), root.into(), VolumeType::Local))
            .unwrap();
        (database, volume_id)
    }

    #[test]
    fn reconcile_moved_file_rejects_unindexed_unix_destination() {
        let (database, volume_id) = unix_database_with_root("/data/indexed");
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "a.txt".into(),
                "/data/indexed/a.txt".into(),
                false,
            ))
            .unwrap();

        let result = database.reconcile_moved_file("/data/indexed/a.txt", "/outside/a.txt", "a.txt", false, None);

        assert!(
            result.is_err(),
            "move outside indexed Unix root should fail: {result:?}"
        );
        assert!(database.get_file_by_path("/data/indexed/a.txt").unwrap().is_some());
        assert!(database.get_file_by_path("/outside/a.txt").unwrap().is_none());
    }

    #[test]
    fn reconcile_moved_directory_rejects_unindexed_unix_destination() {
        let (database, volume_id) = unix_database_with_root("/data/indexed");
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "show".into(),
                "/data/indexed/show".into(),
                true,
            ))
            .unwrap();
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "ep1.mkv".into(),
                "/data/indexed/show/ep1.mkv".into(),
                false,
            ))
            .unwrap();

        let result = database.reconcile_moved_directory("/data/indexed/show", "/outside/show", "show");

        assert!(
            result.is_err(),
            "directory move outside indexed Unix root should fail: {result:?}"
        );
        assert!(database.get_file_by_path("/data/indexed/show").unwrap().is_some());
        assert!(database.get_file_by_path("/outside/show").unwrap().is_none());
        assert!(database.get_file_by_path("/outside/show/ep1.mkv").unwrap().is_none());
    }

    #[test]
    fn reconcile_identical_file_rejects_unindexed_unix_destination() {
        let (database, volume_id) = unix_database_with_root("/data/indexed");
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "a.txt".into(),
                "/data/indexed/a.txt".into(),
                false,
            ))
            .unwrap();

        let result = database.reconcile_identical_file("/data/indexed/a.txt", "/outside/a.txt", "a.txt");

        assert!(
            result.is_err(),
            "reconciling identical file into unindexed Unix root should fail: {result:?}"
        );
        assert!(database.get_file_by_path("/data/indexed/a.txt").unwrap().is_some());
        assert!(database.get_file_by_path("/outside/a.txt").unwrap().is_none());
    }
}

#[cfg(test)]
mod test_delete_stale_mft_paths {
    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    #[test]
    fn removes_stale_rows_sharing_mft_reference_on_same_volume() {
        let mut database = Database::open_in_memory().unwrap();
        let volume_c = database
            .upsert_volume(&IndexedVolume::new("NTFS-C".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();
        let volume_d = database
            .upsert_volume(&IndexedVolume::new("NTFS-D".into(), "D:".into(), VolumeType::Ntfs))
            .unwrap();

        let mut old_entry = FileEntry::new(volume_c, "old.txt".into(), r"C:\old.txt".into(), false);
        old_entry.mft_reference = Some(100);
        let mut other_volume_entry = FileEntry::new(volume_d, "same_ref.txt".into(), r"D:\same_ref.txt".into(), false);
        other_volume_entry.mft_reference = Some(100);
        let mut unaffected_entry = FileEntry::new(volume_c, "keep.txt".into(), r"C:\keep.txt".into(), false);
        unaffected_entry.mft_reference = Some(200);
        let null_ref_entry = FileEntry::new(volume_c, "noref.txt".into(), r"C:\noref.txt".into(), false);

        database
            .insert_files_batch(&[old_entry, other_volume_entry, unaffected_entry, null_ref_entry])
            .unwrap();

        let mut renamed_entry = FileEntry::new(volume_c, "new.txt".into(), r"C:\new.txt".into(), false);
        renamed_entry.mft_reference = Some(100);
        let new_null_ref = FileEntry::new(volume_c, "other_noref.txt".into(), r"C:\other_noref.txt".into(), false);
        database
            .insert_files_batch(&[renamed_entry.clone(), new_null_ref.clone()])
            .unwrap();

        let removed = database
            .delete_stale_mft_paths(volume_c, &[renamed_entry, new_null_ref])
            .unwrap();

        assert_eq!(removed, 1);
        assert!(database.get_file_by_path(r"C:\old.txt").unwrap().is_none());
        assert!(database.get_file_by_path(r"C:\new.txt").unwrap().is_some());
        assert!(database.get_file_by_path(r"D:\same_ref.txt").unwrap().is_some());
        assert!(database.get_file_by_path(r"C:\keep.txt").unwrap().is_some());
        assert!(database.get_file_by_path(r"C:\noref.txt").unwrap().is_some());
    }

    #[test]
    fn keeps_every_scanned_name_of_a_hard_linked_file() {
        for indexes_dropped in [false, true] {
            let mut database = Database::open_in_memory().unwrap();
            let volume_id = database
                .upsert_volume(&IndexedVolume::new("NTFS-C".into(), "C:".into(), VolumeType::Ntfs))
                .unwrap();
            let entry = |name: &str| {
                let mut entry = FileEntry::new(volume_id, name.to_string(), format!(r"C:\{name}"), false);
                entry.mft_reference = Some(100);
                entry
            };
            let scanned = [entry("first.txt"), entry("second.txt")];
            database.insert_files_batch(&scanned).unwrap();
            database.insert_files_batch(&[entry("stale.txt")]).unwrap();
            if indexes_dropped {
                database.drop_secondary_file_indexes().unwrap();
            }

            let removed = database.delete_stale_mft_paths(volume_id, &scanned).unwrap();

            let paths: Vec<String> = database
                .get_all_files()
                .unwrap()
                .into_iter()
                .map(|file| file.full_path)
                .collect();
            assert_eq!(
                paths,
                [r"C:\first.txt", r"C:\second.txt"],
                "indexes dropped: {indexes_dropped}"
            );
            assert_eq!(removed, 1, "indexes dropped: {indexes_dropped}");
        }
    }
}

#[cfg(test)]
mod test_database_mutation_gaps {
    use super::*;

    #[test]
    fn ntfs_volume_check_case_insensitive_lookup_and_mft_helpers_work() {
        let database = Database::open_in_memory().unwrap();
        let ntfs_vol = database
            .upsert_volume(&IndexedVolume::new(
                "ntfs".to_string(),
                r"C:".to_string(),
                VolumeType::Ntfs,
            ))
            .unwrap();
        let local_vol = database
            .upsert_volume(&IndexedVolume::new(
                "local".to_string(),
                "/data".to_string(),
                VolumeType::Local,
            ))
            .unwrap();

        assert!(database.is_on_ntfs_volume(r"C:\Media\clip.mp4").unwrap());
        assert!(!database.is_on_ntfs_volume("/data/clip.mp4").unwrap());
        assert!(!database.is_on_ntfs_volume("/unindexed/clip.mp4").unwrap());

        let mut file_one = FileEntry::new(ntfs_vol, "Alpha.txt".into(), r"C:\Dir\Alpha.txt".into(), false);
        file_one.mft_reference = Some(42);
        let mut file_two = FileEntry::new(ntfs_vol, "Beta.txt".into(), r"C:\Dir\Beta.txt".into(), false);
        file_two.mft_reference = Some(43);
        database.insert_file(&file_one).unwrap();
        database.insert_file(&file_two).unwrap();

        assert_eq!(
            database.get_path_by_mft_reference(ntfs_vol, 42).unwrap().as_deref(),
            Some(r"C:\Dir\Alpha.txt")
        );
        assert_eq!(database.get_path_by_mft_reference(ntfs_vol, 999).unwrap(), None);

        database
            .insert_file(&FileEntry::new(
                local_vol,
                "Single.txt".into(),
                "/data/Single.txt".into(),
                false,
            ))
            .unwrap();
        let matched = database
            .get_file_by_path_ignoring_case("/data/single.txt")
            .unwrap()
            .expect("unique case-insensitive match");
        assert_eq!(matched.full_path, "/data/Single.txt");

        // Two rows differing only by case make case-insensitive lookup ambiguous -> None.
        database
            .insert_file(&FileEntry::new(
                local_vol,
                "dup.txt".into(),
                "/data/dup.txt".into(),
                false,
            ))
            .unwrap();
        database
            .insert_file(&FileEntry::new(
                local_vol,
                "DUP.txt".into(),
                "/data/DUP.txt".into(),
                false,
            ))
            .unwrap();
        assert!(
            database
                .get_file_by_path_ignoring_case("/data/Dup.txt")
                .unwrap()
                .is_none()
        );

        // Refresh MFT references for both rows under C:\Dir.
        let refreshed = database
            .refresh_mft_references_under_path(r"C:\Dir", |path| {
                if path.ends_with("Alpha.txt") {
                    Some(101)
                } else {
                    Some(102)
                }
            })
            .unwrap();
        assert_eq!(refreshed, 2);
        assert_eq!(
            database
                .get_file_by_path(r"C:\Dir\Alpha.txt")
                .unwrap()
                .unwrap()
                .mft_reference,
            Some(101)
        );
        assert_eq!(
            database
                .get_file_by_path(r"C:\Dir\Beta.txt")
                .unwrap()
                .unwrap()
                .mft_reference,
            Some(102)
        );

        assert!(is_unix_path_key("/data/file.txt"));
        assert!(!is_unix_path_key("relative/file.txt"));
        assert!(!is_unix_path_key(r"C:\data\file.txt"));
    }

    #[test]
    fn reconcile_simultaneous_file_moves_counts_multiple_moves_and_removals() {
        let database = Database::open_in_memory().unwrap();
        let vol = database
            .upsert_volume(&IndexedVolume::new(
                "local".to_string(),
                "/data".to_string(),
                VolumeType::Local,
            ))
            .unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            database
                .insert_file(&FileEntry::new(vol, name.to_string(), format!("/data/{name}"), false))
                .unwrap();
        }

        let moves = [
            SimultaneousFileMove {
                old_path: "/data/a.txt".to_string(),
                new_path: Some("/data/b.txt".to_string()),
                new_name: "b.txt".to_string(),
                mft_reference: None,
            },
            SimultaneousFileMove {
                old_path: "/data/b.txt".to_string(),
                new_path: Some("/data/a.txt".to_string()),
                new_name: "a.txt".to_string(),
                mft_reference: None,
            },
            SimultaneousFileMove {
                old_path: "/data/c.txt".to_string(),
                new_path: None,
                new_name: String::new(),
                mft_reference: None,
            },
            SimultaneousFileMove {
                old_path: "/data/d.txt".to_string(),
                new_path: None,
                new_name: String::new(),
                mft_reference: None,
            },
        ];
        let outcome = database.reconcile_simultaneous_file_moves(&moves).unwrap();
        assert_eq!(outcome.moved, 2);
        assert_eq!(outcome.removed, 2);
    }
}

#[cfg(test)]
mod test_batch_mft_consistency {
    use super::*;

    fn make_entry(volume_id: i64, full_path: &str, mft_reference: Option<u64>, size: u64) -> FileEntry {
        let name = full_path.rsplit(['/', '\\']).next().unwrap_or(full_path).to_string();
        FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name,
            full_path: full_path.to_string(),
            is_directory: false,
            size,
            created_time: None,
            modified_time: None,
            mft_reference,
        }
    }

    fn mft_paths(database: &Database, volume_id: i64, mft_reference: u64) -> Vec<String> {
        let read_txn = database.database.begin_read().expect("begin read");
        let table = read_txn
            .open_multimap_table(FILES_BY_MFT_TABLE)
            .expect("open FILES_BY_MFT_TABLE");
        let mut paths = Vec::new();
        for value in table.get((volume_id, mft_reference)).expect("lookup mft") {
            paths.push(value.expect("read mft path").value().to_owned());
        }
        paths.sort();
        paths
    }

    #[test]
    fn repeated_paths_in_batch_keep_last_write_wins_and_preserve_hard_links() {
        let mut database = Database::open_in_memory().unwrap();
        let volume_one = database
            .upsert_volume(&IndexedVolume::new(
                "SER-1".to_string(),
                "C:\\".to_string(),
                VolumeType::Local,
            ))
            .unwrap();
        let volume_two = database
            .upsert_volume(&IndexedVolume::new(
                "SER-2".to_string(),
                "D:\\".to_string(),
                VolumeType::Local,
            ))
            .unwrap();

        let batch = vec![
            // Same path updated from mft 10 -> mft 20 inside one batch.
            make_entry(volume_one, "C:\\data\\changed.txt", Some(10), 100),
            make_entry(volume_one, "C:\\data\\changed.txt", Some(20), 200),
            // Same path cleared from mft 30 -> None inside one batch.
            make_entry(volume_one, "C:\\data\\cleared.txt", Some(30), 300),
            make_entry(volume_one, "C:\\data\\cleared.txt", None, 400),
            // Same path moved across volumes with same mft 40.
            make_entry(volume_one, "C:\\data\\moved.txt", Some(40), 500),
            make_entry(volume_two, "C:\\data\\moved.txt", Some(40), 600),
            // Hard-linked pair sharing mft 99 on volume_one (plus one repeated entry).
            make_entry(volume_one, "C:\\data\\link_a.txt", Some(88), 10),
            make_entry(volume_one, "C:\\data\\link_a.txt", Some(99), 20),
            make_entry(volume_one, "C:\\data\\link_b.txt", Some(99), 20),
        ];

        database.insert_files_batch(&batch).unwrap();

        // Superseded MFT references must not remain in FILES_BY_MFT_TABLE.
        assert_eq!(mft_paths(&database, volume_one, 10), Vec::<String>::new());
        assert_eq!(mft_paths(&database, volume_one, 30), Vec::<String>::new());
        assert_eq!(mft_paths(&database, volume_one, 40), Vec::<String>::new());
        assert_eq!(mft_paths(&database, volume_one, 88), Vec::<String>::new());

        // Final MFT references match the primary rows.
        assert_eq!(mft_paths(&database, volume_one, 20), vec!["C:\\data\\changed.txt"]);
        assert_eq!(
            database
                .get_file_by_path("C:\\data\\changed.txt")
                .unwrap()
                .unwrap()
                .size,
            200
        );

        let cleared = database.get_file_by_path("C:\\data\\cleared.txt").unwrap().unwrap();
        assert_eq!(cleared.mft_reference, None);
        assert_eq!(cleared.size, 400);

        assert_eq!(mft_paths(&database, volume_two, 40), vec!["C:\\data\\moved.txt"]);
        assert_eq!(
            database.get_file_by_path("C:\\data\\moved.txt").unwrap().unwrap().size,
            600
        );

        // Deleting a superseded MFT reference must NOT delete the updated primary row.
        assert_eq!(database.delete_files_by_mft_references(volume_one, &[10]).unwrap(), 0);
        assert!(database.get_file_by_path("C:\\data\\changed.txt").unwrap().is_some());

        // Both hard links stay mapped to (volume_one, 99).
        assert_eq!(
            mft_paths(&database, volume_one, 99),
            vec!["C:\\data\\link_a.txt", "C:\\data\\link_b.txt"]
        );
    }
}

#[cfg(test)]
mod test_durable_index_revision {
    use tempfile::TempDir;

    use super::*;
    use crate::memory_index::MemoryIndex;

    #[test]
    fn revision_tracks_query_visible_writes_across_handles_rollbacks_partial_commits_and_reopen() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("filefind.redb");

        let writer = Database::open(&db_path).unwrap();
        let reader = Database::open(&db_path).unwrap();
        assert_eq!(writer.index_revision().unwrap(), 0);
        assert_eq!(reader.index_revision().unwrap(), 0);

        let volume_id = writer
            .upsert_volume(&IndexedVolume::new("REV-VOL".into(), "/root".into(), VolumeType::Local))
            .unwrap();
        let after_volume = writer.index_revision().unwrap();
        assert_eq!(after_volume, 1);
        assert_eq!(reader.index_revision().unwrap(), after_volume);

        writer
            .insert_file(&FileEntry::new(
                volume_id,
                "one.txt".into(),
                "/root/one.txt".into(),
                false,
            ))
            .unwrap();
        let after_insert = writer.index_revision().unwrap();
        assert!(after_insert > after_volume);
        assert_eq!(reader.index_revision().unwrap(), after_insert);

        // Same-count rename advances revision even though total file count stays unchanged.
        assert!(
            writer
                .update_file_path("/root/one.txt", "/root/two.txt", "two.txt")
                .unwrap()
        );
        let after_rename = writer.index_revision().unwrap();
        assert!(after_rename > after_insert);
        assert_eq!(reader.index_revision().unwrap(), after_rename);

        // Rolled-back write session must NOT advance revision.
        {
            let session = writer.begin_write_session().unwrap();
            assert!(session.delete_file_by_path("/root/two.txt").unwrap());
            drop(session);
        }
        assert_eq!(writer.index_revision().unwrap(), after_rename);
        assert!(reader.get_file_by_path("/root/two.txt").unwrap().is_some());

        // Enqueue-only transaction must NOT advance revision.
        let batch = StoredPendingBatch {
            changes: vec![],
            simultaneous: false,
            created_time: 0,
        };
        writer.enqueue_pending_batch(batch).unwrap();
        assert_eq!(writer.index_revision().unwrap(), after_rename);

        // Partial commit via insert_files_until_error advances revision for the committed prefix.
        let partial_entries = vec![
            FileEntry::new(volume_id, "ok.txt".into(), "/root/ok.txt".into(), false),
            FileEntry::new(999_999, "bad.txt".into(), "/root/bad.txt".into(), false),
        ];
        let partial_err = writer.insert_files_until_error(&partial_entries).unwrap_err();
        assert_eq!(partial_err.failed_path.as_deref(), Some("/root/bad.txt"));
        let after_partial = writer.index_revision().unwrap();
        assert!(after_partial > after_rename);
        assert!(reader.get_file_by_path("/root/ok.txt").unwrap().is_some());

        // MemoryIndex loads the exact committed revision alongside volumes and rows in one read transaction.
        let memory = MemoryIndex::load_from_database(&reader).unwrap();
        assert_eq!(memory.durable_revision(), after_partial);
        assert_eq!(memory.len(), 2);

        // Reopen preserves durable revision.
        drop(writer);
        drop(reader);
        let reopened = Database::open(&db_path).unwrap();
        assert_eq!(reopened.index_revision().unwrap(), after_partial);
    }

    #[test]
    fn zero_row_deletes_do_not_advance_revision_and_database_identity_is_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let db_one_path = dir.path().join("one.redb");
        let db_two_path = dir.path().join("two.redb");
        let db_one = Database::open(&db_one_path).unwrap();
        let db_two = Database::open(&db_two_path).unwrap();

        let id_one = database_identity(&db_one_path);
        let id_two = database_identity(&db_two_path);
        assert_ne!(id_one, "");
        assert_ne!(id_one, id_two);
        assert_eq!(id_one, database_identity(&db_one_path));

        let volume = IndexedVolume::new("VOL-ZERO".into(), "/zero".into(), VolumeType::Local);
        let volume_id = db_one.upsert_volume(&volume).unwrap();
        let baseline_rev = db_one.index_revision().unwrap();

        assert_eq!(db_one.delete_files_for_volume(volume_id).unwrap(), 0);
        assert_eq!(db_one.index_revision().unwrap(), baseline_rev);

        assert_eq!(db_one.delete_files_by_mft_references(volume_id, &[999]).unwrap(), 0);
        assert_eq!(db_one.index_revision().unwrap(), baseline_rev);

        let mut keep_entry = FileEntry::new(volume_id, "keep.txt".into(), "/zero/keep.txt".into(), false);
        keep_entry.mft_reference = Some(999);
        assert_eq!(db_one.delete_stale_mft_paths(volume_id, &[keep_entry]).unwrap(), 0);
        assert_eq!(db_one.index_revision().unwrap(), baseline_rev);

        // First entry fails immediately (0 rows committed) -> revision must stay unchanged.
        let bad_only = vec![FileEntry::new(999_999, "bad.txt".into(), "/bad.txt".into(), false)];
        assert!(db_one.insert_files_until_error(&bad_only).is_err());
        assert_eq!(db_one.index_revision().unwrap(), baseline_rev);

        drop(db_two);
    }
}

#[cfg(test)]
mod test_volumes_at_one_mount_point {
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::memory_index::MemoryIndex;

    /// The bookmark and the scan time of a volume.
    #[derive(Debug, PartialEq, Eq)]
    struct Bookmark {
        usn: Option<i64>,
        scan_time: Option<SystemTime>,
    }

    fn ntfs_volume(serial: &str, mount_point: &str, last_usn: i64) -> IndexedVolume {
        let mut volume = IndexedVolume::new(serial.into(), mount_point.into(), VolumeType::Ntfs);
        volume.last_usn = Some(last_usn);
        volume.last_scan_time = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000));
        volume
    }

    fn bookmark(volumes: &[IndexedVolume], volume_id: i64) -> Bookmark {
        let volume = volumes.iter().find(|volume| volume.id == Some(volume_id)).unwrap();
        Bookmark {
            usn: volume.last_usn,
            scan_time: volume.last_scan_time,
        }
    }

    #[test]
    fn each_volume_has_its_own_bookmark() {
        let database = Database::open_in_memory().unwrap();
        let first = database.upsert_volume(&ntfs_volume("FIRST", "E:", 100)).unwrap();
        let second = database.upsert_volume(&ntfs_volume("SECOND", "E:\\", 200)).unwrap();

        assert_eq!(database.get_volume_usn(first).unwrap(), Some(100));
        assert_eq!(database.get_volume_usn(second).unwrap(), Some(200));
        assert_eq!(database.get_volume_usn(99).unwrap(), None);
    }

    #[test]
    fn bookmark_update_changes_only_its_volume() {
        for updates_first in [true, false] {
            let database = Database::open_in_memory().unwrap();
            let first = database.upsert_volume(&ntfs_volume("FIRST", "E:", 100)).unwrap();
            let second = database.upsert_volume(&ntfs_volume("SECOND", "E:\\", 200)).unwrap();
            let (updated, other) = if updates_first {
                (first, second)
            } else {
                (second, first)
            };
            let other_before = bookmark(&database.get_all_volumes().unwrap(), other);

            database.update_volume_usn(updated, 300).unwrap();

            let volumes = database.get_all_volumes().unwrap();
            assert_eq!(bookmark(&volumes, updated).usn, Some(300));
            assert_ne!(bookmark(&volumes, updated).scan_time, other_before.scan_time);
            assert_eq!(bookmark(&volumes, other), other_before);
        }
    }

    #[test]
    fn batched_bookmark_update_changes_only_its_volume() {
        let database = Database::open_in_memory().unwrap();
        let first = database.upsert_volume(&ntfs_volume("FIRST", "E:", 100)).unwrap();
        let second = database.upsert_volume(&ntfs_volume("SECOND", "E:\\", 200)).unwrap();
        let mut memory = MemoryIndex::load_from_database(&database).unwrap();
        let first_before = bookmark(&database.get_all_volumes().unwrap(), first);

        let mut batch = database.begin_write_batch().unwrap();
        assert!(batch.update_volume_usn(second, 300).unwrap());
        assert!(!batch.update_volume_usn(99, 300).unwrap());
        batch.commit().unwrap().apply_to(&mut memory);

        for volumes in [database.get_all_volumes().unwrap(), memory.get_all_volumes()] {
            assert_eq!(bookmark(&volumes, second).usn, Some(300));
            assert_eq!(bookmark(&volumes, first), first_before);
        }
    }
}

#[cfg(test)]
mod test_retired_volumes {
    use super::*;

    const DRIVE: &str = "E:";

    fn add_volume(database: &Database, serial: &str, mount_point: &str, volume_type: VolumeType) -> i64 {
        database
            .upsert_volume(&IndexedVolume::new(serial.into(), mount_point.into(), volume_type))
            .unwrap()
    }

    fn add_walk_volume(database: &Database, mount_point: &str) -> i64 {
        let volume = IndexedVolume::new_walked(mount_point, VolumeType::Local);
        database.upsert_volume(&volume).unwrap()
    }

    fn add_file(database: &Database, volume_id: i64, path: &str) {
        let name = path.rsplit('\\').next().unwrap();
        database
            .insert_file(&FileEntry::new(volume_id, name.into(), path.into(), false))
            .unwrap();
    }

    /// The online state of every volume by its serial number.
    fn online_states(database: &Database) -> Vec<(String, bool)> {
        let mut states: Vec<_> = database
            .get_all_volumes()
            .unwrap()
            .into_iter()
            .map(|volume| (volume.serial_number, volume.is_online))
            .collect();
        states.sort();
        states
    }

    fn paths(database: &Database) -> Vec<String> {
        database
            .get_all_files()
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect()
    }

    fn state(serial: &str, is_online: bool) -> (String, bool) {
        (serial.to_string(), is_online)
    }

    #[test]
    fn new_serial_marks_the_previous_volume_offline_and_keeps_its_entries() {
        let database = Database::open_in_memory().unwrap();
        let old = add_volume(&database, "OLD", "E:\\", VolumeType::Ntfs);
        add_file(&database, old, "E:\\old.txt");
        let revision = database.index_revision().unwrap();

        add_volume(&database, "NEW", DRIVE, VolumeType::Ntfs);

        assert_eq!(online_states(&database), [state("NEW", true), state("OLD", false)]);
        assert_eq!(paths(&database), ["E:\\old.txt"]);
        assert_eq!(database.index_revision().unwrap(), revision + 1);

        add_volume(&database, "OLD", DRIVE, VolumeType::Ntfs);
        assert_eq!(
            online_states(&database),
            [state("NEW", false), state("OLD", true)],
            "the disk that comes back takes the letter again"
        );
    }

    #[test]
    fn offline_volume_takes_no_mount_point() {
        let database = Database::open_in_memory().unwrap();
        add_volume(&database, "MOUNTED", DRIVE, VolumeType::Ntfs);
        let mut offline = IndexedVolume::new("AWAY".into(), DRIVE.into(), VolumeType::Ntfs);
        offline.is_online = false;

        database.upsert_volume(&offline).unwrap();

        assert_eq!(online_states(&database), [state("AWAY", false), state("MOUNTED", true)]);
    }

    #[test]
    fn real_serial_replaces_the_walk_volumes_of_its_drive() {
        let database = Database::open_in_memory().unwrap();
        for (mount_point, path) in [
            ("E:\\", "E:\\root.txt"),
            ("E:\\Data", "E:\\Data\\a.txt"),
            ("D:\\Data", "D:\\Data\\b.txt"),
            ("\\\\nas\\share", "\\\\nas\\share\\c.txt"),
        ] {
            let volume_id = add_walk_volume(&database, mount_point);
            add_file(&database, volume_id, path);
        }
        let revision = database.index_revision().unwrap();

        let drive = add_volume(&database, "REAL", DRIVE, VolumeType::Ntfs);

        assert_eq!(database.index_revision().unwrap(), revision + 1);
        assert_eq!(
            online_states(&database),
            [
                state("REAL", true),
                state("path:D:\\Data", true),
                state("path:\\\\nas\\share", true)
            ]
        );
        assert_eq!(paths(&database), ["D:\\Data\\b.txt", "\\\\nas\\share\\c.txt"]);

        add_file(&database, drive, "E:\\Data\\a.txt");
        let entry = database.get_file_by_path("E:\\Data\\a.txt").unwrap().unwrap();
        assert_eq!(entry.volume_id, drive);
        assert!(database.get_volume_by_serial("path:E:\\Data").unwrap().is_none());
    }

    #[test]
    fn rows_already_written_for_the_drive_survive_the_replacement() {
        let database = Database::open_in_memory().unwrap();
        let drive = add_volume(&database, "REAL", DRIVE, VolumeType::Ntfs);
        let walked = add_walk_volume(&database, "E:\\Data");
        add_file(&database, drive, "E:\\Data\\new.txt");
        add_file(&database, walked, "E:\\Data\\gone.txt");

        // The scan of a database that already holds both volumes upserts the drive again.
        add_volume(&database, "REAL", DRIVE, VolumeType::Ntfs);

        assert_eq!(online_states(&database), [state("REAL", true)]);
        assert_eq!(paths(&database), ["E:\\Data\\new.txt"]);
    }

    #[test]
    fn walking_a_drive_keeps_the_walk_volume_of_a_subdirectory() {
        let database = Database::open_in_memory().unwrap();
        let data = add_walk_volume(&database, "E:\\Data");
        add_file(&database, data, "E:\\Data\\a.txt");

        add_walk_volume(&database, "E:\\");

        assert_eq!(
            online_states(&database),
            [state("path:E:\\", true), state("path:E:\\Data", true)]
        );
        assert_eq!(paths(&database), ["E:\\Data\\a.txt"]);
    }

    #[test]
    fn disk_at_the_letter_of_a_mapped_share_keeps_the_entries_of_the_share() {
        let database = Database::open_in_memory().unwrap();
        let share = database
            .upsert_volume(&IndexedVolume::new_walked("E:\\", VolumeType::Network))
            .unwrap();
        add_file(&database, share, "E:\\a.txt");

        add_volume(&database, "REAL", DRIVE, VolumeType::Ntfs);

        assert_eq!(
            online_states(&database),
            [state("REAL", true), state("path:E:\\", false)]
        );
        assert_eq!(paths(&database), ["E:\\a.txt"]);
    }

    #[test]
    fn directories_of_a_retired_volume_are_not_listed_by_reference() {
        let database = Database::open_in_memory().unwrap();
        for (serial, name, reference) in [("OLD", "Old", 40), ("NEW", "New", 41)] {
            let volume_id = add_volume(&database, serial, DRIVE, VolumeType::Ntfs);
            let mut entry = FileEntry::new(volume_id, name.into(), format!("E:\\{name}"), true);
            entry.mft_reference = Some(reference);
            database.insert_file(&entry).unwrap();
        }

        let directories = database.get_directory_mft_paths().unwrap();

        assert_eq!(
            directories,
            [DirectoryMftEntry {
                mount_point: DRIVE.to_string(),
                mft_reference: 41,
                full_path: "E:\\New".to_string(),
            }]
        );
    }
}

#[cfg(test)]
mod test_linked_volume {
    use super::*;

    #[test]
    fn volume_of_the_drive_keeps_a_linked_volume_and_its_entries() {
        let database = Database::open_in_memory().unwrap();
        let linked = database.upsert_volume(&IndexedVolume::new_linked("E:\\Link")).unwrap();
        let path = "E:\\Link\\movie.mkv".to_string();
        database
            .insert_file(&FileEntry::new(linked, "movie.mkv".into(), path.clone(), false))
            .unwrap();

        database
            .upsert_volume(&IndexedVolume::new("REAL".into(), "E:".into(), VolumeType::Ntfs))
            .unwrap();

        let kept = database.get_volume_by_serial("link:E:\\Link").unwrap().unwrap();
        assert!(kept.is_online);
        assert_eq!(database.get_file_by_path(&path).unwrap().unwrap().volume_id, linked);
    }
}

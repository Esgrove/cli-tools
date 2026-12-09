//! `SQLite` database operations for filefind.
//!
//! Handles storing and querying the file index.

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result};
use regex::Regex;
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OptionalExtension};
use tracing::{debug, trace};

use crate::types::{FileEntry, IndexedVolume, VolumeType};

mod duplicates;
mod schema;
mod search;
mod write_scope;

pub use schema::{INDEX_SCHEMA_COMPONENT, INDEX_SCHEMA_VERSION};
pub(crate) use write_scope::WriteScope;

/// Batch size for MFT reference delete operations.
const MFT_DELETE_BATCH_SIZE: usize = 500;

/// Database wrapper for file index operations.
pub struct Database {
    connection: Connection,
}

/// Statistics about the database contents.
#[derive(Debug, Default, Clone)]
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
#[derive(Debug, Default, Clone)]
pub struct VolumeStats {
    /// Total number of indexed files on this volume.
    pub file_count: u64,
    /// Total number of indexed directories on this volume.
    pub directory_count: u64,
    /// Total size of all indexed files on this volume in bytes.
    pub total_size: u64,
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

impl Database {
    /// Open or create a database at the specified path.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or initialized.
    pub fn open(path: &Path) -> Result<Self> {
        // Ensure parent directory exists
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create database directory: {}", parent.display()))?;
        }

        let connection =
            Connection::open(path).with_context(|| format!("Failed to open database: {}", path.display()))?;

        let mut database = Self { connection };
        database.initialize()?;

        Ok(database)
    }

    /// Open an in-memory database (useful for testing).
    ///
    /// # Errors
    /// Returns an error if the database cannot be created.
    pub fn open_in_memory() -> Result<Self> {
        let connection = Connection::open_in_memory().context("Failed to open in-memory database")?;

        let mut database = Self { connection };
        database.initialize()?;

        Ok(database)
    }

    /// Add or update a volume in the database.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn upsert_volume(&self, volume: &IndexedVolume) -> Result<i64> {
        let volume_type_str = volume.volume_type.as_str();

        self.connection
            .execute(
                r"
                INSERT INTO volumes (serial_number, label, mount_point, volume_type, last_scan_time, last_usn, is_online)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                ON CONFLICT(serial_number) DO UPDATE SET
                    label = excluded.label,
                    mount_point = excluded.mount_point,
                    volume_type = excluded.volume_type,
                    last_scan_time = excluded.last_scan_time,
                    last_usn = COALESCE(excluded.last_usn, volumes.last_usn),
                    is_online = excluded.is_online
                ",
                rusqlite::params![
                    volume.serial_number,
                    volume.label,
                    volume.mount_point,
                    volume_type_str,
                    volume.last_scan_time.map(system_time_to_unix),
                    volume.last_usn,
                    volume.is_online,
                ],
            )
            .context("Failed to upsert volume")?;

        // last_insert_rowid() returns 0 when ON CONFLICT triggers an UPDATE,
        // so we need to query for the actual ID by serial number
        let volume_id: i64 = self
            .connection
            .query_row(
                "SELECT id FROM volumes WHERE serial_number = ?1",
                rusqlite::params![volume.serial_number],
                |row| row.get(0),
            )
            .context("Failed to get volume ID after upsert")?;

        Ok(volume_id)
    }

    /// Get a volume by its serial number.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_volume_by_serial(&self, serial_number: &str) -> Result<Option<IndexedVolume>> {
        let mut statement = self.connection.prepare(
            r"
            SELECT id, serial_number, label, mount_point, volume_type, last_scan_time, last_usn, is_online
            FROM volumes
            WHERE serial_number = ?1
            ",
        )?;

        let volume = statement
            .query_row(rusqlite::params![serial_number], |row| {
                Ok(IndexedVolume {
                    id: Some(row.get(0)?),
                    serial_number: row.get(1)?,
                    label: row.get(2)?,
                    mount_point: row.get(3)?,
                    volume_type: VolumeType::parse(row.get::<_, String>(4)?.as_str()),
                    last_scan_time: row.get::<_, Option<i64>>(5)?.and_then(unix_to_system_time),
                    last_usn: row.get(6)?,
                    is_online: row.get(7)?,
                })
            })
            .optional()
            .context("Failed to query volume")?;

        Ok(volume)
    }

    /// Get all indexed volumes.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_all_volumes(&self) -> Result<Vec<IndexedVolume>> {
        let mut statement = self.connection.prepare(
            r"
            SELECT id, serial_number, label, mount_point, volume_type, last_scan_time, last_usn, is_online
            FROM volumes
            ",
        )?;

        let volumes = statement
            .query_map([], |row| {
                Ok(IndexedVolume {
                    id: Some(row.get(0)?),
                    serial_number: row.get(1)?,
                    label: row.get(2)?,
                    mount_point: row.get(3)?,
                    volume_type: VolumeType::parse(row.get::<_, String>(4)?.as_str()),
                    last_scan_time: row.get::<_, Option<i64>>(5)?.and_then(unix_to_system_time),
                    last_usn: row.get(6)?,
                    is_online: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to query volumes")?;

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

    /// Return whether the most specific indexed volume containing `path` is an NTFS volume,
    /// whose entries store their MFT references.
    ///
    /// # Errors
    /// Returns an error if the volume query fails.
    pub fn is_on_ntfs_volume(&self, path: &str) -> Result<bool> {
        let volumes = self.get_all_volumes()?;
        let Some(volume_id) = crate::scope::find_volume_id_for_path(path, &volumes) else {
            return Ok(false);
        };
        Ok(volumes
            .iter()
            .any(|volume| volume.id == Some(volume_id) && volume.volume_type == VolumeType::Ntfs))
    }

    /// Find the most specific indexed volume mount containing a path.
    ///
    /// # Errors
    /// Returns an error if the volume query fails.
    pub fn get_volume_for_path(&self, path: &str) -> Result<Option<crate::scope::VolumeMount>> {
        let volumes: Vec<crate::scope::VolumeMount> = self
            .get_all_volumes()?
            .into_iter()
            .filter_map(|volume| {
                volume.id.map(|volume_id| crate::scope::VolumeMount {
                    volume_id,
                    mount_point: volume.mount_point,
                })
            })
            .collect();
        Ok(crate::scope::find_most_specific_volume(path, &volumes).cloned())
    }

    /// Insert a file entry into the database.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn insert_file(&self, file: &FileEntry) -> Result<i64> {
        self.connection
            .prepare_cached(
                r"
                INSERT INTO files (volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                ON CONFLICT(full_path) DO UPDATE SET
                    volume_id = excluded.volume_id,
                    parent_id = excluded.parent_id,
                    name = excluded.name,
                    is_directory = excluded.is_directory,
                    size = excluded.size,
                    created_time = excluded.created_time,
                    modified_time = excluded.modified_time,
                    mft_reference = excluded.mft_reference
                ",
            )
            .and_then(|mut statement| {
                statement.execute(rusqlite::params![
                    file.volume_id,
                    file.parent_id,
                    file.name,
                    file.full_path,
                    file.is_directory,
                    i64::try_from(file.size).unwrap_or(i64::MAX),
                    file.created_time.map(system_time_to_unix),
                    file.modified_time.map(system_time_to_unix),
                    file.mft_reference.map(|reference| i64::try_from(reference).unwrap_or(i64::MAX)),
                ])
            })
            .context("Failed to insert file")?;

        Ok(self.connection.last_insert_rowid())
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
        let transaction = self
            .connection
            .unchecked_transaction()
            .map_err(|error| BatchInsertError {
                failed_path: None,
                error: anyhow::Error::new(error).context("Failed to begin the insert transaction"),
            })?;

        for file in files {
            if let Err(error) = self.insert_file(file) {
                if let Err(commit_error) = transaction.commit() {
                    debug!(
                        "Failed to commit the entries inserted before {}: {commit_error}",
                        file.full_path
                    );
                }
                return Err(BatchInsertError {
                    failed_path: Some(file.full_path.clone()),
                    error,
                });
            }
        }

        transaction.commit().map_err(|error| BatchInsertError {
            failed_path: None,
            error: anyhow::Error::new(error).context("Failed to commit the inserted files"),
        })?;
        Ok(files.len())
    }

    /// Insert multiple file entries in a single transaction.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn insert_files_batch(&mut self, files: &[FileEntry]) -> Result<usize> {
        let transaction = self.connection.transaction()?;
        {
            let mut statement = transaction.prepare(
                r"
                INSERT INTO files (volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                ON CONFLICT(full_path) DO UPDATE SET
                    volume_id = excluded.volume_id,
                    parent_id = excluded.parent_id,
                    name = excluded.name,
                    is_directory = excluded.is_directory,
                    size = excluded.size,
                    created_time = excluded.created_time,
                    modified_time = excluded.modified_time,
                    mft_reference = excluded.mft_reference
                ",
            )?;

            for file in files {
                statement.execute(rusqlite::params![
                    file.volume_id,
                    file.parent_id,
                    file.name,
                    file.full_path,
                    file.is_directory,
                    i64::try_from(file.size).unwrap_or(i64::MAX),
                    file.created_time.map(system_time_to_unix),
                    file.modified_time.map(system_time_to_unix),
                    file.mft_reference
                        .map(|reference| i64::try_from(reference).unwrap_or(i64::MAX)),
                ])?;
            }
        }

        transaction.commit()?;
        debug!("Inserted {} files to database", files.len());
        Ok(files.len())
    }

    /// Get the indexed entry stored at exactly `path`.
    ///
    /// # Errors
    /// Returns an error if the database query fails.
    pub fn get_file_by_path(&self, path: &str) -> Result<Option<FileEntry>> {
        self.connection
            .prepare_cached(
                r"
                SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
                FROM files
                WHERE full_path = ?1
                ",
            )
            .and_then(|mut statement| statement.query_row(rusqlite::params![path], row_to_file_entry))
            .optional()
            .context("Failed to look up file by path")
    }

    /// Get the one entry whose path matches `path` when ASCII letter case is ignored.
    ///
    /// Windows paths are case-insensitive, so a tool can report a path spelled differently from the index.
    /// The lookup goes through the case-insensitive name index,
    /// and returns nothing when several entries differ only by case.
    ///
    /// # Errors
    /// Returns an error if the database query fails.
    pub fn get_file_by_path_ignoring_case(&self, path: &str) -> Result<Option<FileEntry>> {
        let Some(name) = Path::new(path).file_name().and_then(|name| name.to_str()) else {
            return Ok(None);
        };
        let mut statement = self.connection.prepare_cached(
            r"
            SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
            FROM files
            WHERE name = ?1 COLLATE NOCASE AND full_path = ?2 COLLATE NOCASE
            LIMIT 2
            ",
        )?;
        let mut entries = statement
            .query_map(rusqlite::params![name, path], row_to_file_entry)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to look up file by path ignoring case")?;
        Ok(if entries.len() == 1 { entries.pop() } else { None })
    }

    /// Delete a file entry by its path.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn delete_file_by_path(&self, path: &str) -> Result<bool> {
        let rows_affected = self
            .connection
            .prepare_cached("DELETE FROM files WHERE full_path = ?1")
            .and_then(|mut statement| statement.execute(rusqlite::params![path]))
            .context("Failed to delete file")?;

        Ok(rows_affected > 0)
    }

    /// Delete all files for a specific volume.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn delete_files_for_volume(&self, volume_id: i64) -> Result<usize> {
        let rows_affected = self
            .connection
            .execute("DELETE FROM files WHERE volume_id = ?1", rusqlite::params![volume_id])
            .context("Failed to delete files for volume")?;

        debug!("Deleted {} files for volume {}", rows_affected, volume_id);
        Ok(rows_affected)
    }

    /// Drop the secondary indexes of the files table before rewriting whole volumes.
    ///
    /// Searches by name stay correct but slow until [`Self::create_secondary_file_indexes`] runs.
    /// The unique path index stays, so upserts keep working.
    /// Opening the database recreates missing indexes, so a crash never leaves them dropped for good.
    ///
    /// # Errors
    /// Returns an error if an index cannot be dropped.
    pub fn drop_secondary_file_indexes(&self) -> Result<()> {
        schema::drop_secondary_file_indexes(&self.connection)
    }

    /// Create the secondary indexes of the files table that do not exist.
    ///
    /// # Errors
    /// Returns an error if an index cannot be created.
    pub fn create_secondary_file_indexes(&self) -> Result<()> {
        schema::create_secondary_file_indexes(&self.connection)
    }

    /// Names of the secondary indexes of the files table that do not exist.
    ///
    /// # Errors
    /// Returns an error if the schema cannot be read.
    pub fn missing_secondary_file_indexes(&self) -> Result<Vec<&'static str>> {
        schema::missing_secondary_file_indexes(&self.connection)
    }

    /// Return whether any entry is indexed at `path` or strictly beneath it.
    ///
    /// # Errors
    /// Returns an error if the database query fails.
    pub fn has_entries_under_path(&self, path: &str) -> Result<bool> {
        let exists: bool = if is_unix_path_key(path) {
            self.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE full_path = ?1 \
                 OR substr(full_path, 1, length(?1) + 1) = ?1 || '/')",
                rusqlite::params![path],
                |row| row.get(0),
            )
        } else {
            let backslash_path = windows_backslash_spelling(path);
            self.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE full_path IN (?1, ?2) \
                 OR substr(full_path, 1, length(?1) + 1) IN (?1 || '\\', ?1 || '/') \
                 OR substr(full_path, 1, length(?2) + 1) IN (?2 || '\\', ?2 || '/'))",
                rusqlite::params![path, backslash_path],
                |row| row.get(0),
            )
        }
        .context("Failed to check indexed entries under path")?;
        Ok(exists)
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
        let rows_affected = if is_unix_path_key(path) {
            self.connection.execute(
                "DELETE FROM files WHERE full_path = ?1 \
                 OR substr(full_path, 1, length(?1) + 1) = ?1 || '/'",
                rusqlite::params![path],
            )
        } else {
            let backslash_path = windows_backslash_spelling(path);
            self.connection.execute(
                "DELETE FROM files WHERE full_path IN (?1, ?2) \
                 OR substr(full_path, 1, length(?1) + 1) IN (?1 || '\\', ?1 || '/') \
                 OR substr(full_path, 1, length(?2) + 1) IN (?2 || '\\', ?2 || '/')",
                rusqlite::params![path, backslash_path],
            )
        }
        .context("Failed to delete files under path")?;

        debug!("Deleted {} entries under path {}", rows_affected, path);
        Ok(rows_affected)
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
        let paths: Vec<String> = if is_unix_path_key(path) {
            let mut statement = self.connection.prepare(
                "SELECT full_path FROM files WHERE full_path = ?1 \
                 OR substr(full_path, 1, length(?1) + 1) = ?1 || '/'",
            )?;
            statement
                .query_map(rusqlite::params![path], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        } else {
            let backslash_path = windows_backslash_spelling(path);
            let mut statement = self.connection.prepare(
                "SELECT full_path FROM files WHERE full_path IN (?1, ?2) \
                 OR substr(full_path, 1, length(?1) + 1) IN (?1 || '\\', ?1 || '/') \
                 OR substr(full_path, 1, length(?2) + 1) IN (?2 || '\\', ?2 || '/')",
            )?;
            statement
                .query_map(rusqlite::params![path, backslash_path], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };

        let transaction = WriteScope::begin(&self.connection)?;
        for full_path in &paths {
            let reference = reference_of(full_path).and_then(|reference| i64::try_from(reference).ok());
            transaction.execute(
                "UPDATE files SET mft_reference = ?1 WHERE full_path = ?2",
                rusqlite::params![reference, full_path],
            )?;
        }
        transaction.commit().context("Failed to refresh MFT references")?;
        Ok(paths.len())
    }

    /// Move the indexed directory and its descendants to a new path.
    ///
    /// # Errors
    /// Returns an error if the update conflicts with another indexed path.
    pub fn rebase_files_under_path(&self, old_path: &str, new_path: &str, new_name: &str) -> Result<usize> {
        let transaction = WriteScope::begin(&self.connection)?;
        let updated = if is_unix_path_key(old_path) {
            transaction.execute(
                "UPDATE files SET full_path = ?2 || substr(full_path, length(?1) + 1), \
                 name = CASE WHEN full_path = ?1 THEN ?3 ELSE name END \
                 WHERE full_path = ?1 OR substr(full_path, 1, length(?1) + 1) = ?1 || '/'",
                rusqlite::params![old_path, new_path, new_name],
            )?
        } else {
            transaction.execute(
                "UPDATE files SET full_path = ?2 || substr(full_path, length(?1) + 1), \
                 name = CASE WHEN full_path = ?1 THEN ?3 ELSE name END \
                 WHERE full_path = ?1 OR substr(full_path, 1, length(?1) + 1) = ?1 || '\\' \
                 OR substr(full_path, 1, length(?1) + 1) = ?1 || '/'",
                rusqlite::params![old_path, new_path, new_name],
            )?
        };
        transaction.commit()?;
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
        if old_path == new_path {
            return Ok(0);
        }

        let destination_volume = self.get_volume_id_for_path(new_path)?;
        let transaction = WriteScope::begin(&self.connection)?;

        let source_exists: bool = if is_unix_path_key(old_path) {
            transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE full_path = ?1 \
                 OR substr(full_path, 1, length(?1) + 1) = ?1 || '/')",
                rusqlite::params![old_path],
                |row| row.get(0),
            )?
        } else {
            transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE full_path = ?1 \
                 OR substr(full_path, 1, length(?1) + 1) IN (?1 || '\\', ?1 || '/'))",
                rusqlite::params![old_path],
                |row| row.get(0),
            )?
        };

        if !source_exists {
            return Ok(0);
        }

        let Some(target_volume_id) = destination_volume else {
            anyhow::bail!("Destination volume is not indexed: {new_path}");
        };

        // Clear any stale entries occupying the destination subtree inside the same transaction.
        if is_unix_path_key(new_path) {
            transaction.execute(
                "DELETE FROM files WHERE full_path = ?1 \
                 OR substr(full_path, 1, length(?1) + 1) = ?1 || '/'",
                rusqlite::params![new_path],
            )?;
        } else {
            let backslash_new = windows_backslash_spelling(new_path);
            transaction.execute(
                "DELETE FROM files WHERE full_path IN (?1, ?2) \
                 OR substr(full_path, 1, length(?1) + 1) IN (?1 || '\\', ?1 || '/') \
                 OR substr(full_path, 1, length(?2) + 1) IN (?2 || '\\', ?2 || '/')",
                rusqlite::params![new_path, backslash_new],
            )?;
        }

        let updated = if is_unix_path_key(old_path) {
            transaction.execute(
                "UPDATE files \
                 SET full_path = ?2 || substr(full_path, length(?1) + 1), \
                     name = CASE WHEN full_path = ?1 THEN ?3 ELSE name END, \
                     mft_reference = CASE WHEN volume_id = ?4 THEN mft_reference ELSE NULL END, \
                     volume_id = ?4 \
                 WHERE full_path = ?1 OR substr(full_path, 1, length(?1) + 1) = ?1 || '/'",
                rusqlite::params![old_path, new_path, new_name, target_volume_id],
            )?
        } else {
            transaction.execute(
                "UPDATE files \
                 SET full_path = ?2 || substr(full_path, length(?1) + 1), \
                     name = CASE WHEN full_path = ?1 THEN ?3 ELSE name END, \
                     mft_reference = CASE WHEN volume_id = ?4 THEN mft_reference ELSE NULL END, \
                     volume_id = ?4 \
                 WHERE full_path = ?1 \
                    OR substr(full_path, 1, length(?1) + 1) IN (?1 || '\\', ?1 || '/')",
                rusqlite::params![old_path, new_path, new_name, target_volume_id],
            )?
        };

        transaction.commit()?;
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
        if old_path == new_path {
            return Ok(DirectoryMoveOutcome::default());
        }

        let destination_volume = self.get_volume_for_path(new_path)?;
        let transaction = WriteScope::begin(&self.connection)?;

        let source_rows = query_subtree_rows(&transaction, old_path)?;
        if source_rows.is_empty() {
            return Ok(DirectoryMoveOutcome::default());
        }

        let Some(target_volume) = destination_volume else {
            anyhow::bail!("Destination volume is not indexed: {new_path}");
        };

        delete_subtree_rows(&transaction, new_path)?;
        rebase_subtree_rows(&transaction, old_path, new_path, new_name, target_volume.volume_id)?;

        let mut outcome = DirectoryMoveOutcome::default();
        let mut delete_row = transaction.prepare("DELETE FROM files WHERE id = ?1")?;
        for (row_id, old_full_path, is_directory) in source_rows {
            let suffix = old_full_path.get(old_path.len()..).unwrap_or_default();
            let rebased_path = format!("{new_path}{suffix}");
            if scope.is_subtree_entry_included(&rebased_path, new_path, Some(&target_volume.mount_point)) {
                outcome.moved += 1;
            } else {
                delete_row.execute(rusqlite::params![row_id])?;
                outcome.pruned += 1;
                if is_directory {
                    outcome.pruned_directories.push(rebased_path);
                }
            }
        }
        drop(delete_row);

        transaction.commit()?;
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

        let transaction = WriteScope::begin(&self.connection)?;
        let mut total_deleted = 0usize;

        // Process in batches to avoid SQL statement size limits
        for chunk in mft_references.chunks(MFT_DELETE_BATCH_SIZE) {
            let placeholders: Vec<&str> = chunk.iter().map(|_| "?").collect();
            let query = format!(
                "DELETE FROM files WHERE volume_id = ?1 AND mft_reference IN ({})",
                placeholders.join(", ")
            );

            let mut statement = transaction.prepare(&query)?;

            // Bind volume_id as first parameter
            statement.raw_bind_parameter(1, volume_id)?;

            // Bind all the MFT references
            for (index, mft_ref) in chunk.iter().enumerate() {
                // Convert u64 to i64 for SQLite (same conversion used in insert)
                let mft_ref_i64 = i64::try_from(*mft_ref).unwrap_or(i64::MAX);
                statement.raw_bind_parameter(index + 2, mft_ref_i64)?;
            }

            let rows = statement.raw_execute()?;
            total_deleted += rows;
        }

        transaction.commit()?;

        if total_deleted > 0 {
            debug!(
                "Deleted {} entries by MFT reference for volume {}",
                total_deleted, volume_id
            );
        }

        Ok(total_deleted)
    }

    /// Delete stale rows on `volume_id` whose MFT reference belongs to a different path in `entries`.
    ///
    /// Entries without an MFT reference are skipped.
    /// Returns the number of stale rows removed.
    ///
    /// # Errors
    /// Returns an error if the database transaction fails.
    pub fn delete_stale_mft_paths(&self, volume_id: i64, entries: &[FileEntry]) -> Result<usize> {
        let transaction = WriteScope::begin(&self.connection)?;
        let mut total_deleted = 0usize;
        {
            let mut statement = transaction
                .prepare("DELETE FROM files WHERE volume_id = ?1 AND mft_reference = ?2 AND full_path != ?3")?;
            for entry in entries {
                let Some(reference) = entry.mft_reference else {
                    continue;
                };
                let reference_i64 = i64::try_from(reference).unwrap_or(i64::MAX);
                total_deleted += statement.execute(rusqlite::params![volume_id, reference_i64, entry.full_path])?;
            }
        }
        transaction.commit()?;
        Ok(total_deleted)
    }

    /// Find an indexed path by volume and MFT reference.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn get_path_by_mft_reference(&self, volume_id: i64, reference: u64) -> Result<Option<String>> {
        let reference = i64::try_from(reference).context("MFT reference exceeds SQLite integer range")?;
        self.connection
            .prepare_cached("SELECT full_path FROM files WHERE volume_id = ?1 AND mft_reference = ?2 LIMIT 1")
            .and_then(|mut statement| statement.query_row(rusqlite::params![volume_id, reference], |row| row.get(0)))
            .optional()
            .context("Failed to look up MFT reference")
    }

    /// Get database statistics.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_stats(&self) -> Result<DatabaseStats> {
        let (total_files, total_directories, total_size): (i64, i64, i64) = self.connection.query_row(
            r"
            SELECT
                COUNT(CASE WHEN is_directory = 0 THEN 1 END),
                COUNT(CASE WHEN is_directory = 1 THEN 1 END),
                COALESCE(SUM(CASE WHEN is_directory = 0 THEN size END), 0)
            FROM files
            ",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;

        let volume_count: i64 = self
            .connection
            .query_row("SELECT COUNT(*) FROM volumes", [], |row| row.get(0))?;

        Ok(DatabaseStats {
            total_files: u64::try_from(total_files).unwrap_or(0),
            total_directories: u64::try_from(total_directories).unwrap_or(0),
            volume_count: u64::try_from(volume_count).unwrap_or(0),
            total_size: u64::try_from(total_size).unwrap_or(0),
        })
    }

    /// Get statistics for a specific volume.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_volume_stats(&self, volume_id: i64) -> Result<VolumeStats> {
        let (file_count, directory_count, total_size): (i64, i64, i64) = self.connection.query_row(
            r"
            SELECT
                COUNT(CASE WHEN is_directory = 0 THEN 1 END),
                COUNT(CASE WHEN is_directory = 1 THEN 1 END),
                COALESCE(SUM(CASE WHEN is_directory = 0 THEN size END), 0)
            FROM files
            WHERE volume_id = ?1
            ",
            rusqlite::params![volume_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;

        Ok(VolumeStats {
            file_count: u64::try_from(file_count).unwrap_or(0),
            directory_count: u64::try_from(directory_count).unwrap_or(0),
            total_size: u64::try_from(total_size).unwrap_or(0),
        })
    }

    /// Update the last USN value for a volume.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn update_volume_usn(&self, volume_id: i64, usn: i64) -> Result<()> {
        self.connection
            .execute(
                "UPDATE volumes SET last_usn = ?1, last_scan_time = ?2 WHERE id = ?3",
                rusqlite::params![usn, system_time_to_unix(SystemTime::now()), volume_id],
            )
            .context("Failed to update volume USN")?;

        Ok(())
    }

    /// Update the last USN value for a volume by drive letter.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn update_volume_usn_by_drive(&self, drive_letter: char, usn: i64) -> Result<()> {
        let mount_point = format!("{}:", drive_letter.to_ascii_uppercase());
        let mount_point_with_slash = format!("{mount_point}\\");

        self.connection
            .execute(
                "UPDATE volumes SET last_usn = ?1, last_scan_time = ?2 WHERE mount_point = ?3 OR mount_point = ?4",
                rusqlite::params![
                    usn,
                    system_time_to_unix(SystemTime::now()),
                    mount_point,
                    mount_point_with_slash
                ],
            )
            .context("Failed to update volume USN")?;

        Ok(())
    }

    /// Get the last USN value for a volume by drive letter.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_volume_last_usn(&self, drive_letter: char) -> Result<Option<i64>> {
        let mount_point = format!("{}:", drive_letter.to_ascii_uppercase());

        let mut statement = self.connection.prepare(
            r"
            SELECT last_usn
            FROM volumes
            WHERE mount_point = ?1 OR mount_point = ?2
            ",
        )?;

        let mount_point_with_slash = format!("{mount_point}\\");

        let usn = statement
            .query_row(rusqlite::params![mount_point, mount_point_with_slash], |row| row.get(0))
            .optional()
            .context("Failed to query volume USN")?;

        Ok(usn.flatten())
    }

    /// Mark a volume as online or offline.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn set_volume_online(&self, volume_id: i64, is_online: bool) -> Result<()> {
        self.connection
            .execute(
                "UPDATE volumes SET is_online = ?1 WHERE id = ?2",
                rusqlite::params![is_online, volume_id],
            )
            .context("Failed to update volume online status")?;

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
        let max_id: i64 = self
            .connection
            .query_row("SELECT COALESCE(MAX(id), 0) FROM files", [], |row| row.get(0))
            .context("Failed to get max file ID")?;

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
        let rows_affected = self
            .connection
            .execute(
                r"
                UPDATE files
                SET full_path = ?1, name = ?2, mft_reference = NULL
                WHERE full_path = ?3
                ",
                rusqlite::params![new_path, new_name, old_path],
            )
            .context("Failed to update file path")?;

        Ok(rows_affected > 0)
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
        let indexed_volume = self.get_volume_id_for_path(new_path)?;
        let transaction = WriteScope::begin(&self.connection)?;
        let source_exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM files WHERE full_path = ?1)",
            rusqlite::params![old_path],
            |row| row.get(0),
        )?;
        if !source_exists {
            return Ok(false);
        }

        let destination_volume_id: Option<i64> = transaction
            .query_row(
                "SELECT volume_id FROM files WHERE full_path = ?1",
                rusqlite::params![new_path],
                |row| row.get(0),
            )
            .optional()?;
        let Some(target_volume_id) = destination_volume_id.or(indexed_volume) else {
            anyhow::bail!("Destination volume is not indexed: {new_path}");
        };
        if overwrite || old_path != new_path {
            transaction.execute("DELETE FROM files WHERE full_path = ?1", rusqlite::params![new_path])?;
        }

        let rows_affected = transaction.execute(
            "UPDATE files SET full_path = ?1, name = ?2, mft_reference = ?5, \
             volume_id = ?4 WHERE full_path = ?3",
            rusqlite::params![
                new_path,
                new_name,
                old_path,
                target_volume_id,
                mft_reference.and_then(|reference| i64::try_from(reference).ok()),
            ],
        )?;
        if rows_affected != 1 {
            return Ok(false);
        }
        transaction.commit()?;
        Ok(true)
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
        if moves.is_empty() {
            return Ok(SimultaneousMoveCounts::default());
        }

        let mut seen_sources = std::collections::HashSet::with_capacity(moves.len());
        let mut seen_destinations = std::collections::HashSet::with_capacity(moves.len());
        let mut destination_volumes = Vec::with_capacity(moves.len());

        for item in moves {
            if !seen_sources.insert(item.old_path.as_str()) {
                anyhow::bail!(
                    "Duplicate source path in simultaneous file move batch: {}",
                    item.old_path
                );
            }
            if let Some(ref dest) = item.new_path {
                if !seen_destinations.insert(dest.as_str()) {
                    anyhow::bail!("Duplicate destination path in simultaneous file move batch: {dest}");
                }
                destination_volumes.push(self.get_volume_id_for_path(dest)?);
            } else {
                destination_volumes.push(None);
            }
        }

        let transaction = WriteScope::begin(&self.connection)?;

        // Phase 1: Snapshot every indexed source row and validate destination volume ownership before mutating.
        let mut snapshots = Vec::new();
        let mut destinations_to_clear = Vec::new();
        let mut counts = SimultaneousMoveCounts::default();

        for (item, indexed_volume) in moves.iter().zip(destination_volumes) {
            if item.new_path.as_deref() == Some(item.old_path.as_str()) {
                continue;
            }
            let source_row: Option<FileEntry> = transaction
                .query_row(
                    "SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference \
                     FROM files WHERE full_path = ?1",
                    rusqlite::params![item.old_path],
                    row_to_file_entry,
                )
                .optional()?;

            if let Some(ref dest) = item.new_path {
                destinations_to_clear.push(dest.as_str());
            }

            let Some(entry) = source_row else {
                counts.not_indexed += 1;
                continue;
            };

            let target_volume_id = if let Some(ref dest) = item.new_path {
                let existing_dest_volume: Option<i64> = transaction
                    .query_row(
                        "SELECT volume_id FROM files WHERE full_path = ?1",
                        rusqlite::params![dest],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(volume_id) = existing_dest_volume.or(indexed_volume) else {
                    anyhow::bail!("Destination volume is not indexed: {dest}");
                };
                Some(volume_id)
            } else {
                None
            };

            snapshots.push((entry, item, target_volume_id));
        }

        // Phase 2: Remove all snapshotted sources and clear any replaced destination rows before reinserting.
        for (entry, _, _) in &snapshots {
            transaction.execute(
                "DELETE FROM files WHERE full_path = ?1",
                rusqlite::params![entry.full_path],
            )?;
        }
        for dest in destinations_to_clear {
            transaction.execute("DELETE FROM files WHERE full_path = ?1", rusqlite::params![dest])?;
        }

        // Phase 3: Insert every snapshotted in-scope source at its new destination with its original metadata.
        for (entry, item, target_volume_id) in snapshots {
            let (Some(dest), Some(volume_id)) = (&item.new_path, target_volume_id) else {
                counts.removed += 1;
                continue;
            };
            transaction.execute(
                "INSERT INTO files (volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                rusqlite::params![
                    volume_id,
                    entry.parent_id,
                    item.new_name,
                    dest,
                    entry.is_directory,
                    i64::try_from(entry.size).unwrap_or(i64::MAX),
                    entry.created_time.map(system_time_to_unix),
                    entry.modified_time.map(system_time_to_unix),
                    item.mft_reference.and_then(|reference| i64::try_from(reference).ok()),
                ],
            )?;
            counts.moved += 1;
        }

        transaction.commit()?;
        Ok(counts)
    }

    /// Remove the source index entry after verifying the destination contains identical bytes.
    ///
    /// # Errors
    /// Returns an error if the database transaction fails or the destination volume is not indexed.
    pub fn reconcile_identical_file(&self, old_path: &str, new_path: &str, new_name: &str) -> Result<bool> {
        let destination_volume = self.get_volume_id_for_path(new_path)?;
        let transaction = WriteScope::begin(&self.connection)?;
        let destination_exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM files WHERE full_path = ?1)",
            rusqlite::params![new_path],
            |row| row.get(0),
        )?;
        let updated = if destination_exists {
            transaction.execute("DELETE FROM files WHERE full_path = ?1", rusqlite::params![old_path])?
        } else {
            let Some(target_volume_id) = destination_volume else {
                anyhow::bail!("Destination volume is not indexed: {new_path}");
            };
            transaction.execute(
                "UPDATE files SET full_path = ?1, name = ?2, mft_reference = NULL, \
                 volume_id = ?4 WHERE full_path = ?3",
                rusqlite::params![new_path, new_name, old_path, target_volume_id],
            )?
        };
        if updated != 1 {
            return Ok(false);
        }
        transaction.commit()?;
        Ok(true)
    }

    /// Get the underlying connection for advanced operations.
    #[must_use]
    pub const fn connection(&self) -> &Connection {
        &self.connection
    }

    fn initialize(&mut self) -> Result<()> {
        self.register_regexp_function()?;
        schema::initialize_schema(&mut self.connection)?;
        debug!("Database schema initialized");
        Ok(())
    }

    /// Register the REGEXP function for regex searches.
    ///
    /// This enables SQL queries like: `SELECT * FROM files WHERE name REGEXP 'pattern'`
    fn register_regexp_function(&self) -> Result<()> {
        self.connection.create_scalar_function(
            "regexp",
            2,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| {
                // Get the pattern and compile/cache it
                let pattern: Arc<Regex> = ctx.get_or_create_aux(0, |vr| {
                    let pattern_str = vr
                        .as_str()
                        .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))?;
                    Regex::new(pattern_str).map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))
                })?;

                // Get the text to match against
                let text = ctx
                    .get_raw(1)
                    .as_str()
                    .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))?;

                Ok(pattern.is_match(text))
            },
        )?;

        trace!("Registered REGEXP function");
        Ok(())
    }
}

/// Return whether `path` is a Unix path key whose only directory separator is `/`.
fn is_unix_path_key(path: &str) -> bool {
    path.starts_with('/') && !crate::scope::is_windows_style_path(path)
}

/// Return the backslash spelling of a Windows path, avoiding allocation when already using backslashes.
fn windows_backslash_spelling(path: &str) -> Cow<'_, str> {
    if path.contains('/') {
        Cow::Owned(path.replace('/', "\\"))
    } else {
        Cow::Borrowed(path)
    }
}

/// Query `(id, full_path, is_directory)` for a directory and every descendant under `root_path`.
fn query_subtree_rows(transaction: &Connection, root_path: &str) -> Result<Vec<(i64, String, bool)>> {
    let sql = if is_unix_path_key(root_path) {
        "SELECT id, full_path, is_directory FROM files WHERE full_path = ?1 \
         OR substr(full_path, 1, length(?1) + 1) = ?1 || '/'"
    } else {
        "SELECT id, full_path, is_directory FROM files WHERE full_path = ?1 \
         OR substr(full_path, 1, length(?1) + 1) IN (?1 || '\\', ?1 || '/')"
    };
    let mut statement = transaction.prepare(sql)?;
    let rows = statement
        .query_map(rusqlite::params![root_path], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? != 0,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Delete any existing entries occupying `target_path` or its descendants inside `transaction`.
fn delete_subtree_rows(transaction: &Connection, target_path: &str) -> Result<usize> {
    let deleted = if is_unix_path_key(target_path) {
        transaction.execute(
            "DELETE FROM files WHERE full_path = ?1 \
             OR substr(full_path, 1, length(?1) + 1) = ?1 || '/'",
            rusqlite::params![target_path],
        )?
    } else {
        let backslash_new = windows_backslash_spelling(target_path);
        transaction.execute(
            "DELETE FROM files WHERE full_path IN (?1, ?2) \
             OR substr(full_path, 1, length(?1) + 1) IN (?1 || '\\', ?1 || '/') \
             OR substr(full_path, 1, length(?2) + 1) IN (?2 || '\\', ?2 || '/')",
            rusqlite::params![target_path, backslash_new],
        )?
    };
    Ok(deleted)
}

/// Rebase `old_path` and every descendant row to `new_path` under `target_volume_id` inside `transaction`.
fn rebase_subtree_rows(
    transaction: &Connection,
    old_path: &str,
    new_path: &str,
    new_name: &str,
    target_volume_id: i64,
) -> Result<usize> {
    let updated = if is_unix_path_key(old_path) {
        transaction.execute(
            "UPDATE files \
             SET full_path = ?2 || substr(full_path, length(?1) + 1), \
                 name = CASE WHEN full_path = ?1 THEN ?3 ELSE name END, \
                 mft_reference = CASE WHEN volume_id = ?4 THEN mft_reference ELSE NULL END, \
                 volume_id = ?4 \
             WHERE full_path = ?1 OR substr(full_path, 1, length(?1) + 1) = ?1 || '/'",
            rusqlite::params![old_path, new_path, new_name, target_volume_id],
        )?
    } else {
        transaction.execute(
            "UPDATE files \
             SET full_path = ?2 || substr(full_path, length(?1) + 1), \
                 name = CASE WHEN full_path = ?1 THEN ?3 ELSE name END, \
                 mft_reference = CASE WHEN volume_id = ?4 THEN mft_reference ELSE NULL END, \
                 volume_id = ?4 \
             WHERE full_path = ?1 \
                OR substr(full_path, 1, length(?1) + 1) IN (?1 || '\\', ?1 || '/')",
            rusqlite::params![old_path, new_path, new_name, target_volume_id],
        )?
    };
    Ok(updated)
}

/// Convert a database row to a `FileEntry`.
fn row_to_file_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileEntry> {
    // Size is stored as INTEGER (i64) in SQLite, convert safely to u64
    let size_i64: i64 = row.get(6)?;
    let size = u64::try_from(size_i64).unwrap_or(0);

    // MFT reference is stored as INTEGER (i64) in SQLite, convert safely to u64
    let mft_reference: Option<i64> = row.get(9)?;
    let mft_reference = mft_reference.and_then(|reference| u64::try_from(reference).ok());

    Ok(FileEntry {
        id: Some(row.get(0)?),
        volume_id: row.get(1)?,
        parent_id: row.get(2)?,
        name: row.get(3)?,
        full_path: row.get(4)?,
        is_directory: row.get(5)?,
        size,
        created_time: row.get::<_, Option<i64>>(7)?.and_then(unix_to_system_time),
        modified_time: row.get::<_, Option<i64>>(8)?.and_then(unix_to_system_time),
        mft_reference,
    })
}

/// Convert a `SystemTime` to a Unix timestamp.
#[expect(
    clippy::cast_possible_wrap,
    reason = "Unix timestamps in seconds stay far below i64::MAX"
)]
fn system_time_to_unix(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() as i64)
}

/// Convert a Unix timestamp to a `SystemTime`.
///
/// Returns `None` if the timestamp is negative (before Unix epoch).
fn unix_to_system_time(timestamp: i64) -> Option<SystemTime> {
    if timestamp >= 0 {
        Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(timestamp as u64))
    } else {
        None
    }
}

/// Convert a glob pattern to a SQL LIKE pattern.
///
/// Returns `Cow::Borrowed` when the pattern contains no special characters,
/// avoiding an allocation.
fn glob_to_sql_like(pattern: &str) -> Cow<'_, str> {
    // Fast path: if no special chars, return the original string
    if !pattern.contains(['*', '?', '%', '_', '\\']) {
        return Cow::Borrowed(pattern);
    }

    let mut result = String::with_capacity(pattern.len() * 2);

    for character in pattern.chars() {
        match character {
            '*' => result.push('%'),
            '?' => result.push('_'),
            '%' => result.push_str("\\%"),
            '_' => result.push_str("\\_"),
            '\\' => result.push_str("\\\\"),
            _ => result.push(character),
        }
    }

    Cow::Owned(result)
}

#[cfg(test)]
mod tests {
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
    fn test_glob_to_sql_like() {
        assert_eq!(glob_to_sql_like("*.txt"), "%.txt");
        assert_eq!(glob_to_sql_like("file?.txt"), "file_.txt");
        assert_eq!(glob_to_sql_like("test%file"), "test\\%file");
        assert_eq!(glob_to_sql_like("test_file"), "test\\_file");
        assert_eq!(glob_to_sql_like("\\path\\to\\file"), "\\\\path\\\\to\\\\file");
        assert_eq!(glob_to_sql_like("*.*"), "%.%");
        assert_eq!(glob_to_sql_like("???"), "___");
        assert_eq!(glob_to_sql_like("file"), "file");
        assert_eq!(glob_to_sql_like(""), "");
    }

    #[test]
    fn test_glob_to_sql_like_cow_variants() {
        // Plain strings without special chars should return Cow::Borrowed (no allocation)
        assert!(matches!(glob_to_sql_like("file"), Cow::Borrowed(_)));
        assert!(matches!(glob_to_sql_like(""), Cow::Borrowed(_)));
        assert!(matches!(glob_to_sql_like("report.txt"), Cow::Borrowed(_)));
        assert!(matches!(glob_to_sql_like("hello world"), Cow::Borrowed(_)));

        // Strings with glob/special chars should return Cow::Owned (allocation needed)
        assert!(matches!(glob_to_sql_like("*.txt"), Cow::Owned(_)));
        assert!(matches!(glob_to_sql_like("file?.txt"), Cow::Owned(_)));
        assert!(matches!(glob_to_sql_like("test%file"), Cow::Owned(_)));
        assert!(matches!(glob_to_sql_like("test_file"), Cow::Owned(_)));
        assert!(matches!(glob_to_sql_like("\\path"), Cow::Owned(_)));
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
        assert!(results.is_empty());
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
        assert!(results.is_empty());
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
        assert!(volumes.is_empty());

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
        assert!(results.is_empty());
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
        assert!(results.is_empty());
        let results = database.search_by_name("file3", 10).unwrap();
        assert!(results.is_empty());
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
        assert!(results.is_empty());
        let results = database.search_by_name("file1", 10).unwrap();
        assert!(results.is_empty());
        let results = database.search_by_name("nested", 10).unwrap();
        assert!(results.is_empty());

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
        assert!(results.is_empty());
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
        assert!(results.is_empty());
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
        let unix = system_time_to_unix(epoch);
        assert_eq!(unix, 0);

        let back = unix_to_system_time(unix);
        assert_eq!(back, Some(epoch));

        // Test a known timestamp
        let timestamp = 1_700_000_000i64;
        let time = unix_to_system_time(timestamp).expect("valid timestamp");
        let back = system_time_to_unix(time);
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
        assert!(results.is_empty());

        let results = database.search_by_glob("*.xyz", 10).unwrap();
        assert!(results.is_empty());

        let results = database.search_by_exact_name("nothere.txt", 10).unwrap();
        assert!(results.is_empty());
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
    fn test_connection_accessor() {
        let database = Database::open_in_memory().unwrap();
        let connection = database.connection();

        // Verify we can use the connection for raw queries
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM volumes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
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
    fn test_file_with_negative_timestamps_in_database() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("NEG_TIME_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert a file with valid timestamps
        let file = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "old_file.txt".to_string(),
            full_path: "C:\\old_file.txt".to_string(),
            is_directory: false,
            size: 100,
            created_time: Some(SystemTime::UNIX_EPOCH),
            modified_time: Some(SystemTime::UNIX_EPOCH),
            mft_reference: None,
        };
        database.insert_file(&file).unwrap();

        // Manually insert a file with negative timestamps using raw SQL
        database
            .connection
            .execute(
                "INSERT INTO files (volume_id, name, full_path, is_directory, size, created_time, modified_time)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    volume_id,
                    "negative_time.txt",
                    "C:\\negative_time.txt",
                    false,
                    200,
                    -1000i64,
                    -500i64
                ],
            )
            .unwrap();

        // Search should succeed and return the file with None timestamps
        let results = database.search_by_exact_name("negative_time.txt", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "negative_time.txt");
        assert_eq!(results[0].size, 200);
        assert!(results[0].created_time.is_none());
        assert!(results[0].modified_time.is_none());
    }

    #[test]
    fn test_file_with_max_u64_size() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("MAX_SIZE_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // SQLite stores integers as i64, so the max safe positive value is i64::MAX
        let max_safe_size = i64::MAX as u64;
        let file = create_test_file(volume_id, "max_size.bin", "C:\\max_size.bin", max_safe_size);
        database.insert_file(&file).unwrap();

        let results = database.search_by_exact_name("max_size.bin", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].size, max_safe_size);
    }

    #[test]
    fn test_file_with_negative_size_in_database() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("NEG_SIZE_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Manually insert a file with negative size using raw SQL (simulating corrupted data)
        database
            .connection
            .execute(
                "INSERT INTO files (volume_id, name, full_path, is_directory, size)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![volume_id, "negative_size.txt", "C:\\negative_size.txt", false, -100i64],
            )
            .unwrap();

        // Search should succeed and return the file with size defaulting to 0
        let results = database.search_by_exact_name("negative_size.txt", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "negative_size.txt");
        assert_eq!(results[0].size, 0); // Negative size should default to 0
    }

    #[test]
    fn test_file_with_mft_reference_edge_cases() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("MFT_REF_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Test with valid MFT reference
        let mut file = create_test_file(volume_id, "valid_mft.txt", "C:\\valid_mft.txt", 100);
        file.mft_reference = Some(12345);
        database.insert_file(&file).unwrap();

        let results = database.search_by_exact_name("valid_mft.txt", 10).unwrap();
        assert_eq!(results[0].mft_reference, Some(12345));

        // Test with large MFT reference (max i64 as u64)
        let mut file2 = create_test_file(volume_id, "large_mft.txt", "C:\\large_mft.txt", 100);
        file2.mft_reference = Some(i64::MAX as u64);
        database.insert_file(&file2).unwrap();

        let results = database.search_by_exact_name("large_mft.txt", 10).unwrap();
        assert_eq!(results[0].mft_reference, Some(i64::MAX as u64));

        // Manually insert a file with negative MFT reference (simulating corrupted data)
        database
            .connection
            .execute(
                "INSERT INTO files (volume_id, name, full_path, is_directory, size, mft_reference)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![volume_id, "neg_mft.txt", "C:\\neg_mft.txt", false, 100, -1i64],
            )
            .unwrap();

        // Search should succeed and return the file with mft_reference as None
        let results = database.search_by_exact_name("neg_mft.txt", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].mft_reference, None); // Negative MFT reference should become None
    }

    #[test]
    fn test_volume_with_negative_last_scan_time() {
        let database = Database::open_in_memory().unwrap();

        // Manually insert a volume with negative last_scan_time
        database
            .connection
            .execute(
                "INSERT INTO volumes (serial_number, label, mount_point, volume_type, last_scan_time, is_online)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params!["NEG_SCAN_VOL", "Test", "C:", "ntfs", -1000i64, true],
            )
            .unwrap();

        let volume = database.get_volume_by_serial("NEG_SCAN_VOL").unwrap();
        assert!(volume.is_some());
        let volume = volume.unwrap();
        assert!(volume.last_scan_time.is_none()); // Negative timestamp should become None
    }

    #[test]
    fn test_search_with_corrupted_integer_data() {
        let database = Database::open_in_memory().unwrap();

        let volume = create_test_volume("CORRUPT_VOL", "C:");
        let volume_id = database.upsert_volume(&volume).unwrap();

        // Insert multiple files with various edge case values
        database
            .connection
            .execute_batch(&format!(
                "INSERT INTO files (volume_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference)
                 VALUES
                 ({volume_id}, 'normal.txt', 'C:\\normal.txt', 0, 100, 1700000000, 1700000000, 12345),
                 ({volume_id}, 'neg_size.txt', 'C:\\neg_size.txt', 0, -999, 1700000000, 1700000000, NULL),
                 ({volume_id}, 'neg_time.txt', 'C:\\neg_time.txt', 0, 500, -1, -1, 67890),
                 ({volume_id}, 'neg_mft.txt', 'C:\\neg_mft.txt', 0, 750, 1700000000, 1700000000, -42),
                 ({volume_id}, 'all_neg.txt', 'C:\\all_neg.txt', 0, -1, -1000, -2000, -3000)"
            ))
            .unwrap();

        // Search should return all files without errors
        let results = database.search_by_glob("*.txt", 100).unwrap();
        assert_eq!(results.len(), 5);

        // Verify the corrupted values are handled correctly
        let neg_size = results.iter().find(|file| file.name == "neg_size.txt").unwrap();
        assert_eq!(neg_size.size, 0);

        let neg_time = results.iter().find(|file| file.name == "neg_time.txt").unwrap();
        assert!(neg_time.created_time.is_none());
        assert!(neg_time.modified_time.is_none());

        let neg_mft = results.iter().find(|file| file.name == "neg_mft.txt").unwrap();
        assert!(neg_mft.mft_reference.is_none());

        let all_neg = results.iter().find(|file| file.name == "all_neg.txt").unwrap();
        assert_eq!(all_neg.size, 0);
        assert!(all_neg.created_time.is_none());
        assert!(all_neg.modified_time.is_none());
        assert!(all_neg.mft_reference.is_none());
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
        assert!(results.is_empty());

        // Test 7: No matches - "backup" AND "png"
        let patterns = vec!["backup".to_string(), "png".to_string()];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert!(results.is_empty());

        // Test 8: Empty patterns should return empty results
        let patterns: Vec<String> = vec![];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert!(results.is_empty());

        // Test 9: Four patterns - very restrictive
        let patterns = vec![
            "config".to_string(),
            "backup".to_string(),
            "json".to_string(),
            "xyz".to_string(),
        ];
        let results = database.search_by_names_all(&patterns, 100).unwrap();
        assert!(results.is_empty()); // No file has all four terms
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
        assert!(results.is_empty());

        // Test 8: No matches - "summary*" AND "*.xlsx"
        let patterns = vec!["summary*".to_string(), "*.xlsx".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert!(results.is_empty());

        // Test 9: Single character wildcard - "report_202?_final.pdf"
        let patterns = vec!["report_202?_final.pdf".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert_eq!(results.len(), 2); // report_2024_final.pdf, report_2023_final.pdf

        // Test 10: Empty patterns
        let patterns: Vec<String> = vec![];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert!(results.is_empty());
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
        assert!(results.is_empty());

        // Test 10: No matches - "^photo_" AND "\d{4}" AND "\.tiff$"
        let patterns = vec![r"^photo_".to_string(), r"\d{4}".to_string(), r"\.tiff$".to_string()];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert!(results.is_empty());

        // Test 11: Empty patterns
        let patterns: Vec<String> = vec![];
        let results = database.search_by_regexes_all(&patterns, false, 100).unwrap();
        assert!(results.is_empty());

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
        assert!(results.is_empty());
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
        assert!(results.is_empty());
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
        assert!(results.is_empty());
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
        assert!(results.is_empty());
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
        assert!(results.is_empty());

        // Test 2: Impossible - "report*" AND "*.txt" (report files are PDFs)
        let patterns = vec!["report*".to_string(), "*.txt".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert!(results.is_empty());

        // Test 3: Impossible - "data*" AND "*.pdf"
        let patterns = vec!["data*".to_string(), "*.pdf".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert!(results.is_empty());

        // Test 4: Pattern that matches nothing at all
        let patterns = vec!["xyz*".to_string(), "*.abc".to_string()];
        let results = database.search_by_globs_all(&patterns, 100).unwrap();
        assert!(results.is_empty());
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
        assert!(results.is_empty());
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
        assert!(old_results.is_empty());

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
        assert!(
            database
                .search_by_path("C:\\old\\child.txt", 10)
                .expect("search old")
                .is_empty()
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
        assert!(
            database
                .search_by_path("C:\\data.txt", 10)
                .expect("search source")
                .is_empty()
        );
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
        assert!(
            database
                .search_by_path("D:\\data.txt", 1)
                .expect("search destination")
                .is_empty()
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
        assert!(
            database
                .search_by_path("C:\\source\\data.txt", 10)
                .expect("search source")
                .is_empty()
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
        assert!(
            database
                .search_by_path("C:\\source\\data.txt", 1)
                .expect("search source")
                .is_empty()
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
        assert!(
            database
                .search_by_path("C:\\source\\data.txt", 10)
                .expect("search source")
                .is_empty()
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
        assert!(groups.is_empty());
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
        assert!(groups.is_empty());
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
        assert!(groups.is_empty());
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
        assert!(groups.is_empty());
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
    use cli_tools_db::sqlite::current_component_version;
    use rusqlite::params;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn new_database_records_the_index_schema_version() {
        let temp = TempDir::new().unwrap();
        let database = Database::open(&temp.path().join("filefind.db")).unwrap();

        assert_eq!(
            current_component_version(database.connection(), INDEX_SCHEMA_COMPONENT).unwrap(),
            INDEX_SCHEMA_VERSION
        );
    }

    #[test]
    fn in_memory_database_records_the_index_schema_version() {
        let database = Database::open_in_memory().unwrap();

        assert_eq!(
            current_component_version(database.connection(), INDEX_SCHEMA_COMPONENT).unwrap(),
            INDEX_SCHEMA_VERSION
        );
    }

    #[test]
    fn unversioned_database_keeps_its_entries_and_gets_a_version() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("filefind.db");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                r"
                CREATE TABLE volumes (
                    id INTEGER PRIMARY KEY,
                    serial_number TEXT NOT NULL UNIQUE,
                    label TEXT,
                    mount_point TEXT NOT NULL,
                    volume_type TEXT NOT NULL,
                    last_scan_time INTEGER,
                    last_usn INTEGER,
                    is_online INTEGER NOT NULL DEFAULT 1
                );
                CREATE TABLE files (
                    id INTEGER PRIMARY KEY,
                    volume_id INTEGER NOT NULL,
                    parent_id INTEGER,
                    name TEXT NOT NULL,
                    full_path TEXT NOT NULL,
                    is_directory INTEGER NOT NULL,
                    size INTEGER NOT NULL DEFAULT 0,
                    created_time INTEGER,
                    modified_time INTEGER,
                    mft_reference INTEGER,
                    FOREIGN KEY (volume_id) REFERENCES volumes(id) ON DELETE CASCADE
                );
                CREATE UNIQUE INDEX idx_files_path ON files(full_path);
                ",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO volumes (id, serial_number, mount_point, volume_type) VALUES (1, ?1, ?2, ?3)",
                params!["OLD-VOLUME", "C:", "ntfs"],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO files (volume_id, name, full_path, is_directory, size) VALUES (1, ?1, ?2, 0, 42)",
                params!["kept.txt", r"C:\data\kept.txt"],
            )
            .unwrap();
        drop(connection);

        let database = Database::open(&path).unwrap();

        assert_eq!(
            current_component_version(database.connection(), INDEX_SCHEMA_COMPONENT).unwrap(),
            INDEX_SCHEMA_VERSION
        );
        let found = database.search_by_name("kept", 10).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].full_path, r"C:\data\kept.txt");
        assert_eq!(found[0].size, 42);
    }

    #[test]
    fn version_1_database_gains_the_pending_change_queue_and_keeps_its_entries() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("filefind.db");
        let database = Database::open(&path).unwrap();
        database
            .upsert_volume(&IndexedVolume::new("V1".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();
        database
            .connection()
            .execute_batch(
                "DROP TABLE pending_path_changes; \
                 UPDATE schema_migrations SET version = 1 WHERE component = 'filefind_index';",
            )
            .unwrap();
        drop(database);

        let reopened = Database::open(&path).unwrap();

        assert_eq!(
            current_component_version(reopened.connection(), INDEX_SCHEMA_COMPONENT).unwrap(),
            INDEX_SCHEMA_VERSION
        );
        let queued: i64 = reopened
            .connection()
            .query_row("SELECT COUNT(*) FROM pending_path_changes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(queued, 0);
        assert_eq!(reopened.get_stats().unwrap().volume_count, 1);
    }

    #[test]
    fn reopening_a_current_database_keeps_the_version_and_entries() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("filefind.db");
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
            current_component_version(reopened.connection(), INDEX_SCHEMA_COMPONENT).unwrap(),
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

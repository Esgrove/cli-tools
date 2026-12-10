//! Versioned `redb` schema and one-time legacy `SQLite` import for the filefind index database.
//!
//! The schema is tracked as a `cli-tools-db` migration component,
//! so tools outside filefind that update the index share the same schema version checks.
//! When the `legacy-sqlite-import` feature is enabled and a new `filefind.redb` is initialized,
//! an existing sibling `filefind.db` is read once in read-only mode and left untouched as a backup.

use std::borrow::Cow;
#[cfg(feature = "legacy-sqlite-import")]
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
#[cfg(feature = "legacy-sqlite-import")]
use cli_tools_db::legacy_sqlite::{open_legacy_read_only, rusqlite::Connection, table_exists};
use cli_tools_db::store;
use cli_tools_db::{PostcardValue, StoredValue};
use redb::{
    Database as RedbDatabase, MultimapTableDefinition, MultimapTableHandle, ReadableDatabase, ReadableMultimapTable,
    ReadableTable, TableDefinition, WriteTransaction,
};
use serde::{Deserialize, Serialize};
#[cfg(feature = "legacy-sqlite-import")]
use tracing::debug;

use crate::types::{FileEntry, IndexedVolume, VolumeType};

/// Migration component name of the index schema in the `schema_versions` table.
pub const INDEX_SCHEMA_COMPONENT: &str = "filefind_index";

/// Current version of the index schema.
pub const INDEX_SCHEMA_VERSION: u64 = 1;

/// Meta key storing the next monotonic volume identifier.
pub(super) const META_NEXT_VOLUME_ID: &str = "next_volume_id";

/// Meta key storing the next monotonic file identifier.
pub(super) const META_NEXT_FILE_ID: &str = "next_file_id";

/// Meta key storing the next monotonic pending batch identifier.
pub(super) const META_NEXT_BATCH_ID: &str = "next_batch_id";

/// Meta key storing the monotonic durable revision counter incremented on query-visible writes.
pub(super) const META_INDEX_REVISION: &str = "index_revision";

/// Meta key storing whether secondary file indexes are currently dropped (`1`) or active (`0`).
pub(super) const META_SECONDARY_INDEXES_DROPPED: &str = "secondary_indexes_dropped";

/// Name reported for the secondary MFT lookup table when dropped.
pub(super) const SECONDARY_MFT_INDEX_NAME: &str = "filefind_files_by_mft";

/// Name reported for the secondary folded path lookup table when dropped or absent.
pub(super) const SECONDARY_FOLDED_PATH_INDEX_NAME: &str = "filefind_files_by_folded_path";

/// Default `redb` filefind index filename stored in the local data directory.
pub const DEFAULT_DATABASE_FILENAME: &str = "filefind.redb";

/// Legacy `SQLite` filefind index filename inspected during first-open migration.
pub const LEGACY_FILEFIND_DB_FILENAME: &str = "filefind.db";

/// Metadata counters and schema flags.
pub(super) const META_TABLE: TableDefinition<'_, &str, i64> = TableDefinition::new("filefind_meta");

/// Indexed volumes keyed by `volume_id`.
pub(super) const VOLUMES_TABLE: TableDefinition<'_, i64, PostcardValue<StoredVolume>> =
    TableDefinition::new("filefind_volumes");

/// Unique lookup from volume serial number to `volume_id`.
pub(super) const VOLUME_BY_SERIAL_TABLE: TableDefinition<'_, &str, i64> =
    TableDefinition::new("filefind_volume_by_serial");

/// Indexed files and directories keyed by their stored `full_path`.
pub(super) const FILES_TABLE: TableDefinition<'_, &str, PostcardValue<StoredFile>> =
    TableDefinition::new("filefind_files");

/// Secondary multimap index from `(volume_id, mft_reference)` to stored `full_path` values.
pub(super) const FILES_BY_MFT_TABLE: MultimapTableDefinition<'_, (i64, u64), &str> =
    MultimapTableDefinition::new("filefind_files_by_mft");

/// Secondary multimap index from the lowercased `full_path` to the stored `full_path` spellings.
///
/// Case-insensitive lookups read it instead of scanning `FILES_TABLE`.
/// Several spellings share one key only when entries differ by letter case alone.
pub(super) const FILES_BY_FOLDED_PATH_TABLE: MultimapTableDefinition<'_, &str, &str> =
    MultimapTableDefinition::new(SECONDARY_FOLDED_PATH_INDEX_NAME);

/// Queued batches of completed path changes keyed by monotonic `batch_id`.
pub const PENDING_PATH_CHANGES_TABLE: TableDefinition<'_, u64, PostcardValue<StoredPendingBatch>> =
    TableDefinition::new("filefind_pending_path_changes");

/// Persisted representation of an [`IndexedVolume`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct StoredVolume {
    /// Volume serial number or unique identifier.
    pub serial_number: String,
    /// Optional human-readable volume label.
    pub label: Option<String>,
    /// Mount point or drive root path.
    pub mount_point: String,
    /// Storage backend type.
    pub volume_type: VolumeType,
    /// Whether the volume is currently online.
    pub is_online: bool,
    /// Unix timestamp of the last completed scan.
    pub last_scan_time: Option<i64>,
    /// Last processed USN journal number.
    pub last_usn: Option<i64>,
}

/// Persisted representation of a [`FileEntry`] value under its `full_path` key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct StoredFile {
    /// Monotonic entry identifier.
    pub id: i64,
    /// Owning volume identifier.
    pub volume_id: i64,
    /// Optional parent directory identifier.
    pub parent_id: Option<i64>,
    /// File or directory name without parent path.
    pub name: String,
    /// Whether the entry is a directory.
    pub is_directory: bool,
    /// File size in bytes.
    pub size: u64,
    /// Optional creation time as seconds since the Unix epoch.
    pub created_time: Option<i64>,
    /// Optional modification time as seconds since the Unix epoch.
    pub modified_time: Option<i64>,
    /// Optional NTFS MFT file reference number.
    pub mft_reference: Option<u64>,
}

/// One queued batch of completed path changes stored in [`PENDING_PATH_CHANGES_TABLE`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredPendingBatch {
    /// Whether the batch applies as one simultaneous set of file moves.
    pub simultaneous: bool,
    /// Unix timestamp when the batch was queued.
    pub created_time: i64,
    /// Ordered changes recorded in this batch.
    pub changes: Vec<StoredPendingChange>,
}

/// One queued path change inside a [`StoredPendingBatch`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StoredPendingChange {
    /// A file or directory moved or renamed from `from_path` to `to_path`.
    Moved {
        /// Absolute source path.
        from_path: String,
        /// Absolute destination path.
        to_path: String,
        /// Whether the entry is a directory.
        is_directory: bool,
    },
    /// A file or directory deleted or trashed at `from_path`.
    Removed {
        /// Absolute removed path.
        from_path: String,
        /// Whether the entry is a directory.
        is_directory: bool,
    },
}

impl StoredValue for StoredVolume {
    const TYPE_NAME: &'static str = "filefind_common::StoredVolume";
}

impl StoredVolume {
    /// Build a persisted volume value from an [`IndexedVolume`].
    pub(super) fn from_volume(volume: &IndexedVolume) -> Self {
        Self {
            serial_number: volume.serial_number.clone(),
            label: volume.label.clone(),
            mount_point: volume.mount_point.clone(),
            volume_type: volume.volume_type,
            is_online: volume.is_online,
            last_scan_time: volume.last_scan_time.map(system_time_to_unix),
            last_usn: volume.last_usn,
        }
    }

    /// Reconstruct an [`IndexedVolume`] with its assigned `id`.
    pub(super) fn into_volume(self, id: i64) -> IndexedVolume {
        IndexedVolume {
            id: Some(id),
            serial_number: self.serial_number,
            label: self.label,
            mount_point: self.mount_point,
            volume_type: self.volume_type,
            is_online: self.is_online,
            last_scan_time: self.last_scan_time.and_then(unix_to_system_time),
            last_usn: self.last_usn,
        }
    }
}

impl StoredValue for StoredFile {
    const TYPE_NAME: &'static str = "filefind_common::StoredFile";
}

impl StoredFile {
    /// Build a persisted file value from a [`FileEntry`] and its assigned `id`.
    pub(super) fn from_entry(id: i64, entry: &FileEntry) -> Self {
        Self {
            id,
            volume_id: entry.volume_id,
            parent_id: entry.parent_id,
            name: entry.name.clone(),
            is_directory: entry.is_directory,
            size: entry.size,
            created_time: entry.created_time.map(system_time_to_unix),
            modified_time: entry.modified_time.map(system_time_to_unix),
            mft_reference: entry.mft_reference,
        }
    }

    /// Reconstruct a [`FileEntry`] paired with its stored `full_path` key.
    pub(super) fn into_entry(self, full_path: String) -> FileEntry {
        FileEntry {
            id: Some(self.id),
            volume_id: self.volume_id,
            parent_id: self.parent_id,
            name: self.name,
            full_path,
            is_directory: self.is_directory,
            size: self.size,
            created_time: self.created_time.and_then(unix_to_system_time),
            modified_time: self.modified_time.and_then(unix_to_system_time),
            mft_reference: self.mft_reference,
        }
    }
}

impl StoredValue for StoredPendingBatch {
    const TYPE_NAME: &'static str = "filefind_common::StoredPendingBatch";
}

/// Refuse to migrate a legacy `SQLite` filefind index while a daemon is running on the active IPC endpoint.
///
/// Checks IPC only when `FILEFIND_IPC_PATH` is explicitly set or when migrating the default unisolated index path.
///
/// # Errors
/// Returns an actionable error if a running daemon is detected on the applicable IPC endpoint.
#[cfg(all(feature = "legacy-sqlite-import", feature = "ipc"))]
pub(super) fn ensure_no_running_legacy_daemon(destination: &std::path::Path, legacy_sources: &[PathBuf]) -> Result<()> {
    let Some(legacy_path) = legacy_sources.first() else {
        return Ok(());
    };
    let explicit_ipc = std::env::var_os(crate::ipc::IPC_SOCKET_ENV).is_some_and(|value| !value.is_empty());
    let unisolated_default = std::env::var_os(crate::config::DATABASE_PATH_ENV).is_none()
        && std::env::var_os(crate::config::CONFIG_PATH_ENV).is_none()
        && destination == crate::config::DATABASE_PATH.as_path();

    if !explicit_ipc && !unisolated_default {
        return Ok(());
    }

    let client = crate::ipc::IpcClient::with_timeout(Duration::from_millis(500));
    if client.is_daemon_running() {
        anyhow::bail!(
            "Refusing to migrate legacy filefind SQLite index '{}' while a filefindd daemon is running. \
             Stop the running daemon (for example with 'filefindd stop') before running v15.",
            legacy_path.display()
        );
    }
    Ok(())
}

/// No-op when `legacy-sqlite-import` or `ipc` is disabled.
#[cfg(not(all(feature = "legacy-sqlite-import", feature = "ipc")))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the Result signature used when ipc and legacy-sqlite-import are enabled"
)]
pub(super) const fn ensure_no_running_legacy_daemon(
    _destination: &std::path::Path,
    _legacy_sources: &[PathBuf],
) -> Result<()> {
    Ok(())
}

/// Initialize the index schema, run any one-time legacy import, and restore missing secondary indexes.
///
/// Any pre-migration batches already staged in [`PENDING_PATH_CHANGES_TABLE`] are preserved
/// and re-appended after legacy `SQLite` pending batches so they replay in chronological order.
///
/// # Errors
/// Returns an error if the schema migration, legacy import, or secondary index rebuild fails.
pub(super) fn initialize_schema(database: &RedbDatabase, legacy_sources: &[PathBuf]) -> Result<()> {
    store::migrate_component(
        database,
        INDEX_SCHEMA_COMPONENT,
        INDEX_SCHEMA_VERSION,
        |write_transaction, from_version| {
            if from_version < 1 {
                let staged_batches = drain_staged_pre_migration_batches(write_transaction)?;
                create_version_1(write_transaction)?;
                #[cfg(feature = "legacy-sqlite-import")]
                if let Some(legacy_path) = legacy_sources.first() {
                    import_legacy_sqlite_file(write_transaction, legacy_path)?;
                    bump_index_revision_in_write(write_transaction)?;
                }
                #[cfg(not(feature = "legacy-sqlite-import"))]
                let _ = legacy_sources;
                reappend_staged_batches(write_transaction, staged_batches)?;
            }
            Ok(())
        },
    )?;

    // A clean scan that stopped while its secondary index was dropped leaves it missing, so every open restores it.
    if !missing_secondary_file_indexes(database)?.is_empty() {
        create_secondary_file_indexes(database)?;
    }

    Ok(())
}

/// Durably append a [`StoredPendingBatch`] into [`PENDING_PATH_CHANGES_TABLE`]
/// without marking `filefind_index` as migrated in `schema_versions`.
///
/// Used when a tool finishes file moves or removals while only a legacy `filefind.db` exists,
/// so those changes are preserved and replayed automatically once `filefindd` migrates the index.
///
/// # Errors
/// Returns an error if the staging transaction cannot be written or committed.
pub(super) fn stage_pending_batch(database: &RedbDatabase, batch: StoredPendingBatch) -> Result<u64> {
    let write_transaction = database
        .begin_write()
        .context("Failed to begin pre-migration pending batch transaction")?;
    let batch_id = {
        let mut meta_table = write_transaction
            .open_table(META_TABLE)
            .context("Failed to open metadata table for pre-migration staging")?;
        let next_batch_id = meta_table
            .get(META_NEXT_BATCH_ID)?
            .map_or(1_i64, |guard| guard.value())
            .max(1);
        let batch_id = u64::try_from(next_batch_id).unwrap_or(1);
        meta_table.insert(META_NEXT_BATCH_ID, next_batch_id.saturating_add(1))?;

        let mut pending_table = write_transaction
            .open_table(PENDING_PATH_CHANGES_TABLE)
            .context("Failed to open pending path changes table for pre-migration staging")?;
        pending_table.insert(batch_id, batch)?;
        batch_id
    };
    write_transaction
        .commit()
        .context("Failed to commit staged pre-migration pending batch")?;
    Ok(batch_id)
}

/// Rebuild the secondary MFT and folded path lookup tables from `FILES_TABLE` and mark secondary indexes active.
///
/// # Errors
/// Returns an error if the write transaction cannot rebuild the secondary tables.
pub(super) fn create_secondary_file_indexes(database: &RedbDatabase) -> Result<()> {
    let write_transaction = database
        .begin_write()
        .context("Failed to begin rebuilding secondary file indexes")?;
    {
        let mut mft_entries: Vec<((i64, u64), String)> = Vec::new();
        let mut folded_entries: Vec<(String, String)> = Vec::new();
        {
            let files_table = write_transaction
                .open_table(FILES_TABLE)
                .context("Failed to open files table for secondary index rebuild")?;
            for row in files_table.iter()? {
                let (path_guard, file_guard) = row?;
                let stored = file_guard.value();
                let full_path = path_guard.value();
                if let Some(mft_reference) = stored.mft_reference {
                    mft_entries.push(((stored.volume_id, mft_reference), full_path.to_string()));
                }
                folded_entries.push((fold_path_key(full_path).into_owned(), full_path.to_string()));
            }
        }
        mft_entries.sort_unstable_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        folded_entries.sort_unstable();

        let _ = write_transaction.delete_multimap_table(FILES_BY_MFT_TABLE)?;
        {
            let mut mft_table = write_transaction
                .open_multimap_table(FILES_BY_MFT_TABLE)
                .context("Failed to recreate secondary MFT index table")?;
            for ((volume_id, mft_reference), full_path) in &mft_entries {
                mft_table.insert((*volume_id, *mft_reference), full_path.as_str())?;
            }
        }

        let _ = write_transaction.delete_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
        {
            let mut folded_table = write_transaction
                .open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)
                .context("Failed to recreate secondary folded path index table")?;
            for (folded_path, full_path) in &folded_entries {
                folded_table.insert(folded_path.as_str(), full_path.as_str())?;
            }
        }
        {
            let mut meta_table = write_transaction
                .open_table(META_TABLE)
                .context("Failed to open metadata table")?;
            meta_table.insert(META_SECONDARY_INDEXES_DROPPED, 0)?;
        }
    }
    write_transaction
        .commit()
        .context("Failed to commit rebuilt secondary file indexes")?;
    Ok(())
}

/// Drop the secondary MFT and folded path lookup tables so bulk clean scans only write the primary `FILES_TABLE`.
///
/// # Errors
/// Returns an error if the write transaction cannot drop the secondary tables.
pub(super) fn drop_secondary_file_indexes(database: &RedbDatabase) -> Result<()> {
    let write_transaction = database
        .begin_write()
        .context("Failed to begin dropping secondary file indexes")?;
    {
        let _ = write_transaction.delete_multimap_table(FILES_BY_MFT_TABLE)?;
        let _ = write_transaction.delete_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
        let mut meta_table = write_transaction
            .open_table(META_TABLE)
            .context("Failed to open metadata table")?;
        meta_table.insert(META_SECONDARY_INDEXES_DROPPED, 1)?;
    }
    write_transaction
        .commit()
        .context("Failed to commit dropped secondary file indexes")?;
    Ok(())
}

/// Return the names of secondary file indexes that are currently dropped or absent.
///
/// A database that has no folded path table yet reports it as missing, so opening the database builds it.
///
/// # Errors
/// Returns an error if the metadata table or the table list cannot be read.
pub(super) fn missing_secondary_file_indexes(database: &RedbDatabase) -> Result<Vec<&'static str>> {
    let read_transaction = database
        .begin_read()
        .context("Failed to begin reading secondary index state")?;
    let meta_table = read_transaction
        .open_table(META_TABLE)
        .context("Failed to open metadata table")?;
    let dropped = meta_table
        .get(META_SECONDARY_INDEXES_DROPPED)?
        .is_some_and(|guard| guard.value() != 0);
    if dropped {
        return Ok(vec![SECONDARY_MFT_INDEX_NAME, SECONDARY_FOLDED_PATH_INDEX_NAME]);
    }
    let has_folded_table = read_transaction
        .list_multimap_tables()
        .context("Failed to list secondary index tables")?
        .any(|table| table.name() == SECONDARY_FOLDED_PATH_INDEX_NAME);
    if has_folded_table {
        Ok(Vec::new())
    } else {
        Ok(vec![SECONDARY_FOLDED_PATH_INDEX_NAME])
    }
}

/// Return the key of `path` in the folded path index, the path in Unicode lowercase.
///
/// A path with no uppercase letters is returned as is.
pub(super) fn fold_path_key(path: &str) -> Cow<'_, str> {
    if path.chars().any(char::is_uppercase) {
        Cow::Owned(path.to_lowercase())
    } else {
        Cow::Borrowed(path)
    }
}

/// Look up the single stored path whose folded spelling equals the folded spelling of `path`.
///
/// Returns `None` when no entry or more than one entry matches.
///
/// # Errors
/// Returns an error if the folded path index cannot be read.
pub(super) fn unique_stored_path_ignoring_case<T>(folded_table: &T, path: &str) -> Result<Option<String>>
where
    T: ReadableMultimapTable<&'static str, &'static str>,
{
    let mut spellings = folded_table.get(fold_path_key(path).as_ref())?;
    let Some(first) = spellings.next() else {
        return Ok(None);
    };
    let stored_path = first?.value().to_string();
    if spellings.next().is_some() {
        return Ok(None);
    }
    Ok(Some(stored_path))
}

/// Remove the folded path index entries of deleted `full_paths` inside an open write transaction.
///
/// # Errors
/// Returns an error if the folded path index cannot be updated.
pub(super) fn remove_folded_paths<'path>(
    write_transaction: &WriteTransaction,
    full_paths: impl Iterator<Item = &'path str>,
) -> Result<()> {
    let mut folded_table = write_transaction.open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
    for full_path in full_paths {
        folded_table.remove(fold_path_key(full_path).as_ref(), full_path)?;
    }
    Ok(())
}

/// Return whether secondary file indexes are currently active inside an open write transaction.
///
/// # Errors
/// Returns an error if the metadata table cannot be read.
pub(super) fn secondary_indexes_active_in_write(write_transaction: &WriteTransaction) -> Result<bool> {
    let meta_table = write_transaction
        .open_table(META_TABLE)
        .context("Failed to open metadata table")?;
    let dropped = meta_table
        .get(META_SECONDARY_INDEXES_DROPPED)?
        .is_some_and(|guard| guard.value() != 0);
    Ok(!dropped)
}

/// Read the durable index revision inside an open read transaction.
///
/// # Errors
/// Returns an error if the metadata table cannot be opened or read.
pub(super) fn read_index_revision_in_read(read_transaction: &redb::ReadTransaction) -> Result<u64> {
    let meta_table = read_transaction
        .open_table(META_TABLE)
        .context("Failed to open metadata table")?;
    let raw = meta_table
        .get(META_INDEX_REVISION)?
        .map_or(0_i64, |guard| guard.value());
    Ok(u64::try_from(raw.max(0)).unwrap_or(0))
}

/// Increment and persist the durable index revision inside an open write transaction.
///
/// # Errors
/// Returns an error if the metadata table cannot be updated.
pub(super) fn bump_index_revision_in_write(write_transaction: &WriteTransaction) -> Result<u64> {
    let mut meta_table = write_transaction
        .open_table(META_TABLE)
        .context("Failed to open metadata table")?;
    let current = meta_table
        .get(META_INDEX_REVISION)?
        .map_or(0_i64, |guard| guard.value())
        .max(0);
    let next = current.saturating_add(1);
    meta_table.insert(META_INDEX_REVISION, next)?;
    Ok(u64::try_from(next).unwrap_or(0))
}

/// Convert a [`SystemTime`] to seconds since the Unix epoch.
pub fn system_time_to_unix(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
}

/// Convert seconds since the Unix epoch to a [`SystemTime`], returning `None` for negative timestamps.
pub fn unix_to_system_time(timestamp: i64) -> Option<SystemTime> {
    u64::try_from(timestamp)
        .ok()
        .map(|seconds| UNIX_EPOCH + Duration::from_secs(seconds))
}

/// Read and remove any pre-migration batches already staged in [`PENDING_PATH_CHANGES_TABLE`].
fn drain_staged_pre_migration_batches(write_transaction: &WriteTransaction) -> Result<Vec<StoredPendingBatch>> {
    let mut table = write_transaction
        .open_table(PENDING_PATH_CHANGES_TABLE)
        .context("Failed to inspect staged pending path changes")?;
    let mut staged = Vec::new();
    let mut keys = Vec::new();
    for entry in table.iter().context("Failed to iterate staged pending path changes")? {
        let (key, value) = entry.context("Failed to read staged pending path change")?;
        keys.push(key.value());
        staged.push(value.value());
    }
    for key in keys {
        let _ = table.remove(key)?;
    }
    Ok(staged)
}

/// Append staged pre-migration batches after any imported legacy pending batches.
fn reappend_staged_batches(write_transaction: &WriteTransaction, staged: Vec<StoredPendingBatch>) -> Result<()> {
    if staged.is_empty() {
        return Ok(());
    }
    let mut meta_table = write_transaction.open_table(META_TABLE)?;
    let mut next_batch_id = meta_table
        .get(META_NEXT_BATCH_ID)?
        .map_or(1_i64, |guard| guard.value())
        .max(1);
    let mut pending_table = write_transaction.open_table(PENDING_PATH_CHANGES_TABLE)?;
    for batch in staged {
        let batch_id = u64::try_from(next_batch_id).unwrap_or(1);
        pending_table.insert(batch_id, batch)?;
        next_batch_id = next_batch_id.saturating_add(1);
    }
    meta_table.insert(META_NEXT_BATCH_ID, next_batch_id)?;
    Ok(())
}

/// Create all version 1 `redb` tables and initialize metadata counters.
fn create_version_1(write_transaction: &WriteTransaction) -> Result<()> {
    {
        let mut meta_table = write_transaction
            .open_table(META_TABLE)
            .context("Failed to create metadata table")?;
        meta_table.insert(META_NEXT_VOLUME_ID, 1)?;
        meta_table.insert(META_NEXT_FILE_ID, 1)?;
        meta_table.insert(META_NEXT_BATCH_ID, 1)?;
        meta_table.insert(META_SECONDARY_INDEXES_DROPPED, 0)?;
    }
    let _ = write_transaction
        .open_table(VOLUMES_TABLE)
        .context("Failed to create volumes table")?;
    let _ = write_transaction
        .open_table(VOLUME_BY_SERIAL_TABLE)
        .context("Failed to create volume serial lookup table")?;
    let _ = write_transaction
        .open_table(FILES_TABLE)
        .context("Failed to create files table")?;
    let _ = write_transaction
        .open_multimap_table(FILES_BY_MFT_TABLE)
        .context("Failed to create secondary MFT lookup table")?;
    let _ = write_transaction
        .open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)
        .context("Failed to create secondary folded path lookup table")?;
    let _ = write_transaction
        .open_table(PENDING_PATH_CHANGES_TABLE)
        .context("Failed to create pending path changes table")?;
    Ok(())
}

/// Import volumes, files, and queued path changes from a resolved legacy `SQLite` database file.
#[cfg(feature = "legacy-sqlite-import")]
fn import_legacy_sqlite_file(write_transaction: &WriteTransaction, legacy_path: &std::path::Path) -> Result<()> {
    let Some(connection) = open_legacy_read_only(legacy_path)? else {
        return Ok(());
    };

    debug!(
        "Importing legacy SQLite filefind database from {}",
        legacy_path.display()
    );

    let max_volume_id = import_legacy_volumes(write_transaction, &connection)?;
    let max_file_id = import_legacy_files(write_transaction, &connection)?;
    let max_batch_id = import_legacy_pending_changes(write_transaction, &connection)?;

    let mut meta_table = write_transaction.open_table(META_TABLE)?;
    meta_table.insert(META_NEXT_VOLUME_ID, max_volume_id.saturating_add(1))?;
    meta_table.insert(META_NEXT_FILE_ID, max_file_id.saturating_add(1))?;
    meta_table.insert(META_NEXT_BATCH_ID, max_batch_id.saturating_add(1))?;
    Ok(())
}

/// Import the legacy `volumes` table into `redb`, returning the highest imported volume identifier.
#[cfg(feature = "legacy-sqlite-import")]
fn import_legacy_volumes(write_transaction: &WriteTransaction, connection: &Connection) -> Result<i64> {
    let mut max_volume_id = 0_i64;
    if !table_exists(connection, "volumes")? {
        return Ok(max_volume_id);
    }

    let mut volumes_table = write_transaction.open_table(VOLUMES_TABLE)?;
    let mut serial_table = write_transaction.open_table(VOLUME_BY_SERIAL_TABLE)?;
    let mut statement = connection.prepare(
        "SELECT id, serial_number, label, mount_point, volume_type, last_scan_time, last_usn, is_online \
         FROM volumes ORDER BY id",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let serial_number: String = row.get(1)?;
        let label: Option<String> = row.get(2)?;
        let mount_point: String = row.get(3)?;
        let volume_type_str: String = row.get(4)?;
        let last_scan_time: Option<i64> = row.get(5)?;
        let last_usn: Option<i64> = row.get(6)?;
        let is_online: i64 = row.get(7)?;

        let stored = StoredVolume {
            serial_number: serial_number.clone(),
            label,
            mount_point,
            volume_type: VolumeType::parse(&volume_type_str),
            is_online: is_online != 0,
            last_scan_time,
            last_usn,
        };
        volumes_table.insert(id, stored)?;
        serial_table.insert(serial_number.as_str(), id)?;
        max_volume_id = max_volume_id.max(id);
    }
    Ok(max_volume_id)
}

/// Import the legacy `files` table into `redb`, returning the highest imported file identifier.
#[cfg(feature = "legacy-sqlite-import")]
fn import_legacy_files(write_transaction: &WriteTransaction, connection: &Connection) -> Result<i64> {
    let mut max_file_id = 0_i64;
    if !table_exists(connection, "files")? {
        return Ok(max_file_id);
    }

    let mut files_table = write_transaction.open_table(FILES_TABLE)?;
    let mut mft_table = write_transaction.open_multimap_table(FILES_BY_MFT_TABLE)?;
    let mut folded_table = write_transaction.open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
    let mut statement = connection.prepare(
        "SELECT id, volume_id, parent_id, name, full_path, is_directory, size, \
         created_time, modified_time, mft_reference \
         FROM files ORDER BY full_path",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let volume_id: i64 = row.get(1)?;
        let parent_id: Option<i64> = row.get(2)?;
        let name: String = row.get(3)?;
        let full_path: String = row.get(4)?;
        let is_directory: i64 = row.get(5)?;
        let size: i64 = row.get(6)?;
        let created_time: Option<i64> = row.get(7)?;
        let modified_time: Option<i64> = row.get(8)?;
        let mft_reference: Option<i64> = row.get(9)?;
        let mft_u64 = mft_reference.and_then(|value| u64::try_from(value).ok());

        let stored = StoredFile {
            id,
            volume_id,
            parent_id,
            name,
            is_directory: is_directory != 0,
            size: u64::try_from(size).unwrap_or(0),
            created_time,
            modified_time,
            mft_reference: mft_u64,
        };
        files_table.insert(full_path.as_str(), stored)?;
        if let Some(reference) = mft_u64 {
            mft_table.insert((volume_id, reference), full_path.as_str())?;
        }
        folded_table.insert(fold_path_key(&full_path).as_ref(), full_path.as_str())?;
        max_file_id = max_file_id.max(id);
    }
    Ok(max_file_id)
}

/// Import the legacy `pending_path_changes` table into `redb`, returning the highest batch identifier.
#[cfg(feature = "legacy-sqlite-import")]
fn import_legacy_pending_changes(write_transaction: &WriteTransaction, connection: &Connection) -> Result<i64> {
    let mut max_batch_id = 0_i64;
    if !table_exists(connection, "pending_path_changes")? {
        return Ok(max_batch_id);
    }

    let mut batches: BTreeMap<i64, StoredPendingBatch> = BTreeMap::new();
    let mut statement = connection.prepare(
        "SELECT batch_id, batch_kind, change_kind, from_path, to_path, is_directory, created_time \
         FROM pending_path_changes ORDER BY id",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let batch_id: i64 = row.get(0)?;
        let batch_kind: String = row.get(1)?;
        let change_kind: String = row.get(2)?;
        let from_path: String = row.get(3)?;
        let to_path: Option<String> = row.get(4)?;
        let is_directory: i64 = row.get(5)?;
        let created_time: i64 = row.get(6)?;

        let change = match (change_kind.as_str(), to_path) {
            ("moved", Some(destination)) => StoredPendingChange::Moved {
                from_path,
                to_path: destination,
                is_directory: is_directory != 0,
            },
            _ => StoredPendingChange::Removed {
                from_path,
                is_directory: is_directory != 0,
            },
        };

        batches
            .entry(batch_id)
            .or_insert_with(|| StoredPendingBatch {
                simultaneous: batch_kind == "simultaneous",
                created_time,
                changes: Vec::new(),
            })
            .changes
            .push(change);
        max_batch_id = max_batch_id.max(batch_id);
    }

    let mut pending_table = write_transaction.open_table(PENDING_PATH_CHANGES_TABLE)?;
    for (batch_id, batch) in batches {
        if let Ok(key) = u64::try_from(batch_id) {
            pending_table.insert(key, batch)?;
        }
    }
    Ok(max_batch_id)
}

#[cfg(test)]
mod test_secondary_file_indexes {
    use tempfile::TempDir;

    use crate::{Database, FileEntry, IndexedVolume, VolumeType};

    #[test]
    fn new_database_has_every_secondary_file_index() {
        let database = Database::open_in_memory().unwrap();
        assert_eq!(database.missing_secondary_file_indexes().unwrap(), Vec::<&str>::new());
    }

    #[test]
    fn drop_and_create_secondary_file_indexes_round_trips() {
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("VOL1".into(), "/data".into(), VolumeType::Local))
            .unwrap();
        let mut file = FileEntry::new(volume_id, "a.txt".into(), "/data/a.txt".into(), false);
        file.mft_reference = Some(42);
        database.insert_file(&file).unwrap();

        database.drop_secondary_file_indexes().unwrap();
        assert_eq!(
            database.missing_secondary_file_indexes().unwrap(),
            vec![super::SECONDARY_MFT_INDEX_NAME, super::SECONDARY_FOLDED_PATH_INDEX_NAME]
        );

        database.create_secondary_file_indexes().unwrap();
        assert_eq!(database.missing_secondary_file_indexes().unwrap(), Vec::<&str>::new());
        assert_eq!(
            database.get_path_by_mft_reference(volume_id, 42).unwrap().as_deref(),
            Some("/data/a.txt")
        );
    }

    #[test]
    fn opening_database_restores_dropped_secondary_file_indexes() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("filefind.redb");
        {
            let database = Database::open(&path).unwrap();
            let volume_id = database
                .upsert_volume(&IndexedVolume::new("VOL1".into(), "/data".into(), VolumeType::Local))
                .unwrap();
            let mut file = FileEntry::new(volume_id, "a.txt".into(), "/data/a.txt".into(), false);
            file.mft_reference = Some(99);
            database.insert_file(&file).unwrap();
            database.drop_secondary_file_indexes().unwrap();
        }

        let reopened = Database::open(&path).unwrap();
        assert_eq!(reopened.missing_secondary_file_indexes().unwrap(), Vec::<&str>::new());
        assert_eq!(
            reopened.get_path_by_mft_reference(1, 99).unwrap().as_deref(),
            Some("/data/a.txt")
        );
    }

    #[test]
    fn dropping_secondary_indexes_keeps_full_path_uniqueness() {
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("VOL1".into(), "/data".into(), VolumeType::Local))
            .unwrap();
        database.drop_secondary_file_indexes().unwrap();

        database
            .insert_file(&FileEntry::new(volume_id, "a.txt".into(), "/data/a.txt".into(), false))
            .unwrap();
        database
            .insert_file(&FileEntry::new(volume_id, "a.txt".into(), "/data/a.txt".into(), false))
            .unwrap();

        assert_eq!(database.get_stats().unwrap().total_files, 1);
    }
}

#[cfg(test)]
mod test_folded_path_index {
    use tempfile::TempDir;

    use super::*;
    use crate::{Database, FileEntry, IndexedVolume, VolumeType};

    /// Open an in-memory index with one NTFS volume mounted at `C:` and return it with the volume id.
    fn database_with_volume() -> (Database, i64) {
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("VOL1".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();
        (database, volume_id)
    }

    /// Build an entry for `full_path`, named by its last component, with an optional MFT reference.
    fn entry(volume_id: i64, full_path: &str, is_directory: bool, mft_reference: Option<u64>) -> FileEntry {
        let name = full_path.rsplit('\\').next().unwrap().to_string();
        let mut file = FileEntry::new(volume_id, name, full_path.to_string(), is_directory);
        file.mft_reference = mft_reference;
        file
    }

    /// Return every `(folded path, stored path)` row of the folded path index in table order.
    fn folded_index_rows(database: &Database) -> Vec<(String, String)> {
        let read_transaction = database.inner().begin_read().unwrap();
        let folded_table = read_transaction
            .open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)
            .unwrap();
        let mut rows = Vec::new();
        for row in folded_table.iter().unwrap() {
            let (folded_path, stored_paths) = row.unwrap();
            for stored_path in stored_paths {
                rows.push((
                    folded_path.value().to_string(),
                    stored_path.unwrap().value().to_string(),
                ));
            }
        }
        rows
    }

    /// Assert that the folded path index holds exactly one row for every stored file path.
    fn assert_folded_index_matches_files(database: &Database) {
        let mut expected: Vec<(String, String)> = database
            .get_all_files()
            .unwrap()
            .into_iter()
            .map(|file| (file.full_path.to_lowercase(), file.full_path))
            .collect();
        expected.sort();
        assert_eq!(folded_index_rows(database), expected);
    }

    /// Return the stored path the case-insensitive lookup finds for `path`.
    fn lookup(database: &Database, path: &str) -> Option<String> {
        database
            .get_file_by_path_ignoring_case(path)
            .unwrap()
            .map(|file| file.full_path)
    }

    #[test]
    fn fold_path_key_borrows_lowercase_paths_and_lowercases_the_rest() {
        assert!(matches!(fold_path_key(r"c:\media\clip.mkv"), Cow::Borrowed(_)));
        assert_eq!(fold_path_key(r"C:\Media\Clip.MKV"), r"c:\media\clip.mkv");
        assert_eq!(fold_path_key(r"C:\Ääni\ÉTÉ.flac"), r"c:\ääni\été.flac");
        assert_eq!(fold_path_key(""), "");
    }

    #[test]
    fn single_and_batch_inserts_are_indexed() {
        let (mut database, volume_id) = database_with_volume();
        database
            .insert_file(&entry(volume_id, r"C:\Media\Show", true, Some(10)))
            .unwrap();
        database
            .insert_files_batch(&[
                entry(volume_id, r"C:\Media\Show\Episode 01.mkv", false, Some(11)),
                entry(volume_id, r"C:\Media\Show\episode 02.mkv", false, None),
            ])
            .unwrap();
        database
            .insert_files_until_error(&[entry(volume_id, r"C:\Media\Show\Specials\Extra.MKV", false, None)])
            .unwrap();

        assert_folded_index_matches_files(&database);
        assert_eq!(folded_index_rows(&database).len(), 4);
        assert_eq!(
            lookup(&database, r"c:\media\show\EPISODE 01.MKV").as_deref(),
            Some(r"C:\Media\Show\Episode 01.mkv")
        );
        assert_eq!(
            lookup(&database, r"C:\MEDIA\SHOW\SPECIALS\extra.mkv").as_deref(),
            Some(r"C:\Media\Show\Specials\Extra.MKV")
        );
        assert_eq!(lookup(&database, r"C:\Media\Show\Episode 03.mkv"), None);
    }

    #[test]
    fn inserting_the_same_path_again_keeps_one_row() {
        let (mut database, volume_id) = database_with_volume();
        let file = entry(volume_id, r"C:\Media\Clip.mkv", false, Some(5));
        database.insert_file(&file).unwrap();
        database.insert_file(&file).unwrap();
        database.insert_files_batch(std::slice::from_ref(&file)).unwrap();
        database.insert_files_until_error(std::slice::from_ref(&file)).unwrap();

        assert_eq!(
            folded_index_rows(&database),
            vec![(r"c:\media\clip.mkv".to_string(), r"C:\Media\Clip.mkv".to_string())]
        );
    }

    #[test]
    fn lookup_folds_non_ascii_letters() {
        let (database, volume_id) = database_with_volume();
        database
            .insert_file(&entry(volume_id, r"C:\Musiikki\Ääni\Été.flac", false, None))
            .unwrap();

        assert_eq!(
            lookup(&database, r"c:\musiikki\ääni\ÉTÉ.FLAC").as_deref(),
            Some(r"C:\Musiikki\Ääni\Été.flac")
        );
    }

    #[test]
    fn lookup_returns_nothing_for_entries_that_differ_only_by_case() {
        let (database, volume_id) = database_with_volume();
        database
            .insert_file(&entry(volume_id, r"C:\Media\Clip.mkv", false, None))
            .unwrap();
        database
            .insert_file(&entry(volume_id, r"C:\Media\clip.mkv", false, None))
            .unwrap();

        assert_folded_index_matches_files(&database);
        assert_eq!(lookup(&database, r"C:\MEDIA\CLIP.MKV"), None);

        assert!(database.delete_file_by_path(r"C:\Media\clip.mkv").unwrap());
        assert_folded_index_matches_files(&database);
        assert_eq!(
            lookup(&database, r"C:\MEDIA\CLIP.MKV").as_deref(),
            Some(r"C:\Media\Clip.mkv")
        );
    }

    #[test]
    fn every_delete_removes_its_rows() {
        let (mut database, volume_id) = database_with_volume();
        database
            .insert_files_batch(&[
                entry(volume_id, r"C:\Media\Show", true, Some(1)),
                entry(volume_id, r"C:\Media\Show\One.mkv", false, Some(2)),
                entry(volume_id, r"C:\Media\Show\Two.mkv", false, Some(3)),
                entry(volume_id, r"C:\Media\Film.mkv", false, Some(4)),
                entry(volume_id, r"C:\Media\Stale.mkv", false, Some(5)),
                entry(volume_id, r"C:\Docs\Notes.TXT", false, Some(6)),
                entry(volume_id, r"C:\Docs\Plan.txt", false, None),
            ])
            .unwrap();
        assert_folded_index_matches_files(&database);

        assert!(database.delete_file_by_path(r"C:\Docs\Plan.txt").unwrap());
        assert_folded_index_matches_files(&database);

        assert_eq!(database.delete_files_under_path(r"C:\Media\Show").unwrap(), 3);
        assert_folded_index_matches_files(&database);

        assert_eq!(database.delete_files_by_mft_references(volume_id, &[4]).unwrap(), 1);
        assert_folded_index_matches_files(&database);

        let replacement = entry(volume_id, r"C:\Media\Renamed.mkv", false, Some(5));
        assert_eq!(
            database
                .delete_stale_mft_paths(volume_id, std::slice::from_ref(&replacement))
                .unwrap(),
            1
        );
        assert_folded_index_matches_files(&database);
        assert_eq!(lookup(&database, r"c:\media\stale.mkv"), None);

        assert_eq!(database.delete_files_for_volume(volume_id).unwrap(), 1);
        assert_eq!(folded_index_rows(&database), Vec::new());
    }

    #[test]
    fn file_and_directory_moves_follow_the_new_paths() {
        let (mut database, volume_id) = database_with_volume();
        database
            .insert_files_batch(&[
                entry(volume_id, r"C:\Media\Show", true, Some(1)),
                entry(volume_id, r"C:\Media\Show\One.mkv", false, Some(2)),
                entry(volume_id, r"C:\Media\Show\Extras\Two.mkv", false, Some(3)),
                entry(volume_id, r"C:\Media\Film.mkv", false, Some(4)),
                entry(volume_id, r"C:\Media\Clip.mkv", false, Some(5)),
            ])
            .unwrap();

        assert!(
            database
                .update_file_path(r"C:\Media\Film.mkv", r"C:\Media\Film.2020.mkv", "Film.2020.mkv")
                .unwrap()
        );
        assert_folded_index_matches_files(&database);

        assert!(
            database
                .reconcile_moved_file(r"C:\Media\Clip.mkv", r"C:\Media\CLIP.mkv", "CLIP.mkv", true, Some(5))
                .unwrap()
        );
        assert_folded_index_matches_files(&database);
        assert_eq!(
            lookup(&database, r"c:\media\clip.mkv").as_deref(),
            Some(r"C:\Media\CLIP.mkv")
        );

        assert_eq!(
            database
                .reconcile_moved_directory(r"C:\Media\Show", r"C:\Media\The Show", "The Show")
                .unwrap(),
            3
        );
        assert_folded_index_matches_files(&database);
        assert_eq!(
            lookup(&database, r"c:\media\the show\extras\two.mkv").as_deref(),
            Some(r"C:\Media\The Show\Extras\Two.mkv")
        );
        assert_eq!(lookup(&database, r"c:\media\show\one.mkv"), None);

        assert_eq!(
            database
                .rebase_files_under_path(r"C:\Media\The Show", r"C:\Media\SHOW", "SHOW")
                .unwrap(),
            3
        );
        assert_folded_index_matches_files(&database);
    }

    #[test]
    fn lookup_scans_while_the_index_is_dropped_and_recreating_rebuilds_it() {
        let (mut database, volume_id) = database_with_volume();
        database
            .insert_file(&entry(volume_id, r"C:\Media\Before.mkv", false, None))
            .unwrap();
        database.drop_secondary_file_indexes().unwrap();
        database
            .insert_files_batch(&[entry(volume_id, r"C:\Media\Ääni During.mkv", false, None)])
            .unwrap();
        assert!(database.delete_file_by_path(r"C:\Media\Before.mkv").unwrap());

        assert_eq!(
            lookup(&database, r"c:\media\ÄÄNI DURING.MKV").as_deref(),
            Some(r"C:\Media\Ääni During.mkv")
        );
        assert_eq!(lookup(&database, r"c:\media\before.mkv"), None);

        database.create_secondary_file_indexes().unwrap();
        assert_folded_index_matches_files(&database);
        assert_eq!(
            lookup(&database, r"c:\media\ÄÄNI DURING.MKV").as_deref(),
            Some(r"C:\Media\Ääni During.mkv")
        );
    }

    #[test]
    fn opening_a_database_without_the_table_builds_it() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("filefind.redb");
        {
            let database = Database::open(&path).unwrap();
            let volume_id = database
                .upsert_volume(&IndexedVolume::new("VOL1".into(), "C:".into(), VolumeType::Ntfs))
                .unwrap();
            database
                .insert_file(&entry(volume_id, r"C:\Media\Clip.mkv", false, Some(7)))
                .unwrap();
            let write_transaction = database.inner().begin_write().unwrap();
            assert!(
                write_transaction
                    .delete_multimap_table(FILES_BY_FOLDED_PATH_TABLE)
                    .unwrap()
            );
            write_transaction.commit().unwrap();
            assert_eq!(
                database.missing_secondary_file_indexes().unwrap(),
                vec![SECONDARY_FOLDED_PATH_INDEX_NAME]
            );
        }

        let reopened = Database::open(&path).unwrap();
        assert_eq!(reopened.missing_secondary_file_indexes().unwrap(), Vec::<&str>::new());
        assert_folded_index_matches_files(&reopened);
        assert_eq!(
            lookup(&reopened, r"c:\media\clip.mkv").as_deref(),
            Some(r"C:\Media\Clip.mkv")
        );
        assert_eq!(
            reopened.get_path_by_mft_reference(1, 7).unwrap().as_deref(),
            Some(r"C:\Media\Clip.mkv")
        );
    }
}

#[cfg(all(test, feature = "legacy-sqlite-import"))]
mod test_legacy_sqlite_import {
    use cli_tools_db::legacy_sqlite::rusqlite::Connection;
    use tempfile::TempDir;

    use crate::{Database, index_queue};

    #[test]
    fn imports_volumes_files_and_pending_changes_from_sibling_filefind_db() {
        let directory = TempDir::new().unwrap();
        let legacy_path = directory.path().join("filefind.db");
        let redb_path = directory.path().join("filefind.redb");

        {
            let connection = Connection::open(&legacy_path).unwrap();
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
                        full_path TEXT NOT NULL UNIQUE,
                        is_directory INTEGER NOT NULL,
                        size INTEGER NOT NULL DEFAULT 0,
                        created_time INTEGER,
                        modified_time INTEGER,
                        mft_reference INTEGER
                    );
                    CREATE TABLE pending_path_changes (
                        id INTEGER PRIMARY KEY,
                        batch_id INTEGER NOT NULL,
                        batch_kind TEXT NOT NULL,
                        change_kind TEXT NOT NULL,
                        from_path TEXT NOT NULL,
                        to_path TEXT,
                        is_directory INTEGER NOT NULL,
                        created_time INTEGER NOT NULL
                    );
                    INSERT INTO volumes (id, serial_number, label, mount_point, volume_type, last_usn, is_online)
                    VALUES (5, 'SER-1', 'Data', '/data', 'local', 1234, 1);
                    INSERT INTO files (id, volume_id, name, full_path, is_directory, size, mft_reference)
                    VALUES (10, 5, 'hello.txt', '/data/hello.txt', 0, 512, 77);
                    INSERT INTO pending_path_changes (id, batch_id, batch_kind, change_kind, from_path, to_path, is_directory, created_time)
                    VALUES (1, 3, 'sequential', 'moved', '/data/hello.txt', '/data/world.txt', 0, 1700000000);
                    ",
                )
                .unwrap();
        }

        let database = Database::open(&redb_path).unwrap();
        let volumes = database.get_all_volumes().unwrap();
        assert_eq!(volumes.len(), 1);
        assert_eq!(volumes[0].id, Some(5));
        assert_eq!(volumes[0].serial_number, "SER-1");
        assert_eq!(volumes[0].last_usn, Some(1234));

        let file = database.get_file_by_path("/data/hello.txt").unwrap().unwrap();
        assert_eq!(file.id, Some(10));
        assert_eq!(file.size, 512);
        assert_eq!(file.mft_reference, Some(77));
        assert_eq!(
            database.get_path_by_mft_reference(5, 77).unwrap().as_deref(),
            Some("/data/hello.txt")
        );
        assert!(index_queue::has_pending(&database).unwrap());
        assert_eq!(index_queue::pending_count(&database).unwrap(), 1);
        assert!(legacy_path.is_file(), "legacy SQLite file must remain untouched");
    }

    #[test]
    fn opening_existing_sqlite_override_path_redirects_to_sibling_redb_and_preserves_wal_data() {
        let directory = TempDir::new().unwrap();
        let legacy_path = directory.path().join("custom.db");
        let sibling_redb = directory.path().join("custom.redb");
        let unrelated_default = directory.path().join("filefind.db");

        {
            let connection = Connection::open(&legacy_path).unwrap();
            connection
                .execute_batch(
                    r"
                    PRAGMA journal_mode = WAL;
                    PRAGMA wal_autocheckpoint = 0;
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
                        full_path TEXT NOT NULL UNIQUE,
                        is_directory INTEGER NOT NULL,
                        size INTEGER NOT NULL DEFAULT 0,
                        created_time INTEGER,
                        modified_time INTEGER,
                        mft_reference INTEGER
                    );
                    INSERT INTO volumes (id, serial_number, label, mount_point, volume_type, is_online)
                    VALUES (1, 'CUSTOM-VOL', 'Custom', '/custom', 'local', 1);
                    INSERT INTO files (id, volume_id, name, full_path, is_directory, size)
                    VALUES (1, 1, 'wal.txt', '/custom/wal.txt', 0, 42);
                    ",
                )
                .unwrap();

            let unrelated = Connection::open(&unrelated_default).unwrap();
            unrelated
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
                        full_path TEXT NOT NULL UNIQUE,
                        is_directory INTEGER NOT NULL,
                        size INTEGER NOT NULL DEFAULT 0,
                        created_time INTEGER,
                        modified_time INTEGER,
                        mft_reference INTEGER
                    );
                    INSERT INTO volumes (id, serial_number, label, mount_point, volume_type, is_online)
                    VALUES (9, 'UNRELATED', 'Other', '/other', 'local', 1);
                    INSERT INTO files (id, volume_id, name, full_path, is_directory, size)
                    VALUES (9, 9, 'other.txt', '/other/other.txt', 0, 1);
                    ",
                )
                .unwrap();

            let database = Database::open(&legacy_path).unwrap();
            assert!(sibling_redb.is_file());
            assert!(database.get_file_by_path("/custom/wal.txt").unwrap().is_some());
            assert!(database.get_file_by_path("/other/other.txt").unwrap().is_none());
            drop(database);

            let reopened = Database::open(&legacy_path).unwrap();
            assert!(reopened.get_file_by_path("/custom/wal.txt").unwrap().is_some());
        }
    }
}

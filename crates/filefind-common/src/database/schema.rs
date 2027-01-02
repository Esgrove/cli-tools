//! Versioned `redb` schema for the filefind index database.
//!
//! The schema is tracked as a `cli-tools-db` migration component,
//! so tools outside filefind that update the index share the same schema version checks.

use std::borrow::Cow;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cli_tools_common::{system_time_to_unix_seconds, unix_now_seconds};
use cli_tools_db::locks::is_process_alive;
use cli_tools_db::store;
use cli_tools_db::{PostcardValue, StoredValue};
use redb::{
    Database as RedbDatabase, MultimapTableDefinition, MultimapTableHandle, ReadableDatabase, ReadableMultimapTable,
    ReadableTable, TableDefinition, TypeName, Value, WriteTransaction,
};
use serde::{Deserialize, Serialize};

use crate::types::{FileEntry, IndexedVolume, VolumeType};

/// Migration component name of the index schema in the `schema_versions` table.
pub const INDEX_SCHEMA_COMPONENT: &str = "filefind_index";

/// Current version of the index schema.
pub const INDEX_SCHEMA_VERSION: u64 = 3;

/// Meta key storing the next monotonic volume identifier.
pub(super) const META_NEXT_VOLUME_ID: &str = "next_volume_id";

/// Meta key storing the next monotonic file identifier.
pub(super) const META_NEXT_FILE_ID: &str = "next_file_id";

/// Meta key storing the next monotonic pending batch identifier.
pub(super) const META_NEXT_BATCH_ID: &str = "next_batch_id";

/// Meta key storing the monotonic durable revision counter incremented on query-visible writes.
pub(super) const META_INDEX_REVISION: &str = "index_revision";

/// Meta key storing the Unix time when the secondary file indexes were dropped, or `0` while they are active.
pub(super) const META_SECONDARY_INDEXES_DROPPED: &str = "secondary_indexes_dropped";

/// Meta key storing the id of the process whose scan dropped the secondary file indexes.
pub(super) const META_SECONDARY_INDEXES_OWNER: &str = "secondary_indexes_owner";

/// Seconds after which dropped indexes are rebuilt even when a process with the id of the scan runs,
/// since the operating system reuses the ids of processes that are gone.
const SECONDARY_INDEXES_OWNER_SECONDS: i64 = 3600;

/// Name reported for the secondary MFT lookup table when dropped.
pub(super) const SECONDARY_MFT_INDEX_NAME: &str = "filefind_files_by_mft";

/// Name reported for the secondary folded path lookup table when dropped or absent.
pub(super) const SECONDARY_FOLDED_PATH_INDEX_NAME: &str = "filefind_files_by_folded_path";

/// Default `redb` filefind index filename stored in the local data directory.
pub const DEFAULT_DATABASE_FILENAME: &str = "filefind.redb";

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
///
/// Every batch is queued here.
/// A reader of schema version 1 cannot decode [`StoredPendingChange::Created`] and does not know this table,
/// so the batches wait for a reader that understands them.
pub const PENDING_PATH_CHANGES_TABLE: TableDefinition<'_, u64, PostcardValue<StoredPendingBatch>> =
    TableDefinition::new("filefind_pending_path_changes_2");

/// Batches queued by tools of schema version 1, with batch ids from the same sequence.
pub const PENDING_PATH_CHANGES_V1_TABLE: TableDefinition<'_, u64, PostcardValue<StoredPendingBatch>> =
    TableDefinition::new("filefind_pending_path_changes");

/// The queue tables in the order of their versions, with the batches as stored bytes.
///
/// A newer tool can queue a batch that this version cannot decode, and a damaged file can hold one.
/// Decoding through [`PostcardValue`] would panic, so readers go through [`decode_pending_batch`].
pub const RAW_PENDING_TABLES: [TableDefinition<'_, u64, RawPendingBatch>; 2] = [
    TableDefinition::new("filefind_pending_path_changes"),
    TableDefinition::new("filefind_pending_path_changes_2"),
];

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
pub struct StoredFile {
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

/// The stored bytes of a [`StoredPendingBatch`], for a table that is read without decoding its values.
#[derive(Debug)]
pub struct RawPendingBatch;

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
    /// A file or directory created or overwritten at `path`.
    Created {
        /// Absolute path of the new entry.
        path: String,
        /// Whether the entry is a directory.
        is_directory: bool,
        /// Size in bytes.
        size: u64,
        /// Optional modification time as seconds since the Unix epoch.
        modified_time: Option<i64>,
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
            last_scan_time: volume.last_scan_time.map(system_time_to_unix_seconds),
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
            created_time: entry.created_time.map(system_time_to_unix_seconds),
            modified_time: entry.modified_time.map(system_time_to_unix_seconds),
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

impl Value for RawPendingBatch {
    type SelfType<'a>
        = &'a [u8]
    where
        Self: 'a;

    type AsBytes<'a>
        = &'a [u8]
    where
        Self: 'a;

    fn fixed_width() -> Option<usize> {
        None
    }

    fn from_bytes<'a>(data: &'a [u8]) -> Self::SelfType<'a>
    where
        Self: 'a,
    {
        data
    }

    fn as_bytes<'a, 'b: 'a>(value: &'a Self::SelfType<'b>) -> Self::AsBytes<'a>
    where
        Self: 'b,
    {
        value
    }

    fn type_name() -> TypeName {
        TypeName::new(StoredPendingBatch::TYPE_NAME)
    }
}

/// Decode the stored bytes of a queued batch.
///
/// # Errors
/// Returns an error when the bytes are not a batch that this version knows.
pub(super) fn decode_pending_batch(bytes: &[u8]) -> Result<StoredPendingBatch> {
    postcard::from_bytes(bytes).context("Failed to decode a batch of queued index changes")
}

/// Initialize the index schema and restore missing secondary indexes.
///
/// # Errors
/// Returns an error if the schema migration or secondary index rebuild fails.
pub(super) fn initialize_schema(database: &RedbDatabase) -> Result<()> {
    store::migrate_component(
        database,
        INDEX_SCHEMA_COMPONENT,
        INDEX_SCHEMA_VERSION,
        |write_transaction, from_version| {
            if from_version < 1 {
                create_version_1(write_transaction)?;
            }
            if from_version < 2 {
                let _ = write_transaction
                    .open_table(PENDING_PATH_CHANGES_TABLE)
                    .context("Failed to create pending path changes table")?;
            }
            if (1..3).contains(&from_version) && secondary_indexes_active_in_write(write_transaction)? {
                // Versions 1 and 2 stored a path without uppercase letters under the path itself,
                // also when it held a titlecase letter that lowercasing changes.
                let mut folded_entries = Vec::new();
                {
                    let files_table = write_transaction.open_table(FILES_TABLE)?;
                    for row in files_table.iter()? {
                        let (path_guard, _) = row?;
                        let full_path = path_guard.value();
                        folded_entries.push((fold_path_key(full_path).into_owned(), full_path.to_string()));
                    }
                }
                write_folded_path_index(write_transaction, folded_entries)?;
            }
            Ok(())
        },
    )?;

    // A clean scan that stopped while its secondary indexes were dropped leaves them missing, so an open restores them.
    // While that scan runs it rebuilds them itself, and a rebuild here would hold up both.
    if !missing_secondary_file_indexes(database)?.is_empty() && !is_index_owner_alive(database)? {
        create_secondary_file_indexes(database)?;
    }

    Ok(())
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

        let _ = write_transaction.delete_multimap_table(FILES_BY_MFT_TABLE)?;
        {
            let mut mft_table = write_transaction
                .open_multimap_table(FILES_BY_MFT_TABLE)
                .context("Failed to recreate secondary MFT index table")?;
            for ((volume_id, mft_reference), full_path) in &mft_entries {
                mft_table.insert((*volume_id, *mft_reference), full_path.as_str())?;
            }
        }

        write_folded_path_index(&write_transaction, folded_entries)?;
        {
            let mut meta_table = write_transaction
                .open_table(META_TABLE)
                .context("Failed to open metadata table")?;
            meta_table.insert(META_SECONDARY_INDEXES_DROPPED, 0)?;
            let _ = meta_table.remove(META_SECONDARY_INDEXES_OWNER)?;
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
        meta_table.insert(META_SECONDARY_INDEXES_DROPPED, unix_now_seconds())?;
        meta_table.insert(META_SECONDARY_INDEXES_OWNER, i64::from(std::process::id()))?;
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
/// A path that lowercasing leaves as it is gets returned without a copy.
pub(super) fn fold_path_key(path: &str) -> Cow<'_, str> {
    let is_lowercase = path
        .chars()
        .all(|character| character.to_lowercase().eq(std::iter::once(character)));
    if is_lowercase {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(path.to_lowercase())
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

/// Convert seconds since the Unix epoch to a [`SystemTime`], returning `None` for negative timestamps.
pub fn unix_to_system_time(timestamp: i64) -> Option<SystemTime> {
    u64::try_from(timestamp)
        .ok()
        .map(|seconds| UNIX_EPOCH + Duration::from_secs(seconds))
}

/// Whether the process that recently dropped the secondary file indexes still runs, so its scan rebuilds them.
fn is_index_owner_alive(database: &RedbDatabase) -> Result<bool> {
    let read_transaction = database
        .begin_read()
        .context("Failed to begin reading the owner of the dropped indexes")?;
    let meta_table = read_transaction
        .open_table(META_TABLE)
        .context("Failed to open metadata table")?;
    let dropped_at = meta_table
        .get(META_SECONDARY_INDEXES_DROPPED)?
        .map_or(0, |guard| guard.value());
    if unix_now_seconds().saturating_sub(dropped_at) > SECONDARY_INDEXES_OWNER_SECONDS {
        return Ok(false);
    }
    let owner = meta_table.get(META_SECONDARY_INDEXES_OWNER)?.map(|guard| guard.value());
    Ok(owner
        .and_then(|owner| u32::try_from(owner).ok())
        .is_some_and(is_process_alive))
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
        .open_table(PENDING_PATH_CHANGES_V1_TABLE)
        .context("Failed to create the version 1 pending path changes table")?;
    Ok(())
}

/// Replace the folded path index with `folded_entries`, the pairs of folded and stored path of every file.
fn write_folded_path_index(
    write_transaction: &WriteTransaction,
    mut folded_entries: Vec<(String, String)>,
) -> Result<()> {
    folded_entries.sort_unstable();
    let _ = write_transaction.delete_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
    let mut folded_table = write_transaction
        .open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)
        .context("Failed to recreate secondary folded path index table")?;
    for (folded_path, full_path) in &folded_entries {
        folded_table.insert(folded_path.as_str(), full_path.as_str())?;
    }
    Ok(())
}

#[cfg(test)]
mod test_secondary_file_indexes {
    use tempfile::TempDir;

    use crate::{Database, FileEntry, IndexedVolume, VolumeType};

    /// A process id that no process has.
    const MISSING_PROCESS: i64 = u32::MAX as i64;

    /// Store `value` under `key` in the metadata of `database`.
    fn set_meta(database: &Database, key: &str, value: i64) {
        let transaction = database.inner().begin_write().unwrap();
        transaction
            .open_table(super::META_TABLE)
            .unwrap()
            .insert(key, value)
            .unwrap();
        transaction.commit().unwrap();
    }

    #[test]
    fn a_reused_process_id_does_not_keep_the_indexes_dropped() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("filefind.redb");
        let database = Database::open(&path).unwrap();
        database.drop_secondary_file_indexes().unwrap();
        // The stored id is the one of this process, as when another program got the id of the scan.
        set_meta(&database, super::META_SECONDARY_INDEXES_DROPPED, 1);
        drop(database);

        let reopened = Database::open(&path).unwrap();
        assert_eq!(reopened.missing_secondary_file_indexes().unwrap(), Vec::<&str>::new());
    }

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

            // The scan that dropped them runs in this process, so another open leaves them alone.
            let during_scan = Database::open(&path).unwrap();
            assert_eq!(during_scan.missing_secondary_file_indexes().unwrap().len(), 2);
            let found = during_scan.get_file_by_path_ignoring_case("/DATA/A.txt").unwrap();
            assert_eq!(found.unwrap().full_path, "/data/a.txt");

            set_meta(&database, super::META_SECONDARY_INDEXES_OWNER, MISSING_PROCESS);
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
    fn fold_path_key_folds_titlecase_letters() {
        assert_eq!(fold_path_key(r"c:\media\ǅ.mkv"), r"c:\media\ǆ.mkv");
        assert_eq!(fold_path_key(r"C:\Media\ǅ.mkv"), r"c:\media\ǆ.mkv");
        assert!(matches!(fold_path_key(r"c:\media\ǆ.mkv"), Cow::Borrowed(_)));
    }

    #[test]
    fn lookup_finds_a_titlecase_letter_with_and_without_an_uppercase_one() {
        let (database, volume_id) = database_with_volume();
        database
            .insert_file(&entry(volume_id, r"c:\media\ǅ.mkv", false, None))
            .unwrap();

        for spelling in [
            r"c:\media\ǅ.mkv",
            r"C:\Media\ǅ.mkv",
            r"c:\media\ǆ.mkv",
            r"c:\media\Ǆ.mkv",
        ] {
            assert_eq!(
                lookup(&database, spelling).as_deref(),
                Some(r"c:\media\ǅ.mkv"),
                "{spelling}"
            );
        }
    }

    #[test]
    fn opening_an_index_of_version_2_rebuilds_its_keys() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("index.redb");
        let stored_path = r"c:\media\ǅ.mkv";
        let database = Database::open(&path).unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("VOL1".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();
        database
            .insert_file(&entry(volume_id, stored_path, false, Some(7)))
            .unwrap();
        // Version 2 stored a path without an uppercase letter under the path itself.
        let write_transaction = database.inner().begin_write().unwrap();
        {
            let mut folded_table = write_transaction
                .open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)
                .unwrap();
            folded_table
                .remove(fold_path_key(stored_path).as_ref(), stored_path)
                .unwrap();
            folded_table.insert(stored_path, stored_path).unwrap();
            let versions: TableDefinition<'_, &str, u64> = TableDefinition::new("schema_versions");
            write_transaction
                .open_table(versions)
                .unwrap()
                .insert(INDEX_SCHEMA_COMPONENT, 2)
                .unwrap();
        }
        write_transaction.commit().unwrap();
        drop(database);

        let reopened = Database::open(&path).unwrap();

        assert_folded_index_matches_files(&reopened);
        assert_eq!(lookup(&reopened, r"C:\Media\ǅ.mkv").as_deref(), Some(stored_path));
        assert_eq!(
            reopened.get_path_by_mft_reference(volume_id, 7).unwrap().as_deref(),
            Some(stored_path)
        );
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

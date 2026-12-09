//! Shared `redb`-backed cache for video analysis results and file content hashes.
//!
//! All media tools (`vconvert`, `dupefind`, `vstats`, `vres`, `thumbs`) share the `scanned_files`
//! and `file_hashes` tables inside the unified `cli-tools.redb` database.
//! Files already probed or hashed by one tool are reused immediately by every other tool
//! as long as their file size and modification timestamp remain unchanged.

pub mod pending_files;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cli_tools_common::PathChange;
#[cfg(feature = "legacy-sqlite-import")]
use cli_tools_db::legacy_sqlite;
use cli_tools_db::store;
use cli_tools_db::{PostcardValue, StoredValue};
use redb::{
    Database, ReadOnlyDatabase, ReadTransaction, ReadableDatabase, ReadableTable, ReadableTableMetadata,
    TableDefinition, TableHandle, WriteTransaction,
};
use serde::{Deserialize, Serialize};

use crate::Resolution;
use crate::file_hash::{FileFingerprint, fingerprint_file};
use crate::video_info::VideoInfo;

pub use self::pending_files::{
    LEGACY_VCONVERT_DB, NEXT_ID_KEY, PENDING_COMPONENT, PENDING_META_TABLE, PENDING_SCHEMA_VERSION, PendingAction,
    StoredPendingFile, allocate_next_id, decode_pending, encode_pending, ensure_pending_files_schema,
};

/// Schema migration component name for the media scan and hash cache.
const COMPONENT_NAME: &str = "media_cache";
/// Current schema version for `scanned_files` and `file_hashes` in `redb`.
const SCHEMA_VERSION: u64 = 1;

/// Shared `redb` table mapping file path strings to cached video probe metadata.
pub const SCANNED_FILES_TABLE: TableDefinition<&str, PostcardValue<ScannedFileRecord>> =
    TableDefinition::new("scanned_files");
/// Shared `redb` table mapping file path strings to cached BLAKE3 hashes.
pub const FILE_HASHES_TABLE: TableDefinition<&str, PostcardValue<FileHashRecord>> = TableDefinition::new("file_hashes");
/// Shared `redb` table keyspace for `vconvert`'s pending queue, kept in sync on moves and removals.
pub const PENDING_FILES_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("pending_files");

/// Summary counts and disk size of the shared media cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Number of entries currently in `scanned_files`.
    pub scanned_files_count: u64,
    /// Number of entries currently in `file_hashes`.
    pub file_hashes_count: u64,
    /// Database file size in bytes (zero for in-memory databases).
    pub database_size_bytes: u64,
}

/// A cached BLAKE3 hash and the file metadata used to determine whether it is still valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedFileHash {
    /// File size when the hash was calculated.
    pub size_bytes: u64,
    /// File modification time as nanoseconds since the Unix epoch.
    pub modified_time_ns: i64,
    /// Lowercase hexadecimal BLAKE3 hash.
    pub blake3_hash: String,
}

/// An entry from the `scanned_files` cache with non-optional fields matching the database record.
#[derive(Debug, Clone, Default)]
pub struct CachedVideoInfo {
    /// File size in bytes (used with `modified_time_ns` to detect file changes).
    pub size_bytes: u64,
    /// Video codec name.
    pub codec: String,
    /// Video bitrate in kbps.
    pub bitrate_kbps: u64,
    /// Duration in seconds.
    pub duration: f64,
    /// Displayed video width in pixels (after applying stream rotation).
    pub width: u32,
    /// Displayed video height in pixels (after applying stream rotation).
    pub height: u32,
    /// Raw coded video width before rotation (0 when not recorded).
    pub coded_width: u32,
    /// Raw coded video height before rotation (0 when not recorded).
    pub coded_height: u32,
    /// Stream rotation in degrees (0, 90, 180, or 270).
    pub rotation: i32,
    /// Video frames per second.
    pub frames_per_second: f64,
    /// Per-channel video bit depth, for example 8 or 10, or 0 when unknown.
    pub bit_depth: u8,
    /// File modification time as nanoseconds since the Unix epoch, zero when not recorded.
    pub modified_time_ns: i64,
}

/// Persisted `redb` value stored under `scanned_files`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScannedFileRecord {
    /// File size in bytes.
    pub size_bytes: u64,
    /// Video codec name.
    pub codec: String,
    /// Video bitrate in kbps.
    pub bitrate_kbps: u64,
    /// Duration in seconds.
    pub duration: f64,
    /// Displayed video width in pixels.
    pub width: u32,
    /// Displayed video height in pixels.
    pub height: u32,
    /// Raw coded video width before rotation.
    pub coded_width: u32,
    /// Raw coded video height before rotation.
    pub coded_height: u32,
    /// Stream rotation in degrees.
    pub rotation: i32,
    /// Video frames per second.
    pub frames_per_second: f64,
    /// Per-channel video bit depth.
    pub bit_depth: u8,
    /// Unix timestamp (seconds) when the file was scanned.
    pub scanned_time: i64,
    /// File modification time as nanoseconds since the Unix epoch.
    pub modified_time_ns: i64,
}

/// Persisted `redb` value stored under `file_hashes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHashRecord {
    /// File size in bytes.
    pub size_bytes: u64,
    /// File modification time as nanoseconds since the Unix epoch.
    pub modified_time_ns: i64,
    /// Lowercase hexadecimal BLAKE3 hash.
    pub blake3_hash: String,
    /// Unix timestamp (seconds) when the hash was computed.
    pub hashed_time: i64,
}

/// Read/write or read-only handle to the shared `scanned_files` and `file_hashes` tables in `cli-tools.redb`.
pub struct ScanCache {
    backend: CacheBackend,
    db_path: Option<PathBuf>,
}

/// Backing `redb` handle supporting both read-write and read-only opens.
enum CacheBackend {
    ReadWrite(Database),
    ReadOnly(ReadOnlyDatabase),
}

impl CachedFileHash {
    /// Return whether this hash still describes a file with the given metadata.
    #[must_use]
    pub const fn is_current(&self, size_bytes: u64, modified_time_ns: i64) -> bool {
        self.size_bytes == size_bytes && self.modified_time_ns == modified_time_ns
    }
}

impl CachedVideoInfo {
    /// Return whether this entry still describes the file with the given fingerprint.
    ///
    /// A file replaced by another of the same size has a new modification time,
    /// and an entry stored without a modification time is never current.
    #[must_use]
    pub const fn is_current(&self, fingerprint: &FileFingerprint) -> bool {
        self.modified_time_ns != 0
            && self.size_bytes == fingerprint.size_bytes
            && self.modified_time_ns == fingerprint.modified_time_ns
    }

    /// Return whether this cached entry carries complete video metadata usable by `vconvert`.
    #[must_use]
    pub fn has_complete_video_metadata(&self) -> bool {
        !self.codec.is_empty()
            && self.bitrate_kbps > 0
            && self.duration > 0.0
            && self.width > 0
            && self.height > 0
            && self.bit_depth >= 8
            && (1.0..=240.0).contains(&self.frames_per_second)
    }

    /// Convert to the shared [`VideoInfo`] type used by the rest of the library.
    #[must_use]
    pub fn to_video_info(&self) -> VideoInfo {
        let display_resolution = if self.width > 0 && self.height > 0 {
            Resolution::from_options(Some(self.width), Some(self.height))
        } else {
            None
        };
        let coded_resolution = if self.coded_width > 0 && self.coded_height > 0 {
            Resolution::from_options(Some(self.coded_width), Some(self.coded_height))
        } else {
            display_resolution
        };
        VideoInfo {
            size_bytes: Some(self.size_bytes),
            resolution: display_resolution,
            coded_resolution,
            rotation: (self.rotation != 0).then_some(self.rotation),
            duration: (self.duration > 0.0).then_some(self.duration),
            codec: (!self.codec.is_empty()).then(|| self.codec.clone()),
            bitrate_kbps: (self.bitrate_kbps > 0).then_some(self.bitrate_kbps),
            frames_per_second: (self.frames_per_second > 0.0).then_some(self.frames_per_second),
            bit_depth: (self.bit_depth > 0).then_some(self.bit_depth),
        }
    }
}

impl StoredValue for ScannedFileRecord {
    const TYPE_NAME: &'static str = "cli_tools_media::ScannedFileRecord";
}

impl ScannedFileRecord {
    /// Convert a persisted record into [`CachedVideoInfo`], defaulting zero coded dimensions to display size.
    #[must_use]
    pub fn into_cached_video_info(self) -> CachedVideoInfo {
        let coded_width = if self.coded_width > 0 {
            self.coded_width
        } else {
            self.width
        };
        let coded_height = if self.coded_height > 0 {
            self.coded_height
        } else {
            self.height
        };
        CachedVideoInfo {
            size_bytes: self.size_bytes,
            codec: self.codec,
            bitrate_kbps: self.bitrate_kbps,
            duration: self.duration,
            width: self.width,
            height: self.height,
            coded_width,
            coded_height,
            rotation: self.rotation,
            frames_per_second: self.frames_per_second,
            bit_depth: self.bit_depth,
            modified_time_ns: self.modified_time_ns,
        }
    }
}

impl StoredValue for FileHashRecord {
    const TYPE_NAME: &'static str = "cli_tools_media::FileHashRecord";
}

impl ScanCache {
    /// Open (or create) the shared cache inside the default `cli-tools.redb`.
    ///
    /// On first initialization, imports any existing `scanned_files`, `file_hashes`,
    /// and `pending_files` rows from sibling legacy `cli-tools.db` or `vconvert.db`
    /// without modifying the legacy files.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or initialized.
    pub fn open() -> Result<Self> {
        let path = store::database_path()?;
        Self::open_at(&path)
    }

    /// Open (or create) the shared cache inside the default `cli-tools.redb`,
    /// returning `Ok(None)` only when the unified database is explicitly disabled.
    ///
    /// Propagates real open, format, and quiescent cutover errors instead of hiding them.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened, migrated, or verified.
    pub fn open_default_optional() -> Result<Option<Self>> {
        match store::optional_database_path()? {
            store::OptionalDatabasePath::Path(path) => Self::open_at(&path).map(Some),
            store::OptionalDatabasePath::Disabled => Ok(None),
        }
    }

    /// Open (or create) the cache database at a specific path.
    ///
    /// Ensures both the shared media cache and `vconvert`'s `pending_files` table are initialized
    /// and migrated from authoritative legacy `SQLite` sources before returning.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or initialized.
    pub fn open_at(path: &Path) -> Result<Self> {
        let resolved = store::resolve_unified_database_paths(path, &[LEGACY_VCONVERT_DB])?;
        if !resolved.destination.exists() && !resolved.legacy_sources.is_empty() {
            cli_tools_db::locks::ensure_no_active_legacy_workers(&resolved.legacy_sources)?;
        }
        let database = store::open_at(&resolved.destination)?;
        #[cfg(feature = "legacy-sqlite-import")]
        let legacy_paths = resolved.legacy_sources;
        #[cfg(not(feature = "legacy-sqlite-import"))]
        let legacy_paths: Vec<PathBuf> = Vec::new();
        ensure_schema(&database, &legacy_paths)?;
        ensure_pending_files_schema(&database, &legacy_paths)?;
        Ok(Self {
            backend: CacheBackend::ReadWrite(database),
            db_path: Some(resolved.destination),
        })
    }

    /// Open an in-memory cache database for testing.
    ///
    /// # Errors
    /// Returns an error if the in-memory database cannot be created.
    pub fn open_in_memory() -> Result<Self> {
        let database = store::open_in_memory()?;
        ensure_schema(&database, &[])?;
        ensure_pending_files_schema(&database, &[])?;
        Ok(Self {
            backend: CacheBackend::ReadWrite(database),
            db_path: None,
        })
    }

    /// Open the default `cli-tools.redb` in read-only mode, returning `Ok(None)` if it does not exist yet.
    ///
    /// # Errors
    /// Returns an error if an existing database cannot be opened.
    pub fn open_read_only() -> Result<Option<Self>> {
        let path = store::database_path()?;
        Self::open_read_only_at(&path)
    }

    /// Open a cache database at `path` in read-only mode, returning `Ok(None)` if `path` does not exist.
    ///
    /// # Errors
    /// Returns an error if an existing database cannot be opened.
    pub fn open_read_only_at(path: &Path) -> Result<Option<Self>> {
        let resolved = store::resolve_unified_database_paths(path, &[LEGACY_VCONVERT_DB])?;
        let Some(database) = store::open_read_only_at(&resolved.destination)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            backend: CacheBackend::ReadOnly(database),
            db_path: Some(resolved.destination),
        }))
    }

    /// Load every cached video entry into a `HashMap` keyed by full path string.
    ///
    /// # Errors
    /// Returns an error if the database query fails.
    pub fn get_all(&self) -> Result<HashMap<String, CachedVideoInfo>> {
        let read_txn = self.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, SCANNED_FILES_TABLE)? else {
            return Ok(HashMap::new());
        };
        let mut entries = HashMap::with_capacity(usize::try_from(table.len().unwrap_or(0)).unwrap_or(0));
        for entry in table.iter().context("Failed to iterate scanned_files")? {
            let (key, value) = entry.context("Failed to read scanned_files entry")?;
            entries.insert(key.value().to_string(), value.value().into_cached_video_info());
        }
        Ok(entries)
    }

    /// Load every cached BLAKE3 hash into a `HashMap` keyed by full path string.
    ///
    /// # Errors
    /// Returns an error if the database query fails.
    pub fn get_all_hashes(&self) -> Result<HashMap<String, CachedFileHash>> {
        let read_txn = self.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, FILE_HASHES_TABLE)? else {
            return Ok(HashMap::new());
        };
        let mut entries = HashMap::with_capacity(usize::try_from(table.len().unwrap_or(0)).unwrap_or(0));
        for entry in table.iter().context("Failed to iterate file_hashes")? {
            let (key, value) = entry.context("Failed to read file_hashes entry")?;
            let record = value.value();
            entries.insert(
                key.value().to_string(),
                CachedFileHash {
                    size_bytes: record.size_bytes,
                    modified_time_ns: record.modified_time_ns,
                    blake3_hash: record.blake3_hash,
                },
            );
        }
        Ok(entries)
    }

    /// Insert or update multiple cached BLAKE3 hashes in a single write transaction.
    ///
    /// Returns the number of entries written.
    ///
    /// # Errors
    /// Returns an error if the transaction cannot be started or committed.
    pub fn batch_upsert_hashes(&mut self, entries: &[(&Path, &CachedFileHash)]) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }

        let now = unix_now_secs();
        let database = self.require_writable()?;
        let write_txn = database
            .begin_write()
            .context("Failed to begin file_hashes write transaction")?;
        let mut count = 0;
        {
            let mut table = write_txn
                .open_table(FILE_HASHES_TABLE)
                .context("Failed to open file_hashes table")?;
            for &(path, hash) in entries {
                let Some(path_str) = path.to_str() else {
                    continue;
                };
                let record = FileHashRecord {
                    size_bytes: hash.size_bytes,
                    modified_time_ns: hash.modified_time_ns,
                    blake3_hash: hash.blake3_hash.clone(),
                    hashed_time: now,
                };
                table.insert(path_str, &record).context("Failed to upsert file hash")?;
                count += 1;
            }
        }
        write_txn.commit().context("Failed to commit file_hashes transaction")?;
        Ok(count)
    }

    /// Insert or update multiple scanned file entries in a single write transaction.
    ///
    /// All filesystem `fingerprint_file` calls happen before opening the write transaction
    /// so slow or network drives never hold the database write lock.
    ///
    /// # Errors
    /// Returns an error if the transaction cannot be started or committed.
    pub fn batch_upsert(&mut self, entries: &[(&Path, &VideoInfo)]) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let prepared: Vec<(&Path, &VideoInfo, i64)> = entries
            .iter()
            .filter_map(|(path, info)| {
                let _ = path.to_str()?;
                let _ = info.size_bytes?;
                let modified_time_ns = fingerprint_file(path).map_or(0, |fp| fp.modified_time_ns);
                Some((*path, *info, modified_time_ns))
            })
            .collect();
        self.write_scanned_entries(&prepared)
    }

    /// Insert or update multiple scanned entries using pre-probe fingerprints captured before ffprobe ran.
    ///
    /// This avoids both filesystem I/O inside the transaction and post-probe mtime races.
    ///
    /// # Errors
    /// Returns an error if the transaction cannot be started or committed.
    pub fn batch_upsert_with_fingerprints(
        &mut self,
        entries: &[(&Path, &VideoInfo, FileFingerprint)],
    ) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let prepared: Vec<(&Path, &VideoInfo, i64)> = entries
            .iter()
            .filter_map(|(path, info, fingerprint)| {
                let _ = path.to_str()?;
                let _ = info.size_bytes?;
                Some((*path, *info, fingerprint.modified_time_ns))
            })
            .collect();
        self.write_scanned_entries(&prepared)
    }

    /// Update cached path keys after a file is renamed or moved on disk.
    ///
    /// Keeps `scanned_files`, `file_hashes`, and `pending_files` (when present) synchronized.
    ///
    /// # Errors
    /// Returns an error if the update transaction fails.
    pub fn move_cached_path(&mut self, old_path: &Path, new_path: &Path) -> Result<()> {
        self.move_cached_paths(&[(old_path.to_path_buf(), new_path.to_path_buf())])
    }

    /// Update the cached path keys of several renamed or moved files, given as `(old, new)` pairs, in one transaction.
    ///
    /// The moves apply in order, so a later move may start from the new path of an earlier one.
    /// Pairs with a non-UTF-8 path, or with the same old and new path, are skipped.
    ///
    /// # Errors
    /// Returns an error if the update transaction fails. No move is applied then.
    pub fn move_cached_paths(&mut self, moves: &[(PathBuf, PathBuf)]) -> Result<()> {
        let valid_moves: Vec<(&str, &str)> = moves
            .iter()
            .filter_map(|(old_path, new_path)| Some((old_path.to_str()?, new_path.to_str()?)))
            .filter(|(old_str, new_str)| old_str != new_str)
            .collect();
        if valid_moves.is_empty() {
            return Ok(());
        }

        let database = self.require_writable()?;
        let write_txn = database
            .begin_write()
            .context("Failed to begin move_cached_paths transaction")?;
        let has_pending = write_table_exists(&write_txn, PENDING_FILES_TABLE.name())?;

        {
            let mut scanned = write_txn
                .open_table(SCANNED_FILES_TABLE)
                .context("Failed to open scanned_files table")?;
            let mut hashes = write_txn
                .open_table(FILE_HASHES_TABLE)
                .context("Failed to open file_hashes table")?;

            for &(old_str, new_str) in &valid_moves {
                let _ = scanned
                    .remove(new_str)
                    .context("Failed to clear target scanned entry")?;
                let moved_scanned = scanned
                    .remove(old_str)
                    .context("Failed to remove source scanned entry")?
                    .map(|guard| guard.value());
                if let Some(existing) = moved_scanned {
                    scanned
                        .insert(new_str, &existing)
                        .context("Failed to insert moved scanned entry")?;
                }

                let _ = hashes.remove(new_str).context("Failed to clear target hash entry")?;
                let moved_hash = hashes
                    .remove(old_str)
                    .context("Failed to remove source hash entry")?
                    .map(|guard| guard.value());
                if let Some(existing) = moved_hash {
                    hashes
                        .insert(new_str, &existing)
                        .context("Failed to insert moved hash entry")?;
                }
            }
        }

        if has_pending {
            let mut pending = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
            for &(old_str, new_str) in &valid_moves {
                let _ = pending
                    .remove(new_str)
                    .context("Failed to clear target pending entry")?;
                let moved_pending = pending
                    .remove(old_str)
                    .context("Failed to remove source pending entry")?
                    .map(|guard| guard.value().to_vec());
                if let Some(bytes) = moved_pending {
                    pending
                        .insert(new_str, bytes.as_slice())
                        .context("Failed to insert moved pending entry")?;
                }
            }
        }

        write_txn.commit().context("Failed to commit move_cached_paths")?;
        Ok(())
    }

    /// Remove cached scan, hash, and pending entries for a deleted file path.
    ///
    /// # Errors
    /// Returns an error if the delete transaction fails.
    pub fn remove_cached_path(&mut self, path: &Path) -> Result<()> {
        self.remove_cached_paths(&[path.to_path_buf()])
    }

    /// Remove cached scan, hash, and pending entries for several deleted file paths in one transaction.
    ///
    /// Non-UTF-8 paths are skipped, since the cache never stores them.
    ///
    /// # Errors
    /// Returns an error if the delete transaction fails. No entry is removed then.
    pub fn remove_cached_paths(&mut self, paths: &[PathBuf]) -> Result<()> {
        let path_strings: Vec<&str> = paths.iter().filter_map(|path| path.to_str()).collect();
        if path_strings.is_empty() {
            return Ok(());
        }

        let database = self.require_writable()?;
        let write_txn = database
            .begin_write()
            .context("Failed to begin remove_cached_paths transaction")?;
        let has_pending = write_table_exists(&write_txn, PENDING_FILES_TABLE.name())?;

        {
            let mut scanned = write_txn
                .open_table(SCANNED_FILES_TABLE)
                .context("Failed to open scanned_files table")?;
            let mut hashes = write_txn
                .open_table(FILE_HASHES_TABLE)
                .context("Failed to open file_hashes table")?;
            for &path_str in &path_strings {
                let _ = scanned.remove(path_str).context("Failed to delete scanned entry")?;
                let _ = hashes.remove(path_str).context("Failed to delete hash entry")?;
            }
        }

        if has_pending {
            let mut pending = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
            for &path_str in &path_strings {
                let _ = pending.remove(path_str).context("Failed to delete pending entry")?;
            }
        }

        write_txn.commit().context("Failed to commit remove_cached_paths")?;
        Ok(())
    }

    /// Reconcile completed file and directory moves and removals across `scanned_files`,
    /// `file_hashes`, and `pending_files` in a single atomic transaction.
    ///
    /// Directory moves rebase all matching descendant keys on component boundaries,
    /// and directory removals delete all matching descendant keys.
    ///
    /// # Errors
    /// Returns an error if the database is read-only or the transaction fails.
    pub fn reconcile_path_changes(&mut self, changes: &[PathChange]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }

        let database = self.require_writable()?;
        let write_txn = database
            .begin_write()
            .context("Failed to begin reconcile_path_changes transaction")?;
        let has_pending = write_table_exists(&write_txn, PENDING_FILES_TABLE.name())?;

        {
            let mut scanned = write_txn
                .open_table(SCANNED_FILES_TABLE)
                .context("Failed to open scanned_files table")?;
            let mut hashes = write_txn
                .open_table(FILE_HASHES_TABLE)
                .context("Failed to open file_hashes table")?;

            for change in changes {
                match change {
                    PathChange::Moved { from, to, is_directory } => {
                        let (Some(old_str), Some(new_str)) = (from.to_str(), to.to_str()) else {
                            continue;
                        };
                        if old_str == new_str {
                            continue;
                        }
                        if *is_directory {
                            move_directory_keys_in_table(&mut scanned, old_str, new_str)?;
                            move_directory_keys_in_table(&mut hashes, old_str, new_str)?;
                        } else {
                            move_single_key_in_table(&mut scanned, old_str, new_str)?;
                            move_single_key_in_table(&mut hashes, old_str, new_str)?;
                        }
                    }
                    PathChange::Removed { path, is_directory } => {
                        let Some(path_str) = path.to_str() else {
                            continue;
                        };
                        if *is_directory {
                            remove_directory_keys_in_table(&mut scanned, path_str)?;
                            remove_directory_keys_in_table(&mut hashes, path_str)?;
                        } else {
                            let _ = scanned.remove(path_str).context("Failed to remove scanned entry")?;
                            let _ = hashes.remove(path_str).context("Failed to remove hash entry")?;
                        }
                    }
                }
            }
        }

        if has_pending {
            let mut pending = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
            for change in changes {
                match change {
                    PathChange::Moved { from, to, is_directory } => {
                        let (Some(old_str), Some(new_str)) = (from.to_str(), to.to_str()) else {
                            continue;
                        };
                        if old_str == new_str {
                            continue;
                        }
                        if *is_directory {
                            move_directory_pending_keys(&mut pending, old_str, new_str)?;
                        } else {
                            move_single_pending_key(&mut pending, old_str, new_str)?;
                        }
                    }
                    PathChange::Removed { path, is_directory } => {
                        let Some(path_str) = path.to_str() else {
                            continue;
                        };
                        if *is_directory {
                            remove_directory_pending_keys(&mut pending, path_str)?;
                        } else {
                            let _ = pending.remove(path_str).context("Failed to remove pending entry")?;
                        }
                    }
                }
            }
        }

        write_txn.commit().context("Failed to commit reconcile_path_changes")?;
        Ok(())
    }

    /// Remove entries from `scanned_files` whose files no longer exist on mounted volumes.
    ///
    /// Existence checks happen outside any write transaction, and paths on unmounted drives
    /// or paths that fail with permission/IO errors are preserved.
    ///
    /// # Errors
    /// Returns an error if querying or deleting fails.
    pub fn remove_missing_scanned_files(&mut self) -> Result<usize> {
        let paths = {
            let read_txn = self.begin_read()?;
            let Some(table) = store::open_table_if_exists(&read_txn, SCANNED_FILES_TABLE)? else {
                return Ok(0);
            };
            collect_table_keys(&table)?
        };
        let missing: Vec<String> = paths
            .into_iter()
            .filter(|path_str| is_definitively_missing(Path::new(path_str)))
            .collect();
        if missing.is_empty() {
            return Ok(0);
        }

        let database = self.require_writable()?;
        let write_txn = database
            .begin_write()
            .context("Failed to begin remove_missing_scanned_files transaction")?;
        let mut removed = 0;
        {
            let mut table = write_txn
                .open_table(SCANNED_FILES_TABLE)
                .context("Failed to open scanned_files table")?;
            for path_str in &missing {
                if table
                    .remove(path_str.as_str())
                    .context("Failed to delete missing scanned entry")?
                    .is_some()
                {
                    removed += 1;
                }
            }
        }
        write_txn
            .commit()
            .context("Failed to commit remove_missing_scanned_files")?;
        Ok(removed)
    }

    /// Remove entries from `file_hashes` whose files no longer exist on mounted volumes.
    ///
    /// # Errors
    /// Returns an error if querying or deleting fails.
    pub fn remove_missing_file_hashes(&mut self) -> Result<usize> {
        let paths = {
            let read_txn = self.begin_read()?;
            let Some(table) = store::open_table_if_exists(&read_txn, FILE_HASHES_TABLE)? else {
                return Ok(0);
            };
            collect_table_keys(&table)?
        };
        let missing: Vec<String> = paths
            .into_iter()
            .filter(|path_str| is_definitively_missing(Path::new(path_str)))
            .collect();
        if missing.is_empty() {
            return Ok(0);
        }

        let database = self.require_writable()?;
        let write_txn = database
            .begin_write()
            .context("Failed to begin remove_missing_file_hashes transaction")?;
        let mut removed = 0;
        {
            let mut table = write_txn
                .open_table(FILE_HASHES_TABLE)
                .context("Failed to open file_hashes table")?;
            for path_str in &missing {
                if table
                    .remove(path_str.as_str())
                    .context("Failed to delete missing hash entry")?
                    .is_some()
                {
                    removed += 1;
                }
            }
        }
        write_txn
            .commit()
            .context("Failed to commit remove_missing_file_hashes")?;
        Ok(removed)
    }

    /// Return the total number of entries in `scanned_files`.
    ///
    /// # Errors
    /// Returns an error if the count query fails.
    pub fn scanned_file_count(&self) -> Result<u64> {
        let read_txn = self.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, SCANNED_FILES_TABLE)? else {
            return Ok(0);
        };
        table.len().context("Failed to count scanned_files")
    }

    /// Return the total number of entries in `file_hashes`.
    ///
    /// # Errors
    /// Returns an error if the count query fails.
    pub fn file_hash_count(&self) -> Result<u64> {
        let read_txn = self.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, FILE_HASHES_TABLE)? else {
            return Ok(0);
        };
        table.len().context("Failed to count file_hashes")
    }

    /// Return summary statistics for the shared cache tables and database file size.
    ///
    /// # Errors
    /// Returns an error if counting entries fails.
    pub fn cache_stats(&self) -> Result<CacheStats> {
        let database_size_bytes = self
            .db_path
            .as_deref()
            .and_then(|path| std::fs::metadata(path).ok())
            .map_or(0, |meta| meta.len());
        Ok(CacheStats {
            scanned_files_count: self.scanned_file_count()?,
            file_hashes_count: self.file_hash_count()?,
            database_size_bytes,
        })
    }

    /// Open a read transaction against the underlying database.
    fn begin_read(&self) -> Result<ReadTransaction> {
        match &self.backend {
            CacheBackend::ReadWrite(database) => database.begin_read(),
            CacheBackend::ReadOnly(database) => database.begin_read(),
        }
        .context("Failed to begin read transaction on scan cache")
    }

    /// Return a writable database reference or an error if opened read-only.
    fn require_writable(&self) -> Result<&Database> {
        match &self.backend {
            CacheBackend::ReadWrite(database) => Ok(database),
            CacheBackend::ReadOnly(_) => anyhow::bail!("ScanCache was opened read-only"),
        }
    }

    /// Write pre-fingerprinted video entries inside one write transaction.
    fn write_scanned_entries(&self, prepared: &[(&Path, &VideoInfo, i64)]) -> Result<usize> {
        if prepared.is_empty() {
            return Ok(0);
        }
        let now = unix_now_secs();
        let database = self.require_writable()?;
        let write_txn = database
            .begin_write()
            .context("Failed to begin scanned_files write transaction")?;
        let mut count = 0;

        {
            let mut table = write_txn
                .open_table(SCANNED_FILES_TABLE)
                .context("Failed to open scanned_files table")?;

            for &(path, info, modified_time_ns) in prepared {
                let Some(path_str) = path.to_str() else {
                    continue;
                };
                let Some(size_bytes) = info.size_bytes else {
                    continue;
                };

                let existing = table
                    .get(path_str)
                    .context("Failed to read existing scanned file")?
                    .map(|guard| guard.value());
                let record = build_scanned_record(existing.as_ref(), info, size_bytes, modified_time_ns, now);

                table
                    .insert(path_str, &record)
                    .context("Failed to upsert scanned file")?;
                count += 1;
            }
        }

        write_txn
            .commit()
            .context("Failed to commit scanned_files transaction")?;
        Ok(count)
    }
}

/// Build a [`ScannedFileRecord`] preserving cached frame rate and bit depth when the file is unchanged.
#[must_use]
pub fn build_scanned_record(
    existing: Option<&ScannedFileRecord>,
    info: &VideoInfo,
    size_bytes: u64,
    modified_time_ns: i64,
    now: i64,
) -> ScannedFileRecord {
    let same_file = existing.is_some_and(|prev| {
        prev.size_bytes == size_bytes && prev.modified_time_ns != 0 && prev.modified_time_ns == modified_time_ns
    });

    let new_fps = info.frames_per_second.unwrap_or(0.0);
    let frames_per_second = if new_fps > 0.0 {
        new_fps
    } else if same_file {
        existing.map_or(0.0, |prev| prev.frames_per_second)
    } else {
        0.0
    };

    let new_bit_depth = info.bit_depth.unwrap_or(0);
    let bit_depth = if new_bit_depth > 0 {
        new_bit_depth
    } else if same_file {
        existing.map_or(0, |prev| prev.bit_depth)
    } else {
        0
    };

    let (width, height) = info.resolution.map_or((0u32, 0u32), |res| (res.width, res.height));
    let (coded_width, coded_height) = info
        .coded_resolution
        .map_or((width, height), |res| (res.width, res.height));

    ScannedFileRecord {
        size_bytes,
        codec: info.codec.clone().unwrap_or_default(),
        bitrate_kbps: info.bitrate_kbps.unwrap_or(0),
        duration: info.duration.unwrap_or(0.0),
        width,
        height,
        coded_width,
        coded_height,
        rotation: info.rotation.unwrap_or(0),
        frames_per_second,
        bit_depth,
        scanned_time: now,
        modified_time_ns,
    }
}

/// Ensure the `scanned_files` and `file_hashes` tables exist and import legacy `SQLite` rows once.
///
/// Legacy rows are imported inside the initial migration transaction so invalid legacy frame rates are skipped
/// and a failed import rolls back cleanly without marking the schema initialized.
///
/// # Errors
/// Returns an error if schema migration or legacy data import fails.
pub fn ensure_schema(database: &Database, legacy_db_paths: &[PathBuf]) -> Result<()> {
    store::migrate_component(
        database,
        COMPONENT_NAME,
        SCHEMA_VERSION,
        |write_txn, current_version| {
            if current_version < 1 {
                #[cfg(feature = "legacy-sqlite-import")]
                {
                    cli_tools_db::locks::ensure_no_active_legacy_workers(legacy_db_paths)?;
                    let mut scanned = write_txn
                        .open_table(SCANNED_FILES_TABLE)
                        .context("Failed to create scanned_files table")?;
                    let mut hashes = write_txn
                        .open_table(FILE_HASHES_TABLE)
                        .context("Failed to create file_hashes table")?;

                    let authoritative = legacy_sqlite::select_authoritative_legacy_sources(
                        legacy_db_paths,
                        COMPONENT_NAME,
                        &["scanned_files", "file_hashes"],
                    )?;
                    for legacy_path in &authoritative {
                        import_legacy_sqlite_file(legacy_path, &mut scanned, &mut hashes)?;
                    }
                }
                #[cfg(not(feature = "legacy-sqlite-import"))]
                {
                    let _ = legacy_db_paths;
                    let _ = write_txn
                        .open_table(SCANNED_FILES_TABLE)
                        .context("Failed to create scanned_files table")?;
                    let _ = write_txn
                        .open_table(FILE_HASHES_TABLE)
                        .context("Failed to create file_hashes table")?;
                }
            }
            Ok(())
        },
    )
}

/// Return whether `path` is confirmed missing on a currently mounted volume.
///
/// Paths on unmounted external/network volumes
/// or paths whose existence check fails with a transient permission/IO error return `false`
/// so valid cache entries are not wiped.
#[must_use]
pub fn is_definitively_missing(path: &Path) -> bool {
    if !mount_root_is_available(path) {
        return false;
    }
    matches!(path.try_exists(), Ok(false))
}

/// Return whether the drive or mount root containing `path` appears to be online/mounted.
#[must_use]
pub fn mount_root_is_available(path: &Path) -> bool {
    let Some(mount_root) = volume_mount_root(path) else {
        return true;
    };
    matches!(mount_root.try_exists(), Ok(true))
}

/// Import `scanned_files` and `file_hashes` rows from a legacy `SQLite` file read-only.
#[cfg(feature = "legacy-sqlite-import")]
fn import_legacy_sqlite_file(
    legacy_path: &Path,
    scanned_table: &mut redb::Table<'_, &str, PostcardValue<ScannedFileRecord>>,
    hashes_table: &mut redb::Table<'_, &str, PostcardValue<FileHashRecord>>,
) -> Result<()> {
    let Some(connection) = legacy_sqlite::open_legacy_read_only(legacy_path)? else {
        return Ok(());
    };

    if legacy_sqlite::table_exists(&connection, "scanned_files")? {
        let has_bit_depth = legacy_sqlite::column_exists(&connection, "scanned_files", "bit_depth")?;
        let has_mtime_ns = legacy_sqlite::column_exists(&connection, "scanned_files", "modified_time_ns")?;
        let has_coded = legacy_sqlite::column_exists(&connection, "scanned_files", "coded_width")?;
        let bit_depth_expr = if has_bit_depth { "bit_depth" } else { "0" };
        let mtime_expr = if has_mtime_ns { "modified_time_ns" } else { "0" };
        let coded_expr = if has_coded {
            "coded_width, coded_height, rotation"
        } else {
            "width, height, 0"
        };

        let query = format!(
            "SELECT full_path, size_bytes, codec, bitrate_kbps, duration, width, height, \
             {coded_expr}, frames_per_second, {bit_depth_expr}, scanned_time, {mtime_expr} \
             FROM scanned_files"
        );
        let mut statement = connection.prepare(&query).with_context(|| {
            format!(
                "Failed to prepare legacy scanned_files query on {}",
                legacy_path.display()
            )
        })?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let full_path: String = row.get(0)?;
            let frames_per_second: f64 = row.get(10)?;
            if (frames_per_second != 0.0 && frames_per_second < 1.0) || frames_per_second > 240.0 {
                continue;
            }
            if scanned_table.get(full_path.as_str())?.is_some() {
                continue;
            }
            let width = u32::try_from(row.get::<_, i64>(5)?).unwrap_or(0);
            let height = u32::try_from(row.get::<_, i64>(6)?).unwrap_or(0);
            let coded_width = u32::try_from(row.get::<_, i64>(7)?).unwrap_or(width);
            let coded_height = u32::try_from(row.get::<_, i64>(8)?).unwrap_or(height);
            let record = ScannedFileRecord {
                size_bytes: u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
                codec: row.get(2)?,
                bitrate_kbps: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                duration: row.get(4)?,
                width,
                height,
                coded_width: if coded_width > 0 { coded_width } else { width },
                coded_height: if coded_height > 0 { coded_height } else { height },
                rotation: i32::try_from(row.get::<_, i64>(9)?).unwrap_or(0),
                frames_per_second,
                bit_depth: u8::try_from(row.get::<_, i64>(11)?).unwrap_or(0),
                scanned_time: row.get(12)?,
                modified_time_ns: row.get(13)?,
            };
            scanned_table
                .insert(full_path.as_str(), &record)
                .context("Failed to import legacy scanned_files entry")?;
        }
    }

    if legacy_sqlite::table_exists(&connection, "file_hashes")? {
        let mut statement = connection
            .prepare("SELECT full_path, size_bytes, modified_time_ns, blake3_hash, hashed_time FROM file_hashes")
            .with_context(|| {
                format!(
                    "Failed to prepare legacy file_hashes query on {}",
                    legacy_path.display()
                )
            })?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let full_path: String = row.get(0)?;
            if hashes_table.get(full_path.as_str())?.is_some() {
                continue;
            }
            let record = FileHashRecord {
                size_bytes: u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
                modified_time_ns: row.get(2)?,
                blake3_hash: row.get(3)?,
                hashed_time: row.get(4)?,
            };
            hashes_table
                .insert(full_path.as_str(), &record)
                .context("Failed to import legacy file_hashes entry")?;
        }
    }

    Ok(())
}

/// Return whether a table named `table_name` already exists inside `write_txn`.
fn write_table_exists(write_txn: &WriteTransaction, table_name: &str) -> Result<bool> {
    let tables = write_txn.list_tables().context("Failed to list redb tables")?;
    Ok(tables.into_iter().any(|handle| handle.name() == table_name))
}

/// Move one key from `old_str` to `new_str` inside a typed `PostcardValue` table.
fn move_single_key_in_table<T>(
    table: &mut redb::Table<'_, &str, PostcardValue<T>>,
    old_str: &str,
    new_str: &str,
) -> Result<()>
where
    T: StoredValue + Serialize + for<'de> Deserialize<'de>,
{
    let _ = table.remove(new_str).context("Failed to clear target cache entry")?;
    let moved = table
        .remove(old_str)
        .context("Failed to remove source cache entry")?
        .map(|guard| guard.value());
    if let Some(existing) = moved {
        table
            .insert(new_str, &existing)
            .context("Failed to insert moved cache entry")?;
    }
    Ok(())
}

/// Rebase all descendant keys under `old_dir` to `new_dir` inside a typed `PostcardValue` table.
fn move_directory_keys_in_table<T>(
    table: &mut redb::Table<'_, &str, PostcardValue<T>>,
    old_dir: &str,
    new_dir: &str,
) -> Result<()>
where
    T: StoredValue + Serialize + for<'de> Deserialize<'de>,
{
    let mut moved_entries = Vec::new();
    for entry in table.iter().context("Failed to iterate cache table")? {
        let (key, value) = entry.context("Failed to read cache entry")?;
        if let Some(rebased) = rebase_directory_prefix(key.value(), old_dir, new_dir) {
            moved_entries.push((key.value().to_owned(), rebased, value.value()));
        }
    }
    for (old_key, _, _) in &moved_entries {
        let _ = table
            .remove(old_key.as_str())
            .context("Failed to remove moved directory cache entry")?;
    }
    for (_, new_key, value) in moved_entries {
        table
            .insert(new_key.as_str(), &value)
            .context("Failed to insert rebased directory cache entry")?;
    }
    Ok(())
}

/// Remove all keys at or beneath `directory` inside a typed `PostcardValue` table.
fn remove_directory_keys_in_table<T>(table: &mut redb::Table<'_, &str, PostcardValue<T>>, directory: &str) -> Result<()>
where
    T: StoredValue + Serialize + for<'de> Deserialize<'de>,
{
    let mut keys_to_remove = Vec::new();
    for entry in table.iter().context("Failed to iterate cache table")? {
        let (key, _) = entry.context("Failed to read cache entry")?;
        if is_under_directory(key.value(), directory) {
            keys_to_remove.push(key.value().to_owned());
        }
    }
    for key in keys_to_remove {
        let _ = table
            .remove(key.as_str())
            .context("Failed to remove directory cache entry")?;
    }
    Ok(())
}

/// Move one key from `old_str` to `new_str` inside `pending_files`.
fn move_single_pending_key(table: &mut redb::Table<'_, &str, &[u8]>, old_str: &str, new_str: &str) -> Result<()> {
    let _ = table.remove(new_str).context("Failed to clear target pending entry")?;
    let moved = table
        .remove(old_str)
        .context("Failed to remove source pending entry")?
        .map(|guard| guard.value().to_vec());
    if let Some(bytes) = moved {
        table
            .insert(new_str, bytes.as_slice())
            .context("Failed to insert moved pending entry")?;
    }
    Ok(())
}

/// Rebase all descendant keys under `old_dir` to `new_dir` inside `pending_files`.
fn move_directory_pending_keys(table: &mut redb::Table<'_, &str, &[u8]>, old_dir: &str, new_dir: &str) -> Result<()> {
    let mut moved_entries = Vec::new();
    for entry in table.iter().context("Failed to iterate pending_files table")? {
        let (key, value) = entry.context("Failed to read pending_files entry")?;
        if let Some(rebased) = rebase_directory_prefix(key.value(), old_dir, new_dir) {
            moved_entries.push((key.value().to_owned(), rebased, value.value().to_vec()));
        }
    }
    for (old_key, _, _) in &moved_entries {
        let _ = table
            .remove(old_key.as_str())
            .context("Failed to remove moved directory pending entry")?;
    }
    for (_, new_key, bytes) in moved_entries {
        table
            .insert(new_key.as_str(), bytes.as_slice())
            .context("Failed to insert rebased directory pending entry")?;
    }
    Ok(())
}

/// Remove all keys at or beneath `directory` inside `pending_files`.
fn remove_directory_pending_keys(table: &mut redb::Table<'_, &str, &[u8]>, directory: &str) -> Result<()> {
    let mut keys_to_remove = Vec::new();
    for entry in table.iter().context("Failed to iterate pending_files table")? {
        let (key, _) = entry.context("Failed to read pending_files entry")?;
        if is_under_directory(key.value(), directory) {
            keys_to_remove.push(key.value().to_owned());
        }
    }
    for key in keys_to_remove {
        let _ = table
            .remove(key.as_str())
            .context("Failed to remove directory pending entry")?;
    }
    Ok(())
}

/// Rebase `path_str` from `old_dir` to `new_dir` when it lies beneath `old_dir` on a component boundary.
fn rebase_directory_prefix(path_str: &str, old_dir: &str, new_dir: &str) -> Option<String> {
    let old_trimmed = old_dir.trim_end_matches(['/', '\\']);
    let new_trimmed = new_dir.trim_end_matches(['/', '\\']);
    if old_trimmed.is_empty() || old_trimmed == new_trimmed {
        return None;
    }
    let rest = path_str.strip_prefix(old_trimmed)?;
    if rest.starts_with('/') || rest.starts_with('\\') {
        Some(format!("{new_trimmed}{rest}"))
    } else {
        None
    }
}

/// Return whether `path_str` equals `directory` or lies beneath it on a component boundary.
fn is_under_directory(path_str: &str, directory: &str) -> bool {
    let trimmed = directory.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return false;
    }
    path_str
        .strip_prefix(trimmed)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\'))
}

/// Collect all string keys from a read-only table.
fn collect_table_keys<V: redb::Value + 'static>(table: &redb::ReadOnlyTable<&str, V>) -> Result<Vec<String>> {
    let mut keys = Vec::with_capacity(usize::try_from(table.len().unwrap_or(0)).unwrap_or(0));
    for entry in table.iter().context("Failed to iterate cache table")? {
        let (key, _value) = entry.context("Failed to read cache entry")?;
        keys.push(key.value().to_string());
    }
    Ok(keys)
}

/// Extract the mount root for removable/network volumes so offline mounts can be detected.
fn volume_mount_root(path: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let mut components = path.components();
        if matches!(components.next(), Some(std::path::Component::RootDir))
            && matches!(components.next(), Some(std::path::Component::Normal(name)) if name == "Volumes")
            && let Some(std::path::Component::Normal(volume)) = components.next()
        {
            return Some(Path::new("/Volumes").join(volume));
        }
        None
    }
    #[cfg(target_os = "linux")]
    {
        let mut components = path.components();
        if matches!(components.next(), Some(std::path::Component::RootDir))
            && let Some(std::path::Component::Normal(first)) = components.next()
        {
            if first == "mnt"
                && let Some(std::path::Component::Normal(mount)) = components.next()
            {
                return Some(Path::new("/mnt").join(mount));
            }
            if first == "media"
                && let Some(std::path::Component::Normal(user)) = components.next()
                && let Some(std::path::Component::Normal(mount)) = components.next()
            {
                return Some(Path::new("/media").join(user).join(mount));
            }
        }
        None
    }
    #[cfg(windows)]
    {
        let mut components = path.components();
        if let Some(std::path::Component::Prefix(prefix)) = components.next() {
            let mut root = PathBuf::from(prefix.as_os_str());
            root.push(std::path::MAIN_SEPARATOR_STR);
            return Some(root);
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = path;
        None
    }
}

/// Current Unix timestamp in seconds.
fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod test_scan_cache_open {
    use super::*;

    #[test]
    fn opens_in_memory_database() {
        assert!(ScanCache::open_in_memory().is_ok());
    }

    #[test]
    fn open_read_only_returns_none_when_database_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.redb");
        assert!(ScanCache::open_read_only_at(&path).unwrap().is_none());
        assert!(!path.exists());
    }

    #[test]
    fn empty_cache_returns_empty_maps() {
        let cache = ScanCache::open_in_memory().unwrap();
        assert!(cache.get_all().unwrap().is_empty());
        assert!(cache.get_all_hashes().unwrap().is_empty());
        assert_eq!(cache.scanned_file_count().unwrap(), 0);
        assert_eq!(cache.file_hash_count().unwrap(), 0);
    }
}

#[cfg(test)]
mod test_scan_cache_upsert {
    #[cfg(unix)]
    use std::ffi::OsStr;
    #[cfg(windows)]
    use std::ffi::OsString;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;
    #[cfg(windows)]
    use std::os::windows::ffi::OsStringExt;

    use super::*;

    fn full_video_info() -> VideoInfo {
        VideoInfo {
            size_bytes: Some(1_000_000),
            resolution: Resolution::from_options(Some(1920), Some(1080)),
            coded_resolution: Resolution::from_options(Some(1920), Some(1080)),
            rotation: None,
            duration: Some(120.5),
            codec: Some("h264".to_string()),
            bitrate_kbps: Some(5000),
            frames_per_second: Some(29.97),
            bit_depth: Some(10),
        }
    }

    #[test]
    fn bidirectional_cache_preserves_fps_bit_depth_and_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("portrait.mp4");
        std::fs::write(&file, b"video").unwrap();
        let fingerprint = fingerprint_file(&file).unwrap();

        let info = VideoInfo {
            size_bytes: Some(fingerprint.size_bytes),
            resolution: Some(Resolution::new(1080, 1920)),
            coded_resolution: Some(Resolution::new(1920, 1080)),
            rotation: Some(270),
            duration: Some(45.0),
            codec: Some("hevc".to_string()),
            bitrate_kbps: Some(8_000),
            frames_per_second: Some(60.0),
            bit_depth: Some(10),
        };

        let mut cache = ScanCache::open_in_memory().unwrap();
        assert_eq!(
            cache
                .batch_upsert_with_fingerprints(&[(file.as_path(), &info, fingerprint)])
                .unwrap(),
            1
        );

        let all = cache.get_all().unwrap();
        let cached = all.get(file.to_str().unwrap()).expect("cached row");
        assert!(cached.is_current(&fingerprint));
        assert!(cached.has_complete_video_metadata());
        assert_eq!(cached.bit_depth, 10);
        assert!((cached.frames_per_second - 60.0).abs() < f64::EPSILON);
        assert_eq!((cached.width, cached.height), (1080, 1920));
        assert_eq!((cached.coded_width, cached.coded_height), (1920, 1080));
        assert_eq!(cached.rotation, 270);

        let roundtripped = cached.to_video_info();
        assert_eq!(roundtripped.resolution, Some(Resolution::new(1080, 1920)));
        assert_eq!(roundtripped.coded_resolution, Some(Resolution::new(1920, 1080)));
        assert_eq!(roundtripped.rotation, Some(270));
        assert_eq!(roundtripped.bit_depth, Some(10));
        assert_eq!(roundtripped.frames_per_second, Some(60.0));
    }

    #[test]
    fn move_and_remove_cached_paths_keep_tables_synchronized() {
        let dir = tempfile::tempdir().unwrap();
        let old_path = dir.path().join("old.mkv");
        let new_path = dir.path().join("new.mkv");
        let info = full_video_info();
        let hash = CachedFileHash {
            size_bytes: 1_000_000,
            modified_time_ns: 42,
            blake3_hash: "abc123".to_string(),
        };

        let mut cache = ScanCache::open_in_memory().unwrap();
        cache.batch_upsert(&[(old_path.as_path(), &info)]).unwrap();
        cache.batch_upsert_hashes(&[(old_path.as_path(), &hash)]).unwrap();

        cache.move_cached_path(&old_path, &new_path).unwrap();
        let videos = cache.get_all().unwrap();
        assert!(!videos.contains_key(old_path.to_str().unwrap()));
        assert!(videos.contains_key(new_path.to_str().unwrap()));
        let hashes = cache.get_all_hashes().unwrap();
        assert!(hashes.contains_key(new_path.to_str().unwrap()));

        cache.remove_cached_path(&new_path).unwrap();
        assert!(cache.get_all().unwrap().is_empty());
        assert!(cache.get_all_hashes().unwrap().is_empty());
    }

    #[test]
    fn batch_moves_apply_in_order_and_skip_unchanged_paths() {
        let dir = tempfile::tempdir().unwrap();
        let [first, second, third, renamed, kept] =
            ["first.mkv", "second.mkv", "third.mkv", "renamed.mkv", "kept.mkv"].map(|name| dir.path().join(name));
        let info = full_video_info();
        let mut cache = ScanCache::open_in_memory().unwrap();
        cache
            .batch_upsert(&[
                (first.as_path(), &info),
                (second.as_path(), &info),
                (kept.as_path(), &info),
            ])
            .unwrap();

        cache
            .move_cached_paths(&[
                (first.clone(), renamed.clone()),
                (renamed, third.clone()),
                (kept.clone(), kept.clone()),
            ])
            .unwrap();

        let mut paths: Vec<String> = cache.get_all().unwrap().into_keys().collect();
        paths.sort();
        let mut expected = [&kept, &second, &third]
            .map(|path| path.to_str().unwrap().to_string())
            .to_vec();
        expected.sort();
        assert_eq!(paths, expected);
        cache.move_cached_paths(&[]).unwrap();
    }

    #[test]
    fn batch_removal_deletes_every_listed_path_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let [first, second, kept] = ["first.mkv", "second.mkv", "kept.mkv"].map(|name| dir.path().join(name));
        let info = full_video_info();
        let hash = CachedFileHash {
            size_bytes: 1_000_000,
            modified_time_ns: 42,
            blake3_hash: "abc123".to_string(),
        };
        let mut cache = ScanCache::open_in_memory().unwrap();
        cache
            .batch_upsert(&[
                (first.as_path(), &info),
                (second.as_path(), &info),
                (kept.as_path(), &info),
            ])
            .unwrap();
        cache
            .batch_upsert_hashes(&[(first.as_path(), &hash), (kept.as_path(), &hash)])
            .unwrap();

        cache.remove_cached_paths(&[first, second]).unwrap();

        let kept_key = kept.to_str().unwrap();
        assert_eq!(cache.get_all().unwrap().into_keys().collect::<Vec<_>>(), [kept_key]);
        assert_eq!(
            cache.get_all_hashes().unwrap().into_keys().collect::<Vec<_>>(),
            [kept_key]
        );
        cache.remove_cached_paths(&[]).unwrap();
    }

    #[cfg(feature = "legacy-sqlite-import")]
    #[test]
    fn migrates_legacy_sqlite_dbs_into_cli_tools_redb() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_unified = dir.path().join("cli-tools.db");
        let legacy_vconvert = dir.path().join("vconvert.db");
        let unified_redb = dir.path().join("cli-tools.redb");

        let legacy_conn = legacy_sqlite::rusqlite::Connection::open(&legacy_vconvert).unwrap();
        legacy_conn
            .execute_batch(
                r"
                CREATE TABLE scanned_files (
                    id INTEGER PRIMARY KEY,
                    full_path TEXT NOT NULL UNIQUE,
                    size_bytes INTEGER NOT NULL,
                    codec TEXT NOT NULL,
                    bitrate_kbps INTEGER NOT NULL,
                    duration REAL NOT NULL,
                    width INTEGER NOT NULL,
                    height INTEGER NOT NULL,
                    frames_per_second REAL NOT NULL,
                    bit_depth INTEGER NOT NULL DEFAULT 8,
                    scanned_time INTEGER NOT NULL,
                    modified_time_ns INTEGER NOT NULL DEFAULT 555
                );
                INSERT INTO scanned_files (
                    full_path, size_bytes, codec, bitrate_kbps, duration, width, height,
                    frames_per_second, bit_depth, scanned_time, modified_time_ns
                ) VALUES ('/videos/legacy.mkv', 5000, 'hevc', 4000, 60.0, 1920, 1080, 24.0, 10, 100, 555);
                CREATE TABLE file_hashes (
                    id INTEGER PRIMARY KEY,
                    full_path TEXT NOT NULL UNIQUE,
                    size_bytes INTEGER NOT NULL,
                    modified_time_ns INTEGER NOT NULL,
                    blake3_hash TEXT NOT NULL,
                    hashed_time INTEGER NOT NULL
                );
                INSERT INTO file_hashes (full_path, size_bytes, modified_time_ns, blake3_hash, hashed_time)
                VALUES ('/videos/legacy.mkv', 5000, 555, 'deadbeef', 100);
                ",
            )
            .unwrap();
        drop(legacy_conn);

        let unified_conn = legacy_sqlite::rusqlite::Connection::open(&legacy_unified).unwrap();
        unified_conn
            .execute_batch(
                r"
                CREATE TABLE scanned_files (
                    id INTEGER PRIMARY KEY,
                    full_path TEXT NOT NULL UNIQUE,
                    size_bytes INTEGER NOT NULL,
                    codec TEXT NOT NULL,
                    bitrate_kbps INTEGER NOT NULL,
                    duration REAL NOT NULL,
                    width INTEGER NOT NULL,
                    height INTEGER NOT NULL,
                    coded_width INTEGER NOT NULL DEFAULT 0,
                    coded_height INTEGER NOT NULL DEFAULT 0,
                    rotation INTEGER NOT NULL DEFAULT 0,
                    frames_per_second REAL NOT NULL,
                    bit_depth INTEGER NOT NULL DEFAULT 8,
                    scanned_time INTEGER NOT NULL,
                    modified_time_ns INTEGER NOT NULL DEFAULT 777
                );
                INSERT INTO scanned_files (
                    full_path, size_bytes, codec, bitrate_kbps, duration, width, height,
                    coded_width, coded_height, rotation, frames_per_second, bit_depth, scanned_time, modified_time_ns
                ) VALUES ('/videos/unified.mkv', 9000, 'av1', 3000, 90.0, 1080, 1920, 1920, 1080, 90, 30.0, 10, 200, 777);
                ",
            )
            .unwrap();
        drop(unified_conn);

        let cache = ScanCache::open_at(&unified_redb).unwrap();
        let videos = cache.get_all().unwrap();
        let legacy_entry = videos.get("/videos/legacy.mkv").expect("legacy scanned row imported");
        assert_eq!(legacy_entry.codec, "hevc");
        assert_eq!(legacy_entry.bit_depth, 10);
        assert_eq!(legacy_entry.modified_time_ns, 555);

        let unified_entry = videos
            .get("/videos/unified.mkv")
            .expect("unified cli-tools.db row imported");
        assert_eq!(unified_entry.codec, "av1");
        assert_eq!(unified_entry.rotation, 90);
        assert_eq!((unified_entry.coded_width, unified_entry.coded_height), (1920, 1080));

        let hashes = cache.get_all_hashes().unwrap();
        assert_eq!(hashes.get("/videos/legacy.mkv").unwrap().blake3_hash, "deadbeef");
        assert!(legacy_vconvert.is_file());
        assert!(legacy_unified.is_file());
    }

    #[test]
    fn remove_missing_prunes_deleted_local_files_and_keeps_existing() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("present.mp4");
        let missing = dir.path().join("gone.mp4");
        std::fs::write(&existing, b"keep").unwrap();

        let info = full_video_info();
        let hash = CachedFileHash {
            size_bytes: 4,
            modified_time_ns: 1,
            blake3_hash: "aa".to_string(),
        };

        let mut cache = ScanCache::open_in_memory().unwrap();
        cache
            .batch_upsert(&[(existing.as_path(), &info), (missing.as_path(), &info)])
            .unwrap();
        cache
            .batch_upsert_hashes(&[(existing.as_path(), &hash), (missing.as_path(), &hash)])
            .unwrap();

        assert_eq!(cache.remove_missing_scanned_files().unwrap(), 1);
        assert_eq!(cache.remove_missing_file_hashes().unwrap(), 1);
        assert_eq!(cache.scanned_file_count().unwrap(), 1);
        assert_eq!(cache.file_hash_count().unwrap(), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unmounted_macos_volume_is_not_treated_as_missing() {
        let offline = Path::new("/Volumes/DefinitelyUnmountedTestDrive99999/movie.mkv");
        assert!(!mount_root_is_available(offline));
        assert!(!is_definitively_missing(offline));
    }

    #[cfg(windows)]
    #[test]
    fn volume_mount_root_is_the_drive_or_share_root() {
        assert_eq!(
            volume_mount_root(Path::new(r"D:\Media\movie.mkv")),
            Some(PathBuf::from(r"D:\"))
        );
        assert_eq!(
            volume_mount_root(Path::new(r"\\server\share\Media\movie.mkv")),
            Some(PathBuf::from(r"\\server\share\"))
        );
        assert_eq!(volume_mount_root(Path::new(r"Media\movie.mkv")), None);
    }

    #[cfg(windows)]
    #[test]
    fn unmapped_windows_drive_is_not_treated_as_missing() {
        let Some(letter) = (b'D'..=b'Z')
            .rev()
            .map(char::from)
            .find(|letter| !Path::new(&format!(r"{letter}:\")).exists())
        else {
            return;
        };
        let offline = PathBuf::from(format!(r"{letter}:\Media\movie.mkv"));
        assert!(!mount_root_is_available(&offline));
        assert!(!is_definitively_missing(&offline));
    }

    #[cfg(windows)]
    #[test]
    fn missing_file_on_a_local_drive_is_definitively_missing() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("movie.mkv");
        assert!(mount_root_is_available(&missing));
        assert!(is_definitively_missing(&missing));
    }

    #[cfg(windows)]
    #[test]
    fn skips_paths_with_unpaired_surrogates_to_avoid_cache_key_collisions() {
        let wide = |surrogate: u16| {
            let mut units: Vec<u16> = r"C:\videos\clip_".encode_utf16().collect();
            units.push(surrogate);
            units.extend(".mp4".encode_utf16());
            PathBuf::from(OsString::from_wide(&units))
        };
        let mut cache = ScanCache::open_in_memory().unwrap();
        let first = wide(0xD800);
        let second = wide(0xDC00);
        assert!(first.to_str().is_none());
        let info = full_video_info();

        assert_eq!(
            cache
                .batch_upsert(&[(first.as_path(), &info), (second.as_path(), &info)])
                .unwrap(),
            0
        );
        assert!(cache.get_all().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn skips_non_utf8_paths_to_avoid_cache_key_collisions() {
        let mut cache = ScanCache::open_in_memory().unwrap();
        let first = Path::new(OsStr::from_bytes(b"/videos/clip_\xff.mp4"));
        let second = Path::new(OsStr::from_bytes(b"/videos/clip_\xfe.mp4"));
        let info = full_video_info();

        assert_eq!(cache.batch_upsert(&[(first, &info), (second, &info)]).unwrap(), 0);
        assert!(cache.get_all().unwrap().is_empty());
    }
}

#[cfg(test)]
mod test_scan_cache_bugfixes {
    use super::*;

    #[test]
    fn remove_cached_path_also_deletes_matching_pending_files_entry() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("cli-tools.redb");
        let deleted = Path::new("/videos/deleted.mkv");
        let kept = Path::new("/videos/kept.mkv");

        let info = VideoInfo {
            size_bytes: Some(1_000_000),
            resolution: Resolution::from_options(Some(1920), Some(1080)),
            coded_resolution: Resolution::from_options(Some(1920), Some(1080)),
            rotation: None,
            duration: Some(60.0),
            codec: Some("h264".to_string()),
            bitrate_kbps: Some(4000),
            frames_per_second: Some(24.0),
            bit_depth: Some(8),
        };
        let hash = CachedFileHash {
            size_bytes: 1_000_000,
            modified_time_ns: 99,
            blake3_hash: "feedface".to_string(),
        };

        let mut cache = ScanCache::open_at(&db_path).unwrap();
        cache.batch_upsert(&[(deleted, &info), (kept, &info)]).unwrap();
        cache.batch_upsert_hashes(&[(deleted, &hash), (kept, &hash)]).unwrap();

        // Removing when pending_files table does not exist yet must succeed cleanly.
        cache.remove_cached_path(Path::new("/videos/nonexistent.mkv")).unwrap();

        let database = cache.require_writable().unwrap();
        let write_txn = database.begin_write().unwrap();
        {
            let mut pending = write_txn.open_table(PENDING_FILES_TABLE).unwrap();
            pending.insert("/videos/deleted.mkv", b"row-1".as_slice()).unwrap();
            pending.insert("/videos/kept.mkv", b"row-2".as_slice()).unwrap();
        }
        write_txn.commit().unwrap();

        cache.remove_cached_path(deleted).unwrap();

        assert!(!cache.get_all().unwrap().contains_key("/videos/deleted.mkv"));
        assert!(!cache.get_all_hashes().unwrap().contains_key("/videos/deleted.mkv"));

        let read_txn = cache.begin_read().unwrap();
        let pending = read_txn.open_table(PENDING_FILES_TABLE).unwrap();
        assert!(pending.get("/videos/deleted.mkv").unwrap().is_none());
        assert!(pending.get("/videos/kept.mkv").unwrap().is_some());
    }

    #[cfg(feature = "legacy-sqlite-import")]
    #[test]
    fn legacy_import_prunes_invalid_fps_and_retries_after_failed_import() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("vconvert.db");
        let unified_path = dir.path().join("cli-tools.redb");

        // Write a corrupt legacy database so the initial open fails during legacy import.
        std::fs::write(&legacy_path, b"not a valid sqlite database").unwrap();
        assert!(
            ScanCache::open_at(&unified_path).is_err(),
            "corrupt legacy vconvert.db should fail schema initialization"
        );

        // Also verify rollback when legacy table is missing required columns.
        std::fs::remove_file(&legacy_path).unwrap();
        let broken_schema_conn = legacy_sqlite::rusqlite::Connection::open(&legacy_path).unwrap();
        broken_schema_conn
            .execute_batch("CREATE TABLE scanned_files (id INTEGER PRIMARY KEY, full_path TEXT NOT NULL);")
            .unwrap();
        drop(broken_schema_conn);
        assert!(
            ScanCache::open_at(&unified_path).is_err(),
            "broken legacy scanned_files schema should roll back migration"
        );

        // Replace with a valid legacy database containing both valid and out-of-range FPS rows.
        std::fs::remove_file(&legacy_path).unwrap();
        let legacy_conn = legacy_sqlite::rusqlite::Connection::open(&legacy_path).unwrap();
        legacy_conn
            .execute_batch(
                r"
                CREATE TABLE scanned_files (
                    id INTEGER PRIMARY KEY,
                    full_path TEXT NOT NULL UNIQUE,
                    size_bytes INTEGER NOT NULL,
                    codec TEXT NOT NULL,
                    bitrate_kbps INTEGER NOT NULL,
                    duration REAL NOT NULL,
                    width INTEGER NOT NULL,
                    height INTEGER NOT NULL,
                    frames_per_second REAL NOT NULL,
                    bit_depth INTEGER NOT NULL DEFAULT 8,
                    scanned_time INTEGER NOT NULL,
                    modified_time_ns INTEGER NOT NULL DEFAULT 123
                );
                INSERT INTO scanned_files (
                    full_path, size_bytes, codec, bitrate_kbps, duration, width, height,
                    frames_per_second, bit_depth, scanned_time, modified_time_ns
                ) VALUES
                    ('/videos/valid.mkv', 5000, 'hevc', 4000, 60.0, 1920, 1080, 24.0, 10, 100, 123),
                    ('/videos/zero_fps.mkv', 5000, 'hevc', 4000, 60.0, 1920, 1080, 0.0, 10, 100, 123),
                    ('/videos/too_slow.mkv', 5000, 'hevc', 4000, 60.0, 1920, 1080, 0.5, 10, 100, 123),
                    ('/videos/too_fast.mkv', 5000, 'hevc', 4000, 60.0, 1920, 1080, 1000.0, 10, 100, 123);
                ",
            )
            .unwrap();
        drop(legacy_conn);

        let cache = ScanCache::open_at(&unified_path).unwrap();
        let videos = cache.get_all().unwrap();
        assert!(
            videos.contains_key("/videos/valid.mkv"),
            "retry after failed legacy import must import valid rows"
        );
        assert!(
            videos.contains_key("/videos/zero_fps.mkv"),
            "unknown 0.0 fps rows must be preserved"
        );
        assert!(
            !videos.contains_key("/videos/too_slow.mkv"),
            "imported sub-1fps legacy rows must be pruned"
        );
        assert!(
            !videos.contains_key("/videos/too_fast.mkv"),
            "imported >240fps legacy rows must be pruned"
        );
    }
}

#[cfg(test)]
mod test_scan_cache_mutation_gaps {
    use super::*;

    fn sample_cached_video() -> CachedVideoInfo {
        CachedVideoInfo {
            size_bytes: 1000,
            modified_time_ns: 500,
            width: 1920,
            height: 1080,
            coded_width: 1920,
            coded_height: 1080,
            rotation: 0,
            duration: 120.0,
            codec: "hevc".to_string(),
            bitrate_kbps: 8000,
            frames_per_second: 24.0,
            bit_depth: 10,
        }
    }

    #[test]
    fn cached_hash_and_video_freshness_completeness_and_conversion_check_all_fields() {
        let hash = CachedFileHash {
            size_bytes: 100,
            modified_time_ns: 200,
            blake3_hash: "abc".to_string(),
        };
        assert!(hash.is_current(100, 200));
        assert!(!hash.is_current(101, 200));
        assert!(!hash.is_current(100, 201));

        let valid = sample_cached_video();
        let fp = FileFingerprint {
            size_bytes: 1000,
            modified_time_ns: 500,
        };
        assert!(valid.is_current(&fp));
        assert!(!valid.is_current(&FileFingerprint {
            size_bytes: 999,
            modified_time_ns: 500,
        }));
        assert!(!valid.is_current(&FileFingerprint {
            size_bytes: 1000,
            modified_time_ns: 501,
        }));
        let zero_mtime = CachedVideoInfo {
            modified_time_ns: 0,
            ..valid.clone()
        };
        assert!(!zero_mtime.is_current(&FileFingerprint {
            size_bytes: 1000,
            modified_time_ns: 0,
        }));

        assert!(valid.has_complete_video_metadata());
        for incomplete in [
            CachedVideoInfo {
                codec: String::new(),
                ..valid.clone()
            },
            CachedVideoInfo {
                bitrate_kbps: 0,
                ..valid.clone()
            },
            CachedVideoInfo {
                duration: 0.0,
                ..valid.clone()
            },
            CachedVideoInfo {
                width: 0,
                ..valid.clone()
            },
            CachedVideoInfo {
                height: 0,
                ..valid.clone()
            },
            CachedVideoInfo {
                bit_depth: 7,
                ..valid.clone()
            },
            CachedVideoInfo {
                frames_per_second: 0.0,
                ..valid.clone()
            },
        ] {
            assert!(!incomplete.has_complete_video_metadata(), "{incomplete:?}");
        }

        let converted = valid.to_video_info();
        assert_eq!(converted.resolution, Some(Resolution::new(1920, 1080)));
        assert_eq!(converted.coded_resolution, Some(Resolution::new(1920, 1080)));
        assert_eq!(converted.duration, Some(120.0));
        assert_eq!(converted.codec.as_deref(), Some("hevc"));
        assert_eq!(converted.bitrate_kbps, Some(8000));
        assert_eq!(converted.frames_per_second, Some(24.0));
        assert_eq!(converted.bit_depth, Some(10));

        let empty_fields = CachedVideoInfo {
            size_bytes: 10,
            modified_time_ns: 1,
            width: 0,
            height: 1080,
            coded_width: 1920,
            coded_height: 0,
            rotation: 0,
            duration: 0.0,
            codec: String::new(),
            bitrate_kbps: 0,
            frames_per_second: 0.0,
            bit_depth: 0,
        };
        let converted_empty = empty_fields.to_video_info();
        assert_eq!(converted_empty.resolution, None);
        assert_eq!(converted_empty.coded_resolution, None);
        assert_eq!(converted_empty.duration, None);
        assert_eq!(converted_empty.codec, None);
        assert_eq!(converted_empty.bitrate_kbps, None);
        assert_eq!(converted_empty.frames_per_second, None);
        assert_eq!(converted_empty.bit_depth, None);
    }

    #[test]
    fn open_read_only_at_and_cache_stats_and_time_helpers_work() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("scan.redb");
        let mut cache = ScanCache::open_at(&db_path).unwrap();
        let entry = sample_cached_video().to_video_info();
        cache.batch_upsert(&[(Path::new("/videos/a.mp4"), &entry)]).unwrap();

        let stats = cache.cache_stats().unwrap();
        assert_eq!(stats.scanned_files_count, 1);

        let ro = ScanCache::open_read_only_at(&db_path).unwrap().unwrap();
        assert_eq!(ro.cache_stats().unwrap().scanned_files_count, 1);
        assert!(unix_now_secs() > 1_700_000_000);
    }
}

#[cfg(all(test, feature = "legacy-sqlite-import"))]
mod test_pending_files_reconciliation {
    use cli_tools_db::legacy_sqlite::rusqlite::Connection;
    use tempfile::TempDir;

    use super::*;

    fn read_pending_paths(cache: &ScanCache) -> Vec<String> {
        let read_txn = cache.begin_read().expect("begin read");
        let table = store::open_table_if_exists(&read_txn, PENDING_FILES_TABLE)
            .expect("open pending_files")
            .expect("pending_files table should exist");
        let mut keys = Vec::new();
        for entry in table.iter().expect("iterate pending_files") {
            let (key, _) = entry.expect("read pending entry");
            keys.push(key.value().to_owned());
        }
        keys.sort();
        keys
    }

    #[test]
    fn preserves_and_reconciles_legacy_pending_jobs_before_vconvert_runs() {
        let directory = TempDir::new().unwrap();
        let legacy_path = directory.path().join(store::LEGACY_DATABASE_FILENAME);
        let redb_path = directory.path().join(store::DATABASE_FILENAME);

        let connection = Connection::open(&legacy_path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE schema_migrations (component TEXT PRIMARY KEY, version INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES ('vconvert_pending', 1);
                 CREATE TABLE pending_files (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     full_path TEXT NOT NULL UNIQUE,
                     extension TEXT NOT NULL,
                     codec TEXT NOT NULL,
                     bitrate_kbps INTEGER NOT NULL,
                     size_bytes INTEGER NOT NULL,
                     duration REAL NOT NULL,
                     width INTEGER NOT NULL,
                     height INTEGER NOT NULL,
                     frames_per_second REAL NOT NULL,
                     action TEXT NOT NULL,
                     created_time INTEGER NOT NULL DEFAULT 0,
                     modified_time INTEGER NOT NULL DEFAULT 0
                 );
                 INSERT INTO pending_files (
                     full_path, extension, codec, bitrate_kbps, size_bytes, duration, width, height, frames_per_second, action
                 ) VALUES
                     ('/inbox/move_me.mkv', 'mkv', 'h264', 8000, 1000, 60.0, 1920, 1080, 24.0, 'convert'),
                     ('/inbox/delete_me.mkv', 'mkv', 'h264', 8000, 1000, 60.0, 1920, 1080, 24.0, 'convert'),
                     ('/inbox/Show/ep1.mkv', 'mkv', 'h264', 8000, 1000, 60.0, 1920, 1080, 24.0, 'convert'),
                     ('/inbox/Show2/ep2.mkv', 'mkv', 'h264', 8000, 1000, 60.0, 1920, 1080, 24.0, 'convert'),
                     ('/inbox/Trash/bad.mkv', 'mkv', 'h264', 8000, 1000, 60.0, 1920, 1080, 24.0, 'convert');",
            )
            .unwrap();
        drop(connection);

        // Opening ScanCache before vconvert runs imports pending_files and reconciles moves & removals.
        let mut cache = ScanCache::open_at(&redb_path).unwrap();
        assert_eq!(
            read_pending_paths(&cache),
            vec![
                "/inbox/Show/ep1.mkv",
                "/inbox/Show2/ep2.mkv",
                "/inbox/Trash/bad.mkv",
                "/inbox/delete_me.mkv",
                "/inbox/move_me.mkv",
            ]
        );

        cache
            .reconcile_path_changes(&[
                PathChange::moved_file("/inbox/move_me.mkv", "/library/move_me.mkv"),
                PathChange::removed_file("/inbox/delete_me.mkv"),
                PathChange::moved_directory("/inbox/Show", "/library/Show"),
                PathChange::removed_directory("/inbox/Trash"),
            ])
            .unwrap();

        assert_eq!(
            read_pending_paths(&cache),
            vec!["/inbox/Show2/ep2.mkv", "/library/Show/ep1.mkv", "/library/move_me.mkv",]
        );
    }
}

//! `redb` database operations for video convert.
//!
//! Stores pending files that need conversion, remuxing, or subtitle processing in `cli-tools.redb`.
//! The scanned file cache lives in the `scanned_files` submodule.

mod scanned_files;

use std::cmp::Reverse;
#[cfg(test)]
use std::collections::BTreeSet;
use std::collections::HashMap;
#[cfg(feature = "legacy-sqlite-import")]
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
#[cfg(feature = "legacy-sqlite-import")]
use cli_tools_db::legacy_sqlite;
use cli_tools_db::store;
use cli_tools_media::scan_cache::{
    PENDING_FILES_TABLE, ensure_schema as ensure_media_cache_schema, mount_root_is_available,
};
use rayon::prelude::*;
use redb::{
    Database as RedbDatabase, ReadOnlyDatabase, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition,
};
use serde::{Deserialize, Serialize};

use crate::bitrate_limit::{MinimumBitrate, equivalent_height};
use crate::options::SortOrder;
use crate::types::VideoInfo;

/// Schema migration component name for `pending_files`.
const PENDING_COMPONENT: &str = "vconvert_pending";
/// Current schema version for `pending_files`.
const PENDING_SCHEMA_VERSION: u64 = 1;
/// Legacy database filename imported on first migration into `cli-tools.redb`.
const LEGACY_VCONVERT_DB: &str = "vconvert.db";

/// Metadata table storing monotonic counters for `pending_files`.
const PENDING_META_TABLE: TableDefinition<&str, u64> = TableDefinition::new("vconvert_pending_meta");
/// Metadata key for the next generated pending file ID.
const NEXT_ID_KEY: &str = "next_id";

/// Database wrapper for pending file and shared scan cache operations on `cli-tools.redb`.
pub struct Database {
    backend: DatabaseBackend,
    db_path: Option<PathBuf>,
}

/// A pending file entry from the database.
#[derive(Debug, Clone)]
pub struct PendingFile {
    /// Database row ID.
    pub id: i64,
    /// Full path to the video file.
    pub full_path: PathBuf,
    /// File extension (for example "mp4", "mkv").
    pub extension: String,
    /// Video codec name (for example "hevc", "h264").
    pub codec: String,
    /// Video bitrate in kbps.
    pub bitrate_kbps: u64,
    /// File size in bytes.
    pub size_bytes: u64,
    /// Duration in seconds.
    pub duration: f64,
    /// Video width in pixels.
    pub width: u32,
    /// Video height in pixels.
    pub height: u32,
    /// Framerate in frames per second.
    pub frames_per_second: f64,
    /// Video bit depth per color channel.
    pub bit_depth: u8,
    /// Action to perform: `"convert"`, `"remux"`, or `"subtitle_mux"`.
    pub action: PendingAction,
    /// Whether this pending item was queued in movie mode.
    pub movie_mode: bool,
    /// Worker owner identifier currently leasing this row, if any.
    pub claimed_by: Option<String>,
    /// Unix timestamp (seconds) when the current lease was taken or refreshed.
    pub claimed_at: Option<i64>,
    /// When the entry was added to the database.
    #[allow(dead_code, reason = "the field is stored and read back but not used")]
    pub created_time: i64,
    /// File modification time in whole seconds since the Unix epoch, if recorded.
    pub modified_time: Option<i64>,
    /// File modification time in nanoseconds since the Unix epoch (0 if unrecorded).
    pub modified_time_ns: i64,
    /// On-disk byte size recorded when the file was scanned, if available.
    pub disk_size_bytes: Option<u64>,
}

/// Numbers of pending rows removed by `Database::remove_stale_pending_files`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StalePendingCounts {
    /// Rows of files missing from a mounted volume.
    pub missing: usize,
    /// Rows of files whose size or modification time changed since the scan.
    pub changed: usize,
}

/// Statistics about the database contents.
#[derive(Debug, Default, Clone)]
pub struct DatabaseStats {
    /// Total number of pending files.
    pub total_files: u64,
    /// Number of files needing conversion.
    pub convert_count: u64,
    /// Number of files needing remux.
    pub remux_count: u64,
    /// Number of files needing external subtitle muxing.
    pub subtitle_mux_count: u64,
    /// Total size of all pending files in bytes.
    pub total_size: u64,
}

/// Statistics about file extensions in the database.
#[derive(Debug, Clone)]
pub struct ExtensionStats {
    /// File extension.
    pub extension: String,
    /// Number of files with this extension.
    pub count: u64,
    /// Total size of files with this extension.
    pub total_size: u64,
}

/// Filter options for querying pending files.
#[derive(Debug, Default, Clone)]
pub struct PendingFileFilter {
    /// Filter by action type.
    pub action: Option<PendingAction>,
    /// Filter by file extensions.
    pub extensions: Vec<String>,
    /// Optional path prefixes restricting matched rows to specific directories or files.
    pub path_prefixes: Vec<PathBuf>,
    /// Minimum bitrate.
    pub min_bitrate: Option<MinimumBitrate>,
    /// Maximum bitrate in kbps.
    pub max_bitrate: Option<u64>,
    /// Minimum duration in seconds.
    pub min_duration: Option<f64>,
    /// Maximum duration in seconds.
    pub max_duration: Option<f64>,
    /// Minimum equivalent 16:9 resolution height in pixels (conversions only).
    pub min_resolution: Option<u32>,
    /// Include files whose name matches at least one of these glob or substring patterns.
    pub include: Vec<String>,
    /// Exclude files whose name matches any of these glob or substring patterns.
    pub exclude: Vec<String>,
    /// Limit number of results.
    pub limit: Option<usize>,
    /// Sort order for results.
    pub sort: Option<SortOrder>,
}

/// Pre-stat entry ready to write inside a write transaction.
struct PreparedPendingEntry<'a> {
    path_str: &'a str,
    extension: String,
    info: &'a VideoInfo,
    action: PendingAction,
    modified_time: Option<i64>,
    modified_time_ns: i64,
    disk_size_bytes: Option<u64>,
}

/// Persisted `postcard` representation of one `pending_files` entry (keyed by `full_path`).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredPendingFile {
    id: i64,
    extension: String,
    codec: String,
    bitrate_kbps: u64,
    size_bytes: u64,
    duration: f64,
    width: u32,
    height: u32,
    frames_per_second: f64,
    bit_depth: u8,
    action: PendingAction,
    movie_mode: bool,
    claimed_by: Option<String>,
    claimed_at: Option<i64>,
    created_time: i64,
    modified_time: Option<i64>,
    modified_time_ns: i64,
    disk_size_bytes: Option<u64>,
}

/// Action type for a pending file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PendingAction {
    /// File needs full conversion to HEVC.
    Convert,
    /// File is already HEVC but needs remuxing to MP4 container.
    Remux,
    /// File needs external subtitle sidecars muxed into the movie container.
    SubtitleMux,
}

/// State of a pending file on disk compared with the size and modification time recorded at its scan.
#[derive(Debug)]
pub enum PendingDiskState {
    /// The file is gone from a mounted volume.
    Missing,
    /// The size or modification time differs from the recorded values.
    Changed,
    /// The path cannot be read, sits on an unmounted volume, or is not a regular file.
    Unavailable,
    /// The file is an unchanged regular file, with its current metadata.
    Current(std::fs::Metadata),
}

/// Underlying `redb` handle for read-write or read-only access.
enum DatabaseBackend {
    ReadWrite(RedbDatabase),
    ReadOnly(ReadOnlyDatabase),
}

impl Database {
    /// Open or create the unified `cli-tools.redb` database at the default path.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or initialized.
    pub fn open_default() -> Result<Self> {
        let path = store::database_path()?;
        Self::open_at(&path)
    }

    /// Open or create the database at a specific path.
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
        let instance = Self {
            backend: DatabaseBackend::ReadWrite(database),
            db_path: Some(resolved.destination),
        };
        instance.initialize_with_legacy(&legacy_paths)?;
        Ok(instance)
    }

    /// Open an empty in-memory database, for tests and for runs that keep no state.
    ///
    /// # Errors
    /// Returns an error if the database cannot be created.
    pub fn open_in_memory() -> Result<Self> {
        let database = store::open_in_memory()?;
        let instance = Self {
            backend: DatabaseBackend::ReadWrite(database),
            db_path: None,
        };
        instance.initialize_with_legacy(&[])?;
        Ok(instance)
    }

    /// Open the default unified database in read-only mode, returning `Ok(None)` if it does not exist yet.
    ///
    /// # Errors
    /// Returns an error if an existing database cannot be opened.
    pub fn open_read_only() -> Result<Option<Self>> {
        let path = store::database_path()?;
        Self::open_read_only_at(&path)
    }

    /// Open a database at `path` in read-only mode, returning `Ok(None)` if `path` does not exist.
    ///
    /// # Errors
    /// Returns an error if an existing database cannot be opened.
    pub fn open_read_only_at(path: &Path) -> Result<Option<Self>> {
        let resolved = store::resolve_unified_database_paths(path, &[LEGACY_VCONVERT_DB])?;
        let Some(database) = store::open_read_only_at(&resolved.destination)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            backend: DatabaseBackend::ReadOnly(database),
            db_path: Some(resolved.destination),
        }))
    }

    /// Return the on-disk path of this open database, or `None` for an in-memory database.
    #[must_use]
    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    /// Insert or update a pending file entry (defaulting `movie_mode` to `false`).
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn upsert_pending_file(
        &self,
        path: &Path,
        extension: &str,
        info: &VideoInfo,
        action: PendingAction,
    ) -> Result<i64> {
        self.upsert_pending_file_with_mode(path, extension, info, action, false)
    }

    /// Insert or update a pending file entry with explicit movie-mode state.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn upsert_pending_file_with_mode(
        &self,
        path: &Path,
        extension: &str,
        info: &VideoInfo,
        action: PendingAction,
        movie_mode: bool,
    ) -> Result<i64> {
        let Some(path_str) = path.to_str() else {
            return Ok(0);
        };
        let now = unix_now_secs();
        let (modified_time, modified_time_ns, disk_size_bytes) = read_file_disk_metadata(path);
        let entry = PreparedPendingEntry {
            path_str,
            extension: extension.to_lowercase(),
            info,
            action,
            modified_time,
            modified_time_ns,
            disk_size_bytes,
        };

        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin pending file write transaction")?;
        let row_id = {
            let mut pending_table = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
            let mut meta_table = write_txn
                .open_table(PENDING_META_TABLE)
                .context("Failed to open vconvert_pending_meta table")?;
            upsert_pending_in_tables(&mut pending_table, &mut meta_table, &entry, movie_mode, now)?
        };
        write_txn
            .commit()
            .context("Failed to commit pending file write transaction")?;

        Ok(row_id)
    }

    /// Insert or update multiple pending files in a single write transaction.
    ///
    /// All filesystem metadata reads happen before opening the write transaction.
    ///
    /// # Errors
    /// Returns an error if the transaction cannot be started or committed.
    pub fn batch_upsert_pending_files(
        &mut self,
        entries: &[(&Path, &str, &VideoInfo, PendingAction)],
    ) -> Result<usize> {
        self.batch_upsert_pending_files_with_mode(entries, false)
    }

    /// Insert or update multiple pending files with explicit movie-mode state in a single write transaction.
    ///
    /// # Errors
    /// Returns an error if the transaction cannot be started or committed.
    pub fn batch_upsert_pending_files_with_mode(
        &mut self,
        entries: &[(&Path, &str, &VideoInfo, PendingAction)],
        movie_mode: bool,
    ) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }

        // Collect all filesystem stat calls in parallel before taking the write transaction.
        // The collected entries keep the input order.
        let prepared: Vec<PreparedPendingEntry<'_>> = entries
            .par_iter()
            .filter_map(|&(path, extension, info, action)| {
                let path_str = path.to_str()?;
                let (modified_time, modified_time_ns, disk_size_bytes) = read_file_disk_metadata(path);
                Some(PreparedPendingEntry {
                    path_str,
                    extension: extension.to_lowercase(),
                    info,
                    action,
                    modified_time,
                    modified_time_ns,
                    disk_size_bytes,
                })
            })
            .collect();

        if prepared.is_empty() {
            return Ok(0);
        }

        let now = unix_now_secs();
        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin pending files batch transaction")?;
        let mut count = 0;

        {
            let mut pending_table = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
            let mut meta_table = write_txn
                .open_table(PENDING_META_TABLE)
                .context("Failed to open vconvert_pending_meta table")?;
            for entry in &prepared {
                let entry_movie_mode = movie_mode || entry.action == PendingAction::SubtitleMux;
                let _ = upsert_pending_in_tables(&mut pending_table, &mut meta_table, entry, entry_movie_mode, now)?;
                count += 1;
            }
        }

        write_txn
            .commit()
            .context("Failed to commit pending files batch transaction")?;
        Ok(count)
    }

    /// Atomically claim a specific pending file row for `owner_id` if unclaimed or lease-expired.
    ///
    /// Returns `Ok(true)` if the claim succeeded or is already held by `owner_id`,
    /// and `Ok(false)` if another worker holds a live claim or the row no longer exists.
    ///
    /// # Errors
    /// Returns an error if the database transaction fails.
    pub fn claim_pending_file(&mut self, path: &Path, owner_id: &str, lease_ttl_secs: i64) -> Result<bool> {
        let Some(path_str) = path.to_str() else {
            return Ok(false);
        };
        let now = unix_now_secs();
        let stale_before = now.saturating_sub(lease_ttl_secs);
        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin claim_pending_file transaction")?;
        let claimed = {
            let mut table = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
            let existing = table
                .get(path_str)
                .context("Failed to read pending file for claim")?
                .map(|guard| decode_pending(guard.value()))
                .transpose()?;
            if let Some(mut record) = existing {
                let can_claim = record.claimed_by.is_none()
                    || record.claimed_by.as_deref() == Some(owner_id)
                    || record.claimed_at.unwrap_or(0) <= stale_before;
                if can_claim {
                    record.claimed_by = Some(owner_id.to_owned());
                    record.claimed_at = Some(now);
                    let encoded = encode_pending(&record)?;
                    table
                        .insert(path_str, encoded.as_slice())
                        .context("Failed to persist pending file claim")?;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        write_txn
            .commit()
            .context("Failed to commit claim_pending_file transaction")?;
        Ok(claimed)
    }

    /// Release a pending-file claim owned by `owner_id`.
    ///
    /// # Errors
    /// Returns an error if the update fails.
    pub fn release_pending_claim(&mut self, path: &Path, owner_id: &str) -> Result<()> {
        let Some(path_str) = path.to_str() else {
            return Ok(());
        };
        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin release_pending_claim transaction")?;
        {
            let mut table = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
            let existing = table
                .get(path_str)
                .context("Failed to read pending file for claim release")?
                .map(|guard| decode_pending(guard.value()))
                .transpose()?;
            if let Some(mut record) = existing
                && record.claimed_by.as_deref() == Some(owner_id)
            {
                record.claimed_by = None;
                record.claimed_at = None;
                let encoded = encode_pending(&record)?;
                table
                    .insert(path_str, encoded.as_slice())
                    .context("Failed to persist claim release")?;
            }
        }
        write_txn
            .commit()
            .context("Failed to commit release_pending_claim transaction")?;
        Ok(())
    }

    /// Release every pending-file claim owned by `owner_id`.
    ///
    /// # Errors
    /// Returns an error if the update fails.
    pub fn release_all_pending_claims(&mut self, owner_id: &str) -> Result<usize> {
        release_claims_in_database(self.require_writable()?, owner_id)
    }

    /// Get pending files with optional filtering.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_pending_files(&self, filter: &PendingFileFilter) -> Result<Vec<PendingFile>> {
        let read_txn = self.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, PENDING_FILES_TABLE)? else {
            return Ok(Vec::new());
        };

        let mut files = Vec::new();
        for entry in table.iter().context("Failed to iterate pending_files")? {
            let (key, value) = entry.context("Failed to read pending_files entry")?;
            let record = decode_pending(value.value())?;
            let pending = stored_to_pending_file(key.value(), record);
            if matches_pending_filter(&pending, filter) {
                files.push(pending);
            }
        }

        if !filter.include.is_empty() || !filter.exclude.is_empty() {
            if let Ok(name_filter) = cli_tools_common::NameFilter::new(&filter.include, &filter.exclude) {
                files.retain(|file| name_filter.matches_path(&file.full_path));
            } else {
                files.retain(|file| {
                    let stem = cli_tools_common::path_to_file_stem_string(&file.full_path);
                    if filter.exclude.iter().any(|pattern| stem.contains(pattern)) {
                        return false;
                    }
                    filter.include.is_empty() || filter.include.iter().any(|pattern| stem.contains(pattern))
                });
            }
        }

        sort_pending_files(&mut files, filter.sort);

        if let Some(limit) = filter.limit {
            files.truncate(limit);
        }

        Ok(files)
    }

    /// Get a single pending file by path.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_pending_file(&self, path: &Path) -> Result<Option<PendingFile>> {
        let Some(path_str) = path.to_str() else {
            return Ok(None);
        };
        let read_txn = self.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, PENDING_FILES_TABLE)? else {
            return Ok(None);
        };
        let Some(guard) = table.get(path_str).context("Failed to query pending file")? else {
            return Ok(None);
        };
        let record = decode_pending(guard.value())?;
        Ok(Some(stored_to_pending_file(path_str, record)))
    }

    /// Remove a pending file by path.
    ///
    /// Returns `true` if a file was removed.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn remove_pending_file(&self, path: &Path) -> Result<bool> {
        let Some(path_str) = path.to_str() else {
            return Ok(false);
        };
        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin remove_pending_file transaction")?;
        let removed = {
            let mut table = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
            table
                .remove(path_str)
                .context("Failed to remove pending file")?
                .is_some()
        };
        write_txn
            .commit()
            .context("Failed to commit remove_pending_file transaction")?;
        Ok(removed)
    }

    /// Remove a pending file by ID.
    ///
    /// Returns `true` if a file was removed.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn remove_pending_file_by_id(&self, id: i64) -> Result<bool> {
        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin remove_pending_file_by_id transaction")?;
        let removed = {
            let mut table = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
            let matching_key = {
                let mut found = None;
                for entry in table.iter().context("Failed to iterate pending_files")? {
                    let (key, value) = entry.context("Failed to read pending_files entry")?;
                    let record = decode_pending(value.value())?;
                    if record.id == id {
                        found = Some(key.value().to_owned());
                        break;
                    }
                }
                found
            };
            if let Some(key) = matching_key {
                table
                    .remove(key.as_str())
                    .context("Failed to remove pending file by id")?
                    .is_some()
            } else {
                false
            }
        };
        write_txn
            .commit()
            .context("Failed to commit remove_pending_file_by_id transaction")?;
        Ok(removed)
    }

    /// Remove the pending rows of files that are missing from a mounted volume or changed since their scan.
    ///
    /// Every row is loaded once and its disk state read with one metadata call per file,
    /// in parallel and outside the write transaction.
    /// Paths on offline or unmounted drives are kept.
    /// The stale rows are then deleted in one write transaction.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn remove_stale_pending_files(&mut self) -> Result<StalePendingCounts> {
        let files = self.get_pending_files(&PendingFileFilter::default())?;
        let disk_states: Vec<(String, PendingDiskState)> = files
            .par_iter()
            .filter_map(|file| Some((file.full_path.to_str()?.to_owned(), file.disk_state())))
            .collect();
        let mut missing_paths = Vec::new();
        let mut changed_paths = Vec::new();
        for (path, state) in disk_states {
            match state {
                PendingDiskState::Missing => missing_paths.push(path),
                PendingDiskState::Changed => changed_paths.push(path),
                PendingDiskState::Unavailable | PendingDiskState::Current(_) => {}
            }
        }
        if missing_paths.is_empty() && changed_paths.is_empty() {
            return Ok(StalePendingCounts::default());
        }

        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin remove_stale_pending_files transaction")?;
        let mut counts = StalePendingCounts::default();
        {
            let mut table = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
            for path in &missing_paths {
                if table
                    .remove(path.as_str())
                    .context("Failed to remove missing pending file")?
                    .is_some()
                {
                    counts.missing += 1;
                }
            }
            for path in &changed_paths {
                if table
                    .remove(path.as_str())
                    .context("Failed to remove changed pending file")?
                    .is_some()
                {
                    counts.changed += 1;
                }
            }
        }
        write_txn
            .commit()
            .context("Failed to commit remove_stale_pending_files transaction")?;
        Ok(counts)
    }

    /// Clear all pending files from the database.
    ///
    /// Returns the number of files removed.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn clear(&self) -> Result<usize> {
        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin clear pending_files transaction")?;
        let removed = {
            let mut table = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
            let keys: Vec<String> = table
                .iter()
                .context("Failed to iterate pending_files")?
                .map(|entry| entry.map(|(key, _)| key.value().to_owned()))
                .collect::<std::result::Result<Vec<_>, _>>()
                .context("Failed to collect pending_files keys")?;
            let count = keys.len();
            for key in keys {
                let _ = table
                    .remove(key.as_str())
                    .context("Failed to remove pending_files key")?;
            }
            count
        };
        write_txn
            .commit()
            .context("Failed to commit clear pending_files transaction")?;
        Ok(removed)
    }

    /// Get statistics about the database contents.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_stats(&self) -> Result<DatabaseStats> {
        let mut stats = DatabaseStats::default();
        let read_txn = self.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, PENDING_FILES_TABLE)? else {
            return Ok(stats);
        };

        for entry in table.iter().context("Failed to iterate pending_files")? {
            let (_, value) = entry.context("Failed to read pending_files entry")?;
            let record = decode_pending(value.value())?;
            stats.total_files += 1;
            stats.total_size += record.size_bytes;
            match record.action {
                PendingAction::Convert => stats.convert_count += 1,
                PendingAction::Remux => stats.remux_count += 1,
                PendingAction::SubtitleMux => stats.subtitle_mux_count += 1,
            }
        }

        Ok(stats)
    }

    /// Get statistics grouped by file extension.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_extension_stats(&self) -> Result<Vec<ExtensionStats>> {
        let read_txn = self.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, PENDING_FILES_TABLE)? else {
            return Ok(Vec::new());
        };

        let mut by_extension: HashMap<String, (u64, u64)> = HashMap::new();
        for entry in table.iter().context("Failed to iterate pending_files")? {
            let (_, value) = entry.context("Failed to read pending_files entry")?;
            let record = decode_pending(value.value())?;
            let totals = by_extension.entry(record.extension).or_insert((0, 0));
            totals.0 += 1;
            totals.1 += record.size_bytes;
        }

        let mut stats: Vec<ExtensionStats> = by_extension
            .into_iter()
            .map(|(extension, (count, total_size))| ExtensionStats {
                extension,
                count,
                total_size,
            })
            .collect();
        stats.sort_by(|left, right| {
            Reverse(left.count)
                .cmp(&Reverse(right.count))
                .then_with(|| left.extension.cmp(&right.extension))
        });
        Ok(stats)
    }

    /// Get list of unique extensions in the database.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    #[cfg(test)]
    pub fn get_extensions(&self) -> Result<Vec<String>> {
        let read_txn = self.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, PENDING_FILES_TABLE)? else {
            return Ok(Vec::new());
        };

        let mut extensions = BTreeSet::new();
        for entry in table.iter().context("Failed to iterate pending_files")? {
            let (_, value) = entry.context("Failed to read pending_files entry")?;
            let record = decode_pending(value.value())?;
            extensions.insert(record.extension);
        }
        Ok(extensions.into_iter().collect())
    }

    /// Begin a read transaction against the underlying database.
    pub(super) fn begin_read(&self) -> Result<ReadTransaction> {
        match &self.backend {
            DatabaseBackend::ReadWrite(database) => database.begin_read(),
            DatabaseBackend::ReadOnly(database) => database.begin_read(),
        }
        .context("Failed to begin read transaction on vconvert database")
    }

    /// Return a writable database reference or an error if opened read-only.
    pub(super) fn require_writable(&self) -> Result<&RedbDatabase> {
        match &self.backend {
            DatabaseBackend::ReadWrite(database) => Ok(database),
            DatabaseBackend::ReadOnly(_) => anyhow::bail!("vconvert database was opened read-only"),
        }
    }

    /// Get the database path for display purposes.
    #[must_use]
    pub fn path() -> PathBuf {
        store::database_path().unwrap_or_else(|_| PathBuf::from(store::DATABASE_FILENAME))
    }

    /// Inspect whether legacy `vconvert`
    /// or shared media cache `SQLite` state is waiting to migrate into the default unified `cli-tools.redb` database
    /// without creating or mutating any files.
    ///
    /// # Errors
    /// Returns an error if the database path cannot be resolved or inspected.
    pub fn pending_migration() -> Result<Option<store::PendingMigrationInfo>> {
        let path = store::database_path()?;
        Self::pending_migration_at(&path)
    }

    /// Inspect whether legacy `vconvert` or shared media cache `SQLite` state is waiting to migrate at `path`
    /// without creating or mutating any files.
    ///
    /// # Errors
    /// Returns an error if database paths cannot be resolved or inspected.
    pub fn pending_migration_at(path: &Path) -> Result<Option<store::PendingMigrationInfo>> {
        if let Some(info) = store::pending_unified_component_migration(
            path,
            &[LEGACY_VCONVERT_DB],
            PENDING_COMPONENT,
            &["pending_files"],
        )? {
            return Ok(Some(info));
        }
        store::pending_unified_component_migration(
            path,
            &[LEGACY_VCONVERT_DB],
            "media_cache",
            &["scanned_files", "file_hashes"],
        )
    }

    /// Release every pending-file claim owned by `owner_id` in the database at `db_path`.
    ///
    /// Intended for forced-exit cleanup paths that only hold the database path and owner ID.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or updated.
    pub fn release_all_pending_claims_in_db(db_path: &Path, owner_id: &str) -> Result<usize> {
        let resolved = store::resolve_unified_database_paths(db_path, &[LEGACY_VCONVERT_DB])?;
        if !resolved.destination.is_file() {
            return Ok(0);
        }
        let database = store::open_at(&resolved.destination)?;
        release_claims_in_database(&database, owner_id)
    }

    /// Initialize shared media cache and `pending_files` schemas via versioned migrations.
    ///
    /// Legacy `pending_files` rows are imported inside the initial migration transaction
    /// so a failed import rolls back cleanly instead of recording the schema version as initialized.
    fn initialize_with_legacy(&self, legacy_paths: &[PathBuf]) -> Result<()> {
        let database = self.require_writable()?;
        ensure_media_cache_schema(database, legacy_paths)?;

        store::migrate_component(
            database,
            PENDING_COMPONENT,
            PENDING_SCHEMA_VERSION,
            |write_txn, current_version| {
                if current_version < 1 {
                    #[cfg(feature = "legacy-sqlite-import")]
                    {
                        cli_tools_db::locks::ensure_no_active_legacy_workers(legacy_paths)?;
                        let mut pending = write_txn
                            .open_table(PENDING_FILES_TABLE)
                            .context("Failed to create pending_files table")?;
                        let mut meta = write_txn
                            .open_table(PENDING_META_TABLE)
                            .context("Failed to create vconvert_pending_meta table")?;
                        let authoritative = legacy_sqlite::select_authoritative_legacy_sources(
                            legacy_paths,
                            PENDING_COMPONENT,
                            &["pending_files"],
                        )?;
                        for legacy_path in &authoritative {
                            import_legacy_pending_files(legacy_path, &mut pending, &mut meta)?;
                        }
                    }
                    #[cfg(not(feature = "legacy-sqlite-import"))]
                    {
                        let _ = legacy_paths;
                        let _ = write_txn
                            .open_table(PENDING_FILES_TABLE)
                            .context("Failed to create pending_files table")?;
                        let _ = write_txn
                            .open_table(PENDING_META_TABLE)
                            .context("Failed to create vconvert_pending_meta table")?;
                    }
                }
                Ok(())
            },
        )
    }

    #[cfg(test)]
    fn initialize(&self) -> Result<()> {
        self.initialize_with_legacy(&[])
    }
}

impl PendingFile {
    /// Convert to `VideoInfo` for processing.
    #[must_use]
    pub fn to_video_info(&self) -> VideoInfo {
        VideoInfo {
            codec: self.codec.clone(),
            bitrate_kbps: self.bitrate_kbps,
            size_bytes: self.size_bytes,
            duration: self.duration,
            width: self.width,
            height: self.height,
            frames_per_second: self.frames_per_second,
            bit_depth: self.bit_depth.max(8),
            warning: None,
        }
    }

    /// The state of the file on disk, read with one metadata call.
    ///
    /// A file that cannot be found is missing only when its volume is mounted,
    /// the same rule as `is_definitively_missing`.
    /// A readable path is changed when `is_changed_on_disk` holds for it,
    /// and current only when it is also a regular file.
    #[must_use]
    pub fn disk_state(&self) -> PendingDiskState {
        match std::fs::metadata(&self.full_path) {
            Ok(metadata) if self.is_changed_from(&metadata) => PendingDiskState::Changed,
            Ok(metadata) if metadata.is_file() => PendingDiskState::Current(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && mount_root_is_available(&self.full_path) => {
                PendingDiskState::Missing
            }
            Ok(_) | Err(_) => PendingDiskState::Unavailable,
        }
    }

    /// Whether the file on disk has a different size or modification time than when it was scanned.
    ///
    /// Compare the stored size independently of the timestamp, using signed nanoseconds when available.
    /// Files whose metadata cannot be read count as unchanged here.
    #[must_use]
    pub fn is_changed_on_disk(&self) -> bool {
        std::fs::metadata(&self.full_path).is_ok_and(|metadata| self.is_changed_from(&metadata))
    }

    /// Whether `metadata` of the file differs in size or modification time from the values recorded at the scan.
    fn is_changed_from(&self, metadata: &std::fs::Metadata) -> bool {
        if let Some(stored_disk_size) = self.disk_size_bytes
            && metadata.len() != stored_disk_size
        {
            return true;
        }
        let Ok(modified) = metadata.modified() else {
            return false;
        };
        if self.modified_time_ns != 0 {
            return system_time_to_unix_nanos(modified) != self.modified_time_ns;
        }
        self.modified_time.is_some_and(|stored_secs| {
            modified
                .duration_since(SystemTime::UNIX_EPOCH)
                .ok()
                .and_then(|duration| i64::try_from(duration.as_secs()).ok())
                != Some(stored_secs)
        })
    }
}

impl std::fmt::Display for DatabaseStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Database Statistics:")?;
        writeln!(f, "  Total files:    {}", self.total_files)?;
        writeln!(f, "  To convert:     {}", self.convert_count)?;
        writeln!(f, "  To remux:       {}", self.remux_count)?;
        writeln!(f, "  To subtitle mux: {}", self.subtitle_mux_count)?;
        write!(
            f,
            "  Total size:     {}",
            cli_tools_common::format_size(self.total_size)
        )
    }
}

impl std::fmt::Display for ExtensionStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            ".{:<3} {:>4} files  {}",
            self.extension,
            self.count,
            cli_tools_common::format_size(self.total_size)
        )
    }
}

impl PendingAction {
    /// Parse action from string.
    #[cfg(any(feature = "legacy-sqlite-import", test))]
    fn from_str(value: &str) -> Self {
        match value {
            "remux" => Self::Remux,
            "subtitle_mux" => Self::SubtitleMux,
            // Default to Convert for unknown values
            _ => Self::Convert,
        }
    }

    /// Convert action to string for database storage.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Convert => "convert",
            Self::Remux => "remux",
            Self::SubtitleMux => "subtitle_mux",
        }
    }
}

impl std::fmt::Display for PendingAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// File modification time in signed nanoseconds relative to the Unix epoch, or `0` if unavailable.
pub(crate) fn file_modified_time_ns(path: &Path) -> i64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .map_or(0, system_time_to_unix_nanos)
}

/// Encode a [`StoredPendingFile`] with `postcard`.
fn encode_pending(record: &StoredPendingFile) -> Result<Vec<u8>> {
    postcard::to_stdvec(record).context("Failed to serialize pending file record")
}

/// Decode a [`StoredPendingFile`] from `postcard` bytes.
fn decode_pending(bytes: &[u8]) -> Result<StoredPendingFile> {
    postcard::from_bytes(bytes).context("Failed to deserialize pending file record")
}

/// Allocate the next monotonic ID from `vconvert_pending_meta`.
fn allocate_next_id(meta: &mut redb::Table<'_, &str, u64>) -> Result<i64> {
    let next = meta
        .get(NEXT_ID_KEY)
        .context("Failed to read next pending ID")?
        .map_or(1u64, |guard| guard.value());
    meta.insert(NEXT_ID_KEY, next.saturating_add(1))
        .context("Failed to advance next pending ID")?;
    Ok(i64::try_from(next).unwrap_or(i64::MAX))
}

/// Insert or update a single pending file inside open write tables, preserving its ID and claim if present.
fn upsert_pending_in_tables(
    pending_table: &mut redb::Table<'_, &str, &[u8]>,
    meta_table: &mut redb::Table<'_, &str, u64>,
    entry: &PreparedPendingEntry<'_>,
    movie_mode: bool,
    now: i64,
) -> Result<i64> {
    let existing = pending_table
        .get(entry.path_str)
        .context("Failed to read existing pending file")?
        .map(|guard| decode_pending(guard.value()))
        .transpose()?;

    let (id, created_time, claimed_by, claimed_at) = if let Some(prev) = existing {
        (prev.id, prev.created_time, prev.claimed_by, prev.claimed_at)
    } else {
        (allocate_next_id(meta_table)?, now, None, None)
    };

    let record = StoredPendingFile {
        id,
        extension: entry.extension.clone(),
        codec: entry.info.codec.clone(),
        bitrate_kbps: entry.info.bitrate_kbps,
        size_bytes: entry.info.size_bytes,
        duration: entry.info.duration,
        width: entry.info.width,
        height: entry.info.height,
        frames_per_second: entry.info.frames_per_second,
        bit_depth: entry.info.bit_depth,
        action: entry.action,
        movie_mode,
        claimed_by,
        claimed_at,
        created_time,
        modified_time: entry.modified_time,
        modified_time_ns: entry.modified_time_ns,
        disk_size_bytes: entry.disk_size_bytes,
    };
    let encoded = encode_pending(&record)?;
    pending_table
        .insert(entry.path_str, encoded.as_slice())
        .context("Failed to insert pending file")?;
    Ok(id)
}

/// Release every pending-file claim owned by `owner_id` inside `database`.
fn release_claims_in_database(database: &RedbDatabase, owner_id: &str) -> Result<usize> {
    let write_txn = database
        .begin_write()
        .context("Failed to begin release_all_pending_claims transaction")?;
    let released = {
        let mut table = write_txn
            .open_table(PENDING_FILES_TABLE)
            .context("Failed to open pending_files table")?;
        let mut updates: Vec<(String, StoredPendingFile)> = Vec::new();
        for entry in table.iter().context("Failed to iterate pending_files")? {
            let (key, value) = entry.context("Failed to read pending_files entry")?;
            let mut record = decode_pending(value.value())?;
            if record.claimed_by.as_deref() == Some(owner_id) {
                record.claimed_by = None;
                record.claimed_at = None;
                updates.push((key.value().to_owned(), record));
            }
        }
        let count = updates.len();
        for (key, record) in updates {
            let encoded = encode_pending(&record)?;
            table
                .insert(key.as_str(), encoded.as_slice())
                .context("Failed to clear pending file claim")?;
        }
        count
    };
    write_txn
        .commit()
        .context("Failed to commit release_all_pending_claims transaction")?;
    Ok(released)
}

/// Convert a [`StoredPendingFile`] and its key path into a [`PendingFile`].
fn stored_to_pending_file(full_path: &str, record: StoredPendingFile) -> PendingFile {
    PendingFile {
        id: record.id,
        full_path: PathBuf::from(full_path),
        extension: record.extension,
        codec: record.codec,
        bitrate_kbps: record.bitrate_kbps,
        size_bytes: record.size_bytes,
        duration: record.duration,
        width: record.width,
        height: record.height,
        frames_per_second: record.frames_per_second,
        bit_depth: record.bit_depth,
        action: record.action,
        movie_mode: record.movie_mode,
        claimed_by: record.claimed_by,
        claimed_at: record.claimed_at,
        created_time: record.created_time,
        modified_time: record.modified_time,
        modified_time_ns: record.modified_time_ns,
        disk_size_bytes: record.disk_size_bytes,
    }
}

/// Check whether `file` satisfies the non-pattern criteria of `filter`.
fn matches_pending_filter(file: &PendingFile, filter: &PendingFileFilter) -> bool {
    if let Some(action) = filter.action
        && file.action != action
    {
        return false;
    }

    if !filter.extensions.is_empty()
        && !filter
            .extensions
            .iter()
            .any(|ext| ext.eq_ignore_ascii_case(&file.extension))
    {
        return false;
    }

    if !filter.path_prefixes.is_empty()
        && !filter
            .path_prefixes
            .iter()
            .any(|prefix| file.full_path.starts_with(prefix))
    {
        return false;
    }

    if file.action == PendingAction::Convert {
        if let Some(min_bitrate) = filter.min_bitrate
            && file.bitrate_kbps < min_bitrate.threshold(file.width, file.height, file.frames_per_second)
        {
            return false;
        }
        if let Some(max_bitrate) = filter.max_bitrate
            && file.bitrate_kbps > max_bitrate
        {
            return false;
        }
        if let Some(min_duration) = filter.min_duration
            && file.duration < min_duration
        {
            return false;
        }
        if let Some(max_duration) = filter.max_duration
            && file.duration > max_duration
        {
            return false;
        }
        if let Some(min_resolution) = filter.min_resolution
            && equivalent_height(file.width, file.height) < u64::from(min_resolution)
        {
            return false;
        }
    }

    true
}

/// Compute the conversion impact score `(bitrate_kbps / frames_per_second) * duration`.
#[expect(
    clippy::cast_precision_loss,
    reason = "bitrate values are small enough that f64 preserves full sorting precision"
)]
fn conversion_impact(file: &PendingFile) -> f64 {
    if file.frames_per_second > 0.0 {
        (file.bitrate_kbps as f64 / file.frames_per_second) * file.duration
    } else {
        0.0
    }
}

/// Sort `files` according to `sort`, defaulting to `(action ASC, size_bytes DESC)`.
fn sort_pending_files(files: &mut [PendingFile], sort: Option<SortOrder>) {
    match sort {
        None => files.sort_by(|left, right| {
            left.action
                .as_str()
                .cmp(right.action.as_str())
                .then_with(|| right.size_bytes.cmp(&left.size_bytes))
        }),
        Some(SortOrder::Bitrate) => files.sort_by_key(|file| std::cmp::Reverse(file.bitrate_kbps)),
        Some(SortOrder::Size) => files.sort_by_key(|file| std::cmp::Reverse(file.size_bytes)),
        Some(SortOrder::SizeAsc) => files.sort_by_key(|file| file.size_bytes),
        Some(SortOrder::Duration) => files.sort_by(|left, right| right.duration.total_cmp(&left.duration)),
        Some(SortOrder::DurationAsc) => files.sort_by(|left, right| left.duration.total_cmp(&right.duration)),
        Some(SortOrder::Resolution) => files.sort_by(|left, right| {
            let left_pixels = u64::from(left.width) * u64::from(left.height);
            let right_pixels = u64::from(right.width) * u64::from(right.height);
            right_pixels.cmp(&left_pixels)
        }),
        Some(SortOrder::ResolutionAsc) => files.sort_by(|left, right| {
            let left_pixels = u64::from(left.width) * u64::from(left.height);
            let right_pixels = u64::from(right.width) * u64::from(right.height);
            left_pixels.cmp(&right_pixels)
        }),
        Some(SortOrder::Impact) => {
            files.sort_by(|left, right| conversion_impact(right).total_cmp(&conversion_impact(left)));
        }
        Some(SortOrder::Name) => {
            files.sort_by(|left, right| left.full_path.to_string_lossy().cmp(&right.full_path.to_string_lossy()));
        }
    }
}

/// Copy `pending_files` rows from a legacy `SQLite` database file into `redb` during initial migration.
#[cfg(feature = "legacy-sqlite-import")]
fn import_legacy_pending_files(
    legacy_path: &Path,
    pending_table: &mut redb::Table<'_, &str, &[u8]>,
    meta_table: &mut redb::Table<'_, &str, u64>,
) -> Result<()> {
    let Some(connection) = legacy_sqlite::open_legacy_read_only(legacy_path)? else {
        return Ok(());
    };
    if !legacy_sqlite::table_exists(&connection, "pending_files")? {
        return Ok(());
    }

    let has_bit_depth = legacy_sqlite::column_exists(&connection, "pending_files", "bit_depth")?;
    let has_mtime_ns = legacy_sqlite::column_exists(&connection, "pending_files", "modified_time_ns")?;
    let has_disk_size = legacy_sqlite::column_exists(&connection, "pending_files", "disk_size_bytes")?;
    let has_movie_mode = legacy_sqlite::column_exists(&connection, "pending_files", "movie_mode")?;
    let bit_depth_expr = if has_bit_depth { "bit_depth" } else { "0" };
    let mtime_ns_expr = if has_mtime_ns { "modified_time_ns" } else { "0" };
    let disk_size_expr = if has_disk_size { "disk_size_bytes" } else { "NULL" };
    let movie_mode_expr = if has_movie_mode {
        "movie_mode"
    } else {
        "CASE WHEN action = 'subtitle_mux' THEN 1 ELSE 0 END"
    };

    let sql = format!(
        "SELECT full_path, extension, codec, bitrate_kbps, size_bytes, duration, width, height,
                frames_per_second, {bit_depth_expr}, action, {movie_mode_expr},
                created_time, modified_time, {mtime_ns_expr}, {disk_size_expr}
         FROM pending_files
         WHERE frames_per_second >= 1.0 AND frames_per_second <= 240.0"
    );
    let mut statement = connection.prepare(&sql).with_context(|| {
        format!(
            "Failed to prepare legacy pending_files query on {}",
            legacy_path.display()
        )
    })?;
    let rows = statement
        .query_map([], |row| {
            let action_str: String = row.get(10)?;
            Ok((
                row.get::<_, String>(0)?,
                StoredPendingFile {
                    id: 0,
                    extension: row.get(1)?,
                    codec: row.get(2)?,
                    bitrate_kbps: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                    size_bytes: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
                    duration: row.get(5)?,
                    width: u32::try_from(row.get::<_, i64>(6)?).unwrap_or(0),
                    height: u32::try_from(row.get::<_, i64>(7)?).unwrap_or(0),
                    frames_per_second: row.get(8)?,
                    bit_depth: u8::try_from(row.get::<_, i64>(9)?).unwrap_or(0),
                    action: PendingAction::from_str(&action_str),
                    movie_mode: row.get::<_, i64>(11)? != 0,
                    claimed_by: None,
                    claimed_at: None,
                    created_time: row.get(12)?,
                    modified_time: row.get(13)?,
                    modified_time_ns: row.get(14)?,
                    disk_size_bytes: row.get::<_, Option<i64>>(15)?.and_then(|size| u64::try_from(size).ok()),
                },
            ))
        })
        .with_context(|| format!("Failed to read legacy pending_files from {}", legacy_path.display()))?;

    let mut seen_paths = HashSet::new();
    for row in rows {
        let (full_path, mut record) = row.context("Failed to decode legacy pending_files row")?;
        if !seen_paths.insert(full_path.clone()) {
            continue;
        }
        if pending_table
            .get(full_path.as_str())
            .context("Failed to check existing pending file during legacy import")?
            .is_some()
        {
            continue;
        }
        record.id = allocate_next_id(meta_table)?;
        let encoded = encode_pending(&record)?;
        pending_table
            .insert(full_path.as_str(), encoded.as_slice())
            .context("Failed to insert legacy pending file")?;
    }

    Ok(())
}

/// Read modified time (seconds and nanoseconds) and disk size in a single `stat()` call.
fn read_file_disk_metadata(path: &Path) -> (Option<i64>, i64, Option<u64>) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return (None, 0, None);
    };
    let disk_size = Some(metadata.len());
    let Ok(modified) = metadata.modified() else {
        return (None, 0, disk_size);
    };
    let modified_secs = modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok());
    let modified_ns = system_time_to_unix_nanos(modified);
    (modified_secs, modified_ns, disk_size)
}

/// Current Unix timestamp in seconds.
fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
}

/// Convert a [`SystemTime`] to signed nanoseconds relative to the Unix epoch.
fn system_time_to_unix_nanos(time: SystemTime) -> i64 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX),
        Err(error) => {
            let before_epoch = error.duration().as_nanos();
            i64::try_from(before_epoch).map_or(i64::MIN, |nanos| -nanos)
        }
    }
}

#[cfg(test)]
mod test_database {
    #[cfg(unix)]
    use std::ffi::OsStr;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    fn create_test_video_info() -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8000,
            size_bytes: 1_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        }
    }

    #[test]
    fn test_open_in_memory() {
        let database = Database::open_in_memory();
        assert!(database.is_ok());
    }

    #[test]
    fn initialize_preserves_shared_scan_cache_rows_written_by_dupefind() {
        let database = Database::open_in_memory().expect("open initial");
        {
            let write_txn = database.require_writable().unwrap().begin_write().unwrap();
            {
                let mut table = write_txn
                    .open_table(cli_tools_media::scan_cache::SCANNED_FILES_TABLE)
                    .unwrap();
                table
                    .insert(
                        "/videos/dupefind_entry.mkv",
                        &cli_tools_media::scan_cache::ScannedFileRecord {
                            size_bytes: 5000,
                            codec: "hevc".to_string(),
                            bitrate_kbps: 4000,
                            duration: 60.0,
                            width: 1920,
                            height: 1080,
                            coded_width: 0,
                            coded_height: 0,
                            rotation: 0,
                            frames_per_second: 0.0,
                            bit_depth: 0,
                            scanned_time: 100,
                            modified_time_ns: 0,
                        },
                    )
                    .unwrap();
            }
            write_txn.commit().unwrap();
        }

        database.initialize().expect("reinitialize");
        let entries = database.get_all_scanned_files().expect("read scanned");
        assert!(
            entries.contains_key("/videos/dupefind_entry.mkv"),
            "vconvert startup must not delete rows written by dupefind"
        );
    }

    #[test]
    fn pending_file_is_changed_on_disk_detects_same_second_size_change() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let file_path = temp_dir.path().join("clip.mkv");
        std::fs::write(&file_path, b"12345").expect("write initial");

        let database = Database::open_in_memory().expect("open db");
        let mut info = create_test_video_info();
        info.size_bytes = 5;
        database
            .upsert_pending_file(&file_path, "mkv", &info, PendingAction::Convert)
            .expect("insert");

        // Rewrite with different size within the same second.
        std::fs::write(&file_path, b"123456789").expect("rewrite larger");
        let pending = database
            .get_pending_file(&file_path)
            .expect("query")
            .expect("row exists");
        assert!(
            pending.is_changed_on_disk(),
            "same-second size change must be detected by is_changed_on_disk"
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_are_skipped_by_upserts() {
        let mut database = Database::open_in_memory().expect("open db");
        let bad_path = Path::new(OsStr::from_bytes(b"/videos/clip_\xff.mkv"));
        let info = create_test_video_info();

        let pending_written = database
            .batch_upsert_pending_files(&[(bad_path, "mkv", &info, PendingAction::Convert)])
            .expect("batch pending");
        assert_eq!(pending_written, 0);

        let scanned_written = database
            .batch_upsert_scanned_files(&[(bad_path, &info)])
            .expect("batch scanned");
        assert_eq!(scanned_written, 0);
    }

    #[test]
    fn test_insert_and_get_pending_file() {
        let database = Database::open_in_memory().expect("Failed to open database");
        let info = create_test_video_info();
        let path = PathBuf::from("/test/video.mp4");

        let result = database.upsert_pending_file(&path, "mp4", &info, PendingAction::Convert);
        assert!(result.is_ok());

        let files = database
            .get_pending_files(&PendingFileFilter::default())
            .expect("Failed to get files");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].full_path, path);
        assert_eq!(files[0].extension, "mp4");
        assert_eq!(files[0].codec, "h264");
        assert_eq!(files[0].action, PendingAction::Convert);
    }

    #[test]
    fn test_upsert_updates_existing() {
        let database = Database::open_in_memory().expect("Failed to open database");
        let path = PathBuf::from("/test/video.mp4");

        let info1 = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8000,
            size_bytes: 1_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        database
            .upsert_pending_file(&path, "mp4", &info1, PendingAction::Convert)
            .expect("Failed to insert");

        let info2 = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 4000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        database
            .upsert_pending_file(&path, "mp4", &info2, PendingAction::Remux)
            .expect("Failed to update");

        let files = database
            .get_pending_files(&PendingFileFilter::default())
            .expect("Failed to get files");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].codec, "hevc");
        assert_eq!(files[0].action, PendingAction::Remux);
    }

    #[test]
    fn test_filter_by_action() {
        let database = Database::open_in_memory().expect("Failed to open database");
        let info = create_test_video_info();

        database
            .upsert_pending_file(&PathBuf::from("/test/a.mp4"), "mp4", &info, PendingAction::Convert)
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/b.mkv"), "mkv", &info, PendingAction::Remux)
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/c.mp4"), "mp4", &info, PendingAction::Convert)
            .expect("Failed to insert");

        let convert_files = database
            .get_pending_files(&PendingFileFilter {
                action: Some(PendingAction::Convert),
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(convert_files.len(), 2);

        let remux_files = database
            .get_pending_files(&PendingFileFilter {
                action: Some(PendingAction::Remux),
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(remux_files.len(), 1);
    }

    #[test]
    fn test_filter_by_extension() {
        let database = Database::open_in_memory().expect("Failed to open database");
        let info = create_test_video_info();

        database
            .upsert_pending_file(&PathBuf::from("/test/a.mp4"), "mp4", &info, PendingAction::Convert)
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/b.mkv"), "mkv", &info, PendingAction::Convert)
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/c.avi"), "avi", &info, PendingAction::Convert)
            .expect("Failed to insert");

        let mp4_files = database
            .get_pending_files(&PendingFileFilter {
                extensions: vec!["mp4".to_string()],
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(mp4_files.len(), 1);

        let mp4_mkv_files = database
            .get_pending_files(&PendingFileFilter {
                extensions: vec!["mp4".to_string(), "mkv".to_string()],
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(mp4_mkv_files.len(), 2);
    }

    #[test]
    fn test_filter_by_bitrate() {
        let database = Database::open_in_memory().expect("Failed to open database");

        let info_low = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 2000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        let info_high = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 15000,
            size_bytes: 2_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        database
            .upsert_pending_file(
                &PathBuf::from("/test/low.mp4"),
                "mp4",
                &info_low,
                PendingAction::Convert,
            )
            .expect("Failed to insert");
        database
            .upsert_pending_file(
                &PathBuf::from("/test/high.mp4"),
                "mp4",
                &info_high,
                PendingAction::Convert,
            )
            .expect("Failed to insert");

        let high_bitrate = database
            .get_pending_files(&PendingFileFilter {
                min_bitrate: Some(MinimumBitrate::Fixed(10000)),
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(high_bitrate.len(), 1);
        assert_eq!(high_bitrate[0].bitrate_kbps, 15000);

        let low_bitrate = database
            .get_pending_files(&PendingFileFilter {
                max_bitrate: Some(5000),
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(low_bitrate.len(), 1);
        assert_eq!(low_bitrate[0].bitrate_kbps, 2000);
    }

    #[test]
    fn test_filter_by_duration() {
        let database = Database::open_in_memory().expect("Failed to open database");

        let info_short = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8000,
            size_bytes: 500_000_000,
            duration: 600.0, // 10 minutes
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        let info_long = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8000,
            size_bytes: 2_000_000_000,
            duration: 7200.0, // 2 hours
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        database
            .upsert_pending_file(
                &PathBuf::from("/test/short.mp4"),
                "mp4",
                &info_short,
                PendingAction::Convert,
            )
            .expect("Failed to insert");
        database
            .upsert_pending_file(
                &PathBuf::from("/test/long.mp4"),
                "mp4",
                &info_long,
                PendingAction::Convert,
            )
            .expect("Failed to insert");

        let long_videos = database
            .get_pending_files(&PendingFileFilter {
                min_duration: Some(3600.0),
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(long_videos.len(), 1);
        cli_tools_common::assert_f64_eq(long_videos[0].duration, 7200.0);
    }

    #[test]
    fn test_remove_pending_file() {
        let database = Database::open_in_memory().expect("Failed to open database");
        let info = create_test_video_info();
        let path = PathBuf::from("/test/video.mp4");

        database
            .upsert_pending_file(&path, "mp4", &info, PendingAction::Convert)
            .expect("Failed to insert");

        let removed = database.remove_pending_file(&path).expect("Failed to remove");
        assert!(removed);

        let files = database
            .get_pending_files(&PendingFileFilter::default())
            .expect("Failed to get files");
        assert!(files.is_empty());
    }

    #[test]
    fn test_clear_database() {
        let database = Database::open_in_memory().expect("Failed to open database");
        let info = create_test_video_info();

        database
            .upsert_pending_file(&PathBuf::from("/test/a.mp4"), "mp4", &info, PendingAction::Convert)
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/b.mp4"), "mp4", &info, PendingAction::Convert)
            .expect("Failed to insert");

        let cleared = database.clear().expect("Failed to clear");
        assert_eq!(cleared, 2);

        let files = database
            .get_pending_files(&PendingFileFilter::default())
            .expect("Failed to get files");
        assert!(files.is_empty());
    }

    #[test]
    fn test_get_stats() {
        let database = Database::open_in_memory().expect("Failed to open database");
        let info = create_test_video_info();

        database
            .upsert_pending_file(&PathBuf::from("/test/a.mp4"), "mp4", &info, PendingAction::Convert)
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/b.mkv"), "mkv", &info, PendingAction::Remux)
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/c.mp4"), "mp4", &info, PendingAction::Convert)
            .expect("Failed to insert");

        let stats = database.get_stats().expect("Failed to get stats");
        assert_eq!(stats.total_files, 3);
        assert_eq!(stats.convert_count, 2);
        assert_eq!(stats.remux_count, 1);
        assert_eq!(stats.total_size, 3_000_000_000);
    }

    #[test]
    fn test_get_extension_stats() {
        let database = Database::open_in_memory().expect("Failed to open database");
        let info = create_test_video_info();

        database
            .upsert_pending_file(&PathBuf::from("/test/a.mp4"), "mp4", &info, PendingAction::Convert)
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/b.mkv"), "mkv", &info, PendingAction::Convert)
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/c.mp4"), "mp4", &info, PendingAction::Convert)
            .expect("Failed to insert");

        let ext_stats = database.get_extension_stats().expect("Failed to get extension stats");
        assert_eq!(ext_stats.len(), 2);

        let mp4_stats = ext_stats.iter().find(|s| s.extension == "mp4").expect("mp4 not found");
        assert_eq!(mp4_stats.count, 2);

        let mkv_stats = ext_stats.iter().find(|s| s.extension == "mkv").expect("mkv not found");
        assert_eq!(mkv_stats.count, 1);
    }

    #[test]
    fn test_get_extensions() {
        let database = Database::open_in_memory().expect("Failed to open database");
        let info = create_test_video_info();

        database
            .upsert_pending_file(&PathBuf::from("/test/a.mp4"), "mp4", &info, PendingAction::Convert)
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/b.mkv"), "mkv", &info, PendingAction::Convert)
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/c.avi"), "avi", &info, PendingAction::Convert)
            .expect("Failed to insert");

        let extensions = database.get_extensions().expect("Failed to get extensions");
        assert_eq!(extensions.len(), 3);
        assert!(extensions.contains(&"avi".to_string()));
        assert!(extensions.contains(&"mkv".to_string()));
        assert!(extensions.contains(&"mp4".to_string()));
    }

    #[test]
    fn test_pending_action_display() {
        assert_eq!(PendingAction::Convert.to_string(), "convert");
        assert_eq!(PendingAction::Remux.to_string(), "remux");
        assert_eq!(PendingAction::SubtitleMux.to_string(), "subtitle_mux");
    }

    #[test]
    fn test_pending_action_from_str() {
        assert_eq!(PendingAction::from_str("convert"), PendingAction::Convert);
        assert_eq!(PendingAction::from_str("remux"), PendingAction::Remux);
        assert_eq!(PendingAction::from_str("subtitle_mux"), PendingAction::SubtitleMux);
        assert_eq!(PendingAction::from_str("unknown"), PendingAction::Convert);
    }

    #[test]
    fn test_to_video_info() {
        let pending = PendingFile {
            id: 1,
            full_path: PathBuf::from("/test/video.mp4"),
            extension: "mp4".to_string(),
            codec: "h264".to_string(),
            bitrate_kbps: 8000,
            size_bytes: 1_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 10,
            action: PendingAction::Convert,
            movie_mode: false,
            claimed_by: None,
            claimed_at: None,
            created_time: 0,
            modified_time: None,
            modified_time_ns: 0,
            disk_size_bytes: None,
        };

        let info = pending.to_video_info();
        assert_eq!(info.codec, "h264");
        assert_eq!(info.bitrate_kbps, 8000);
        assert_eq!(info.size_bytes, 1_000_000_000);
        cli_tools_common::assert_f64_eq(info.duration, 3600.0);
        assert_eq!(info.width, 1920);
        assert_eq!(info.height, 1080);
        cli_tools_common::assert_f64_eq(info.frames_per_second, 24.0);
        assert_eq!(info.bit_depth, 10);
    }

    #[test]
    fn test_filter_with_limit() {
        let database = Database::open_in_memory().expect("Failed to open database");
        let info = create_test_video_info();

        for i in 0..10 {
            database
                .upsert_pending_file(
                    &PathBuf::from(format!("/test/video{i}.mp4")),
                    "mp4",
                    &info,
                    PendingAction::Convert,
                )
                .expect("Failed to insert");
        }

        let limited = database
            .get_pending_files(&PendingFileFilter {
                limit: Some(5),
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(limited.len(), 5);
    }

    #[test]
    fn test_combined_filters() {
        let database = Database::open_in_memory().expect("Failed to open database");

        let info_low = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 5000,
            size_bytes: 500_000_000,
            duration: 1800.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        let info_high = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 15000,
            size_bytes: 2_000_000_000,
            duration: 7200.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        database
            .upsert_pending_file(&PathBuf::from("/test/a.mp4"), "mp4", &info_low, PendingAction::Convert)
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/b.mkv"), "mkv", &info_high, PendingAction::Convert)
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/c.mp4"), "mp4", &info_high, PendingAction::Remux)
            .expect("Failed to insert");

        // Filter: mp4 files with high bitrate that need conversion
        let filtered = database
            .get_pending_files(&PendingFileFilter {
                action: Some(PendingAction::Convert),
                extensions: vec!["mp4".to_string()],
                min_bitrate: Some(MinimumBitrate::Fixed(10000)),
                ..Default::default()
            })
            .expect("Failed to get files");
        // a.mp4 has low bitrate, c.mp4 is remux
        assert_eq!(filtered.len(), 0);

        // Filter: any file with high bitrate
        let filtered = database
            .get_pending_files(&PendingFileFilter {
                min_bitrate: Some(MinimumBitrate::Fixed(10000)),
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(filtered.len(), 2);
    }

    #[test]
    fn test_sort_by_bitrate() {
        let database = Database::open_in_memory().expect("Failed to open database");

        let info_low = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 2000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        let info_mid = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8000,
            size_bytes: 1_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        let info_high = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 15000,
            size_bytes: 2_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        database
            .upsert_pending_file(
                &PathBuf::from("/test/low.mp4"),
                "mp4",
                &info_low,
                PendingAction::Convert,
            )
            .expect("Failed to insert");
        database
            .upsert_pending_file(
                &PathBuf::from("/test/mid.mp4"),
                "mp4",
                &info_mid,
                PendingAction::Convert,
            )
            .expect("Failed to insert");
        database
            .upsert_pending_file(
                &PathBuf::from("/test/high.mp4"),
                "mp4",
                &info_high,
                PendingAction::Convert,
            )
            .expect("Failed to insert");

        // Sort by bitrate descending (highest first)
        let sorted_desc = database
            .get_pending_files(&PendingFileFilter {
                sort: Some(SortOrder::Bitrate),
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(sorted_desc.len(), 3);
        assert_eq!(sorted_desc[0].bitrate_kbps, 15000);
        assert_eq!(sorted_desc[1].bitrate_kbps, 8000);
        assert_eq!(sorted_desc[2].bitrate_kbps, 2000);
    }

    #[test]
    fn test_sort_by_name() {
        let database = Database::open_in_memory().expect("Failed to open database");
        let info = create_test_video_info();

        database
            .upsert_pending_file(
                &PathBuf::from("/test/charlie.mp4"),
                "mp4",
                &info,
                PendingAction::Convert,
            )
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/alpha.mp4"), "mp4", &info, PendingAction::Convert)
            .expect("Failed to insert");
        database
            .upsert_pending_file(&PathBuf::from("/test/bravo.mp4"), "mp4", &info, PendingAction::Convert)
            .expect("Failed to insert");

        // Sort by name ascending (alphabetical)
        let sorted = database
            .get_pending_files(&PendingFileFilter {
                sort: Some(SortOrder::Name),
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(sorted.len(), 3);
        assert!(sorted[0].full_path.to_string_lossy().contains("alpha"));
        assert!(sorted[1].full_path.to_string_lossy().contains("bravo"));
        assert!(sorted[2].full_path.to_string_lossy().contains("charlie"));
    }

    #[test]
    fn test_sort_by_impact() {
        let database = Database::open_in_memory().expect("Failed to open database");

        // Low impact: low bitrate, short duration, high fps
        // Impact = (2000 / 60) * 600 = 20,000
        let info_low = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 2000,
            size_bytes: 150_000_000,
            duration: 600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 60.0,
            bit_depth: 8,
            warning: None,
        };

        // Medium impact: medium bitrate, medium duration, normal fps
        // Impact = (8000 / 30) * 1800 = 480,000
        let info_mid = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8000,
            size_bytes: 1_800_000_000,
            duration: 1800.0,
            width: 1920,
            height: 1080,
            frames_per_second: 30.0,
            bit_depth: 8,
            warning: None,
        };

        // High impact: high bitrate, long duration, low fps
        // Impact = (15000 / 24) * 7200 = 4,500,000
        let info_high = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 15000,
            size_bytes: 13_500_000_000,
            duration: 7200.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        database
            .upsert_pending_file(
                &PathBuf::from("/test/low_impact.mp4"),
                "mp4",
                &info_low,
                PendingAction::Convert,
            )
            .expect("Failed to insert");
        database
            .upsert_pending_file(
                &PathBuf::from("/test/mid_impact.mp4"),
                "mp4",
                &info_mid,
                PendingAction::Convert,
            )
            .expect("Failed to insert");
        database
            .upsert_pending_file(
                &PathBuf::from("/test/high_impact.mp4"),
                "mp4",
                &info_high,
                PendingAction::Convert,
            )
            .expect("Failed to insert");

        // Sort by impact descending (highest potential savings first)
        let sorted = database
            .get_pending_files(&PendingFileFilter {
                sort: Some(SortOrder::Impact),
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(sorted.len(), 3);
        assert!(sorted[0].full_path.to_string_lossy().contains("high_impact"));
        assert!(sorted[1].full_path.to_string_lossy().contains("mid_impact"));
        assert!(sorted[2].full_path.to_string_lossy().contains("low_impact"));
    }

    #[test]
    fn test_bitrate_filter_does_not_exclude_remux_files() {
        let database = Database::open_in_memory().expect("Failed to open database");

        let info_low = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 2000,
            size_bytes: 500_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        let info_high = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 15000,
            size_bytes: 2_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        // Low bitrate remux file
        database
            .upsert_pending_file(
                &PathBuf::from("/test/remux_low.mkv"),
                "mkv",
                &info_low,
                PendingAction::Remux,
            )
            .expect("Failed to insert");

        // Low bitrate convert file
        database
            .upsert_pending_file(
                &PathBuf::from("/test/convert_low.mp4"),
                "mp4",
                &info_low,
                PendingAction::Convert,
            )
            .expect("Failed to insert");

        // High bitrate convert file
        database
            .upsert_pending_file(
                &PathBuf::from("/test/convert_high.mp4"),
                "mp4",
                &info_high,
                PendingAction::Convert,
            )
            .expect("Failed to insert");

        // Filter with min_bitrate above the low bitrate value
        // Should exclude the low bitrate convert file but keep the low bitrate remux file
        let filtered = database
            .get_pending_files(&PendingFileFilter {
                min_bitrate: Some(MinimumBitrate::Fixed(10000)),
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(filtered.len(), 2);
        assert!(
            filtered
                .iter()
                .any(|f| f.full_path.to_string_lossy().contains("remux_low"))
        );
        assert!(
            filtered
                .iter()
                .any(|f| f.full_path.to_string_lossy().contains("convert_high"))
        );

        // Filter with max_bitrate below the high bitrate value
        // Should exclude the high bitrate convert file but keep the low bitrate remux file
        let filtered = database
            .get_pending_files(&PendingFileFilter {
                max_bitrate: Some(5000),
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(filtered.len(), 2);
        assert!(
            filtered
                .iter()
                .any(|f| f.full_path.to_string_lossy().contains("remux_low"))
        );
        assert!(
            filtered
                .iter()
                .any(|f| f.full_path.to_string_lossy().contains("convert_low"))
        );
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "the test covers every file action in one scenario")]
    fn test_duration_filter_does_not_exclude_remux_files() {
        let database = Database::open_in_memory().expect("Failed to open database");

        let info_short = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 8000,
            size_bytes: 500_000_000,
            duration: 30.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        let info_long = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8000,
            size_bytes: 2_000_000_000,
            duration: 7200.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        let info_mid = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8000,
            size_bytes: 1_000_000_000,
            duration: 3600.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };

        // Short duration remux file
        database
            .upsert_pending_file(
                &PathBuf::from("/test/remux_short.mkv"),
                "mkv",
                &info_short,
                PendingAction::Remux,
            )
            .expect("Failed to insert");

        // Short duration convert file
        database
            .upsert_pending_file(
                &PathBuf::from("/test/convert_short.mp4"),
                "mp4",
                &info_short,
                PendingAction::Convert,
            )
            .expect("Failed to insert");

        // Mid duration convert file
        database
            .upsert_pending_file(
                &PathBuf::from("/test/convert_mid.mp4"),
                "mp4",
                &info_mid,
                PendingAction::Convert,
            )
            .expect("Failed to insert");

        // Long duration convert file
        database
            .upsert_pending_file(
                &PathBuf::from("/test/convert_long.mp4"),
                "mp4",
                &info_long,
                PendingAction::Convert,
            )
            .expect("Failed to insert");

        // Filter with min_duration above the short duration
        // Should exclude the short convert file but keep the short remux file
        let filtered = database
            .get_pending_files(&PendingFileFilter {
                min_duration: Some(60.0),
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(filtered.len(), 3);
        assert!(
            filtered
                .iter()
                .any(|f| f.full_path.to_string_lossy().contains("remux_short"))
        );
        assert!(
            filtered
                .iter()
                .any(|f| f.full_path.to_string_lossy().contains("convert_mid"))
        );
        assert!(
            filtered
                .iter()
                .any(|f| f.full_path.to_string_lossy().contains("convert_long"))
        );

        // Filter with max_duration below the long duration
        // Should exclude the long convert file but keep the short remux file
        let filtered = database
            .get_pending_files(&PendingFileFilter {
                max_duration: Some(5000.0),
                ..Default::default()
            })
            .expect("Failed to get files");
        assert_eq!(filtered.len(), 3);
        assert!(
            filtered
                .iter()
                .any(|f| f.full_path.to_string_lossy().contains("remux_short"))
        );
        assert!(
            filtered
                .iter()
                .any(|f| f.full_path.to_string_lossy().contains("convert_short"))
        );
        assert!(
            filtered
                .iter()
                .any(|f| f.full_path.to_string_lossy().contains("convert_mid"))
        );
    }

    #[test]
    fn test_upsert_and_find_scanned_file() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let info = create_test_video_info();
        let path = PathBuf::from("/videos/test.mkv");

        database
            .upsert_scanned_file(&path, &info)
            .expect("Failed to upsert scanned file");

        let found = database
            .find_scanned_file(&path, info.size_bytes)
            .expect("Failed to query scanned file");

        let found = found.expect("Expected a cached result");
        assert_eq!(found.codec, info.codec);
        assert_eq!(found.bitrate_kbps, info.bitrate_kbps);
        assert_eq!(found.size_bytes, info.size_bytes);
        cli_tools_common::assert_f64_eq(found.duration, info.duration);
        assert_eq!(found.width, info.width);
        assert_eq!(found.height, info.height);
        cli_tools_common::assert_f64_eq(found.frames_per_second, info.frames_per_second);
        assert!(found.warning.is_none());
    }

    #[test]
    fn test_find_scanned_file_returns_none_for_unknown_path() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");

        let result = database
            .find_scanned_file(&PathBuf::from("/videos/unknown.mkv"), 1_000_000)
            .expect("Failed to query scanned file");

        assert!(result.is_none());
    }

    #[test]
    fn test_find_scanned_file_returns_none_when_size_differs() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let info = create_test_video_info();
        let path = PathBuf::from("/videos/test.mkv");

        database
            .upsert_scanned_file(&path, &info)
            .expect("Failed to upsert scanned file");

        // Query with a different size. Should not match.
        let result = database
            .find_scanned_file(&path, info.size_bytes + 1)
            .expect("Failed to query scanned file");

        assert!(result.is_none());
    }

    #[test]
    fn test_upsert_scanned_file_updates_existing_entry() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let path = PathBuf::from("/videos/test.mkv");

        let original = create_test_video_info();
        database
            .upsert_scanned_file(&path, &original)
            .expect("Failed to upsert original scanned file");

        // Upsert an updated entry with a different codec and size.
        let updated = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 4000,
            size_bytes: 500_000_000,
            duration: 1800.0,
            width: 1280,
            height: 720,
            frames_per_second: 30.0,
            bit_depth: 8,
            warning: None,
        };
        database
            .upsert_scanned_file(&path, &updated)
            .expect("Failed to upsert updated scanned file");

        let found = database
            .find_scanned_file(&path, updated.size_bytes)
            .expect("Failed to query scanned file")
            .expect("Expected a cached result after update");

        assert_eq!(found.codec, "hevc");
        assert_eq!(found.bitrate_kbps, 4000);
        assert_eq!(found.size_bytes, 500_000_000);

        // The original size no longer matches.
        let stale = database
            .find_scanned_file(&path, original.size_bytes)
            .expect("Failed to query scanned file");
        assert!(stale.is_none());
    }

    #[test]
    fn test_get_all_scanned_files_returns_all_entries() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");

        let info_a = create_test_video_info();
        let path_a = PathBuf::from("/videos/a.mkv");
        database
            .upsert_scanned_file(&path_a, &info_a)
            .expect("Failed to upsert scanned file");

        let info_b = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 4000,
            size_bytes: 500_000_000,
            duration: 1800.0,
            width: 1280,
            height: 720,
            frames_per_second: 30.0,
            bit_depth: 8,
            warning: None,
        };
        let path_b = PathBuf::from("/videos/b.mp4");
        database
            .upsert_scanned_file(&path_b, &info_b)
            .expect("Failed to upsert scanned file");

        let all = database
            .get_all_scanned_files()
            .expect("Failed to get all scanned files");

        assert_eq!(all.len(), 2);

        let found_a = all.get("/videos/a.mkv").expect("Expected entry for a.mkv");
        assert_eq!(found_a.codec, info_a.codec);
        assert_eq!(found_a.size_bytes, info_a.size_bytes);
        cli_tools_common::assert_f64_eq(found_a.frames_per_second, info_a.frames_per_second);

        let found_b = all.get("/videos/b.mp4").expect("Expected entry for b.mp4");
        assert_eq!(found_b.codec, "hevc");
        assert_eq!(found_b.size_bytes, 500_000_000);
        cli_tools_common::assert_f64_eq(found_b.frames_per_second, 30.0);
    }

    #[test]
    fn test_get_all_scanned_files_returns_empty_map_when_no_entries() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");

        let all = database
            .get_all_scanned_files()
            .expect("Failed to get all scanned files");

        assert!(all.is_empty());
    }

    #[test]
    fn test_batch_upsert_scanned_files_writes_all_entries() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");

        let info_a = create_test_video_info();
        let path_a = PathBuf::from("/videos/a.mkv");

        let info_b = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 4000,
            size_bytes: 500_000_000,
            duration: 1800.0,
            width: 1280,
            height: 720,
            frames_per_second: 30.0,
            bit_depth: 8,
            warning: None,
        };
        let path_b = PathBuf::from("/videos/b.mp4");

        let entries: Vec<(&Path, &VideoInfo)> = vec![(path_a.as_path(), &info_a), (path_b.as_path(), &info_b)];

        let count = database
            .batch_upsert_scanned_files(&entries)
            .expect("Failed to batch upsert scanned files");

        assert_eq!(count, 2);

        let all = database
            .get_all_scanned_files()
            .expect("Failed to get all scanned files");

        assert_eq!(all.len(), 2);

        let found_a = all.get("/videos/a.mkv").expect("Expected entry for a.mkv");
        assert_eq!(found_a.codec, info_a.codec);
        assert_eq!(found_a.size_bytes, info_a.size_bytes);

        let found_b = all.get("/videos/b.mp4").expect("Expected entry for b.mp4");
        assert_eq!(found_b.codec, "hevc");
        assert_eq!(found_b.size_bytes, 500_000_000);
    }

    #[test]
    fn test_batch_upsert_scanned_files_returns_zero_for_empty_input() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");

        let count = database
            .batch_upsert_scanned_files(&[])
            .expect("Failed to batch upsert scanned files");

        assert_eq!(count, 0);
    }

    #[test]
    fn test_batch_upsert_scanned_files_updates_existing_entries() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");

        let original = create_test_video_info();
        let path = PathBuf::from("/videos/test.mkv");

        database
            .upsert_scanned_file(&path, &original)
            .expect("Failed to upsert original");

        let updated = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 4000,
            size_bytes: 500_000_000,
            duration: 1800.0,
            width: 1280,
            height: 720,
            frames_per_second: 30.0,
            bit_depth: 8,
            warning: None,
        };

        let entries: Vec<(&Path, &VideoInfo)> = vec![(path.as_path(), &updated)];

        let count = database
            .batch_upsert_scanned_files(&entries)
            .expect("Failed to batch upsert");

        assert_eq!(count, 1);

        let found = database
            .find_scanned_file(&path, updated.size_bytes)
            .expect("Failed to query scanned file")
            .expect("Expected a cached result after batch update");

        assert_eq!(found.codec, "hevc");
        assert_eq!(found.bitrate_kbps, 4000);
        assert_eq!(found.size_bytes, 500_000_000);
    }

    #[test]
    fn test_batch_upsert_pending_files_writes_all_entries() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");
        let info = create_test_video_info();

        let path_a = PathBuf::from("/test/a.mp4");
        let path_b = PathBuf::from("/test/b.mkv");

        let entries: Vec<(&Path, &str, &VideoInfo, PendingAction)> = vec![
            (path_a.as_path(), "mp4", &info, PendingAction::Convert),
            (path_b.as_path(), "mkv", &info, PendingAction::Remux),
        ];

        let count = database
            .batch_upsert_pending_files(&entries)
            .expect("Failed to batch upsert pending files");

        assert_eq!(count, 2);

        let files = database
            .get_pending_files(&PendingFileFilter::default())
            .expect("Failed to get pending files");

        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|f| f.full_path.to_string_lossy().contains("a.mp4")));
        assert!(files.iter().any(|f| f.full_path.to_string_lossy().contains("b.mkv")));
    }

    #[test]
    fn test_batch_upsert_pending_files_returns_zero_for_empty_input() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");

        let count = database
            .batch_upsert_pending_files(&[])
            .expect("Failed to batch upsert pending files");

        assert_eq!(count, 0);
    }

    #[test]
    fn test_batch_upsert_pending_files_updates_existing_entries() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");
        let info = create_test_video_info();
        let path = PathBuf::from("/test/video.mp4");

        database
            .upsert_pending_file(&path, "mp4", &info, PendingAction::Convert)
            .expect("Failed to upsert original");

        // Batch update changing action to Remux
        let entries: Vec<(&Path, &str, &VideoInfo, PendingAction)> =
            vec![(path.as_path(), "mp4", &info, PendingAction::Remux)];

        let count = database
            .batch_upsert_pending_files(&entries)
            .expect("Failed to batch upsert");

        assert_eq!(count, 1);

        let files = database
            .get_pending_files(&PendingFileFilter::default())
            .expect("Failed to get pending files");

        assert_eq!(files.len(), 1);
        assert_eq!(files[0].action, PendingAction::Remux);
    }

    #[test]
    fn test_scanned_file_count_empty() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let count = database.scanned_file_count().expect("Failed to get count");
        assert_eq!(count, 0);
    }

    #[test]
    fn test_scanned_file_count_after_inserts() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let info = create_test_video_info();

        database
            .upsert_scanned_file(&PathBuf::from("/videos/a.mkv"), &info)
            .expect("Failed to upsert");
        database
            .upsert_scanned_file(&PathBuf::from("/videos/b.mkv"), &info)
            .expect("Failed to upsert");

        let count = database.scanned_file_count().expect("Failed to get count");
        assert_eq!(count, 2);
    }

    #[test]
    fn test_remove_missing_scanned_files_removes_nonexistent() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");
        let info = create_test_video_info();

        // Insert paths that definitely do not exist on disk.
        database
            .upsert_scanned_file(&PathBuf::from("/nonexistent/aaa.mkv"), &info)
            .expect("Failed to upsert");
        database
            .upsert_scanned_file(&PathBuf::from("/nonexistent/bbb.mkv"), &info)
            .expect("Failed to upsert");

        let removed = database
            .remove_missing_scanned_files()
            .expect("Failed to remove missing");

        assert_eq!(removed, 2);

        let count = database.scanned_file_count().expect("Failed to get count");
        assert_eq!(count, 0);
    }

    #[test]
    fn test_remove_missing_scanned_files_keeps_existing() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");
        let info = create_test_video_info();

        // Use a path that actually exists (the database module source file itself).
        let existing_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/database.rs");
        assert!(existing_path.exists(), "Test prerequisite: source file must exist");

        database
            .upsert_scanned_file(&existing_path, &info)
            .expect("Failed to upsert existing");
        database
            .upsert_scanned_file(&PathBuf::from("/nonexistent/gone.mkv"), &info)
            .expect("Failed to upsert missing");

        let removed = database
            .remove_missing_scanned_files()
            .expect("Failed to remove missing");

        assert_eq!(removed, 1);

        let count = database.scanned_file_count().expect("Failed to get count");
        assert_eq!(count, 1);
    }

    #[test]
    fn test_remove_missing_scanned_files_returns_zero_when_empty() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");

        let removed = database
            .remove_missing_scanned_files()
            .expect("Failed to remove missing");

        assert_eq!(removed, 0);
    }
}

#[cfg(test)]
mod test_tiered_bitrate_filter {
    use super::*;

    fn video_info(width: u32, height: u32, frames_per_second: f64, bitrate_kbps: u64) -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps,
            size_bytes: 1_000_000_000,
            duration: 3600.0,
            width,
            height,
            frames_per_second,
            bit_depth: 8,
            warning: None,
        }
    }

    #[test]
    fn sql_filter_matches_rust_thresholds() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let min_bitrate = MinimumBitrate::default();
        let dimensions = [
            (640, 480),
            (1280, 720),
            (720, 1280),
            (1600, 900),
            (1602, 901),
            (1440, 1080),
            (1920, 800),
            (1920, 1080),
            (2240, 1260),
            (2242, 1261),
            (2560, 1440),
            (3840, 2160),
        ];
        let frame_rates = [23.976, 30.0, 50.0, 59.94];
        let bitrates = [3500, 5000, 7000, 9000, 13000, 20000, 30000];

        let mut expected = Vec::new();
        for (width, height) in dimensions {
            for frames_per_second in frame_rates {
                for bitrate in bitrates {
                    let path = PathBuf::from(format!("/test/{width}x{height}_{frames_per_second}_{bitrate}.mp4"));
                    let info = video_info(width, height, frames_per_second, bitrate);
                    database
                        .upsert_pending_file(&path, "mp4", &info, PendingAction::Convert)
                        .expect("Failed to insert");
                    if bitrate >= min_bitrate.threshold(width, height, frames_per_second) {
                        expected.push(path);
                    }
                }
            }
        }

        let mut filtered: Vec<PathBuf> = database
            .get_pending_files(&PendingFileFilter {
                min_bitrate: Some(min_bitrate),
                ..Default::default()
            })
            .expect("Failed to get files")
            .into_iter()
            .map(|file| file.full_path)
            .collect();
        filtered.sort();
        expected.sort();

        assert_eq!(filtered, expected);
    }

    #[test]
    fn tiered_filter_does_not_apply_to_remux() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        database
            .upsert_pending_file(
                &PathBuf::from("/test/remux.mkv"),
                "mkv",
                &video_info(3840, 2160, 60.0, 1000),
                PendingAction::Remux,
            )
            .expect("Failed to insert");

        let filtered = database
            .get_pending_files(&PendingFileFilter {
                min_bitrate: Some(MinimumBitrate::default()),
                ..Default::default()
            })
            .expect("Failed to get files");

        assert_eq!(filtered.len(), 1);
    }
}

#[cfg(test)]
mod test_schema_updates {
    use super::*;

    #[test]
    fn initialize_is_idempotent_and_records_schema_version() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        database.initialize().expect("reinitialize should succeed");
        assert_eq!(
            store::current_component_version(database.require_writable().unwrap(), PENDING_COMPONENT).unwrap(),
            PENDING_SCHEMA_VERSION
        );
    }
}

#[cfg(test)]
mod test_pending_file_lookup_and_removal {
    #[cfg(unix)]
    use std::ffi::OsStr;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    fn video_info() -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8_000,
            size_bytes: 1_048_576,
            duration: 90.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 10,
            warning: None,
        }
    }

    #[test]
    fn gets_pending_file_by_path_and_returns_none_for_unknown_path() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let path = PathBuf::from("known-video.mkv");
        database
            .upsert_pending_file(&path, "MKV", &video_info(), PendingAction::SubtitleMux)
            .expect("Failed to insert pending file");

        let pending = database
            .get_pending_file(&path)
            .expect("Failed to query pending file")
            .expect("Expected pending file");

        assert_eq!(pending.full_path, path);
        assert_eq!(pending.extension, "mkv");
        assert_eq!(pending.bit_depth, 10);
        assert_eq!(pending.action, PendingAction::SubtitleMux);
        assert!(
            database
                .get_pending_file(Path::new("unknown-video.mkv"))
                .expect("Failed to query unknown path")
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_do_not_match_a_literal_replacement_character_queue_key() {
        let directory = tempfile::tempdir().unwrap();
        let raw = directory.path().join(OsStr::from_bytes(b"clip_\xff.mkv"));
        let unicode = directory.path().join("clip_�.mkv");
        let database = Database::open_in_memory().unwrap();
        database
            .upsert_pending_file(&unicode, "mkv", &video_info(), PendingAction::Convert)
            .unwrap();

        assert!(!database.remove_pending_file(&raw).unwrap());
        assert!(database.get_pending_file(&unicode).unwrap().is_some());
        assert!(database.get_pending_file(&raw).unwrap().is_none());
    }

    #[test]
    fn removes_pending_file_by_id_and_reports_missing_entries() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let path = PathBuf::from("remove-by-id.mkv");
        database
            .upsert_pending_file(&path, "mkv", &video_info(), PendingAction::Convert)
            .expect("Failed to insert pending file");
        let pending = database
            .get_pending_file(&path)
            .expect("Failed to query pending file")
            .expect("Expected pending file");

        assert!(
            database
                .remove_pending_file_by_id(pending.id)
                .expect("Failed to remove pending file by ID")
        );
        assert!(
            !database
                .remove_pending_file_by_id(pending.id)
                .expect("Repeated removal should not fail")
        );
        assert!(
            !database
                .remove_pending_file(Path::new("unknown-video.mkv"))
                .expect("Unknown path removal should not fail")
        );
    }

    #[test]
    fn stale_cleanup_keeps_existing_paths() {
        let temporary_directory = tempfile::tempdir().expect("Failed to create temporary directory");
        let existing_path = temporary_directory.path().join("existing.mkv");
        let missing_path = temporary_directory.path().join("missing.mkv");
        std::fs::write(&existing_path, b"video").expect("Failed to create existing test file");
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");
        let info = video_info();
        database
            .upsert_pending_file(&existing_path, "mkv", &info, PendingAction::Convert)
            .expect("Failed to insert existing path");
        database
            .upsert_pending_file(&missing_path, "mkv", &info, PendingAction::Convert)
            .expect("Failed to insert missing path");

        assert_eq!(
            database
                .remove_stale_pending_files()
                .expect("Failed to remove missing files"),
            StalePendingCounts { missing: 1, changed: 0 }
        );
        assert_eq!(
            database
                .remove_stale_pending_files()
                .expect("Failed to recheck pending files"),
            StalePendingCounts::default()
        );

        let remaining = database
            .get_pending_files(&PendingFileFilter::default())
            .expect("Failed to query remaining files");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].full_path, existing_path);
        assert!(remaining[0].modified_time.is_some());
    }

    /// Move the file modification time one hour into the past.
    fn backdate_modified_time(path: &Path) {
        let file = std::fs::File::options()
            .write(true)
            .open(path)
            .expect("Failed to open test file");
        let modified = file
            .metadata()
            .and_then(|metadata| metadata.modified())
            .expect("Failed to read modification time");
        file.set_modified(modified - std::time::Duration::from_secs(3600))
            .expect("Failed to set modification time");
    }

    #[test]
    fn stale_cleanup_drops_entries_modified_after_scan() {
        let temporary_directory = tempfile::tempdir().expect("Failed to create temporary directory");
        let unchanged_path = temporary_directory.path().join("unchanged.mkv");
        let changed_path = temporary_directory.path().join("changed.mkv");
        std::fs::write(&unchanged_path, b"video").expect("Failed to create unchanged test file");
        std::fs::write(&changed_path, b"video").expect("Failed to create changed test file");
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");
        let info = video_info();
        database
            .upsert_pending_file(&unchanged_path, "mkv", &info, PendingAction::Convert)
            .expect("Failed to insert unchanged path");
        database
            .upsert_pending_file(&changed_path, "mkv", &info, PendingAction::Convert)
            .expect("Failed to insert changed path");

        backdate_modified_time(&changed_path);

        assert_eq!(
            database
                .remove_stale_pending_files()
                .expect("Failed to remove changed files"),
            StalePendingCounts { missing: 0, changed: 1 }
        );
        let remaining = database
            .get_pending_files(&PendingFileFilter::default())
            .expect("Failed to query remaining files");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].full_path, unchanged_path);
    }

    #[test]
    fn pre_epoch_pending_rows_are_checked_for_signed_time_and_disk_size() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("older.mkv");
        let file = std::fs::File::create(&path).unwrap();
        let first_time = SystemTime::UNIX_EPOCH - std::time::Duration::from_secs(60);
        file.set_modified(first_time).unwrap();
        let database = Database::open_in_memory().unwrap();
        database
            .upsert_pending_file(&path, "mkv", &video_info(), PendingAction::Convert)
            .unwrap();
        let pending = database.get_pending_file(&path).unwrap().unwrap();
        assert!(pending.modified_time.is_none());
        assert!(pending.modified_time_ns < 0);
        assert!(!pending.is_changed_on_disk());

        file.set_modified(first_time - std::time::Duration::from_secs(1))
            .unwrap();
        assert!(pending.is_changed_on_disk(), "the signed modification time changed");

        file.set_len(16).unwrap();
        file.set_modified(first_time).unwrap();
        assert!(pending.is_changed_on_disk(), "the size changed at the stored time");
    }

    #[test]
    fn entries_without_stored_or_readable_time_count_as_unchanged() {
        let temporary_directory = tempfile::tempdir().expect("Failed to create temporary directory");
        let existing_path = temporary_directory.path().join("existing.mkv");
        std::fs::write(&existing_path, b"video").expect("Failed to create test file");
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        database
            .upsert_pending_file(&existing_path, "mkv", &video_info(), PendingAction::Remux)
            .expect("Failed to insert pending file");
        let mut pending = database
            .get_pending_file(&existing_path)
            .expect("Failed to query pending file")
            .expect("Expected pending file");

        assert!(!pending.is_changed_on_disk());

        pending.modified_time = None;
        pending.modified_time_ns = 0;
        backdate_modified_time(&existing_path);
        assert!(!pending.is_changed_on_disk());

        pending.modified_time = Some(0);
        pending.full_path = temporary_directory.path().join("missing.mkv");
        assert!(!pending.is_changed_on_disk());
    }
}

#[cfg(test)]
mod test_database_statistics_display {
    use super::*;

    fn video_info() -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8_000,
            size_bytes: 1_048_576,
            duration: 90.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        }
    }

    #[test]
    fn statistics_count_subtitle_mux_and_ignore_unknown_actions() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let info = video_info();
        for (name, action) in [
            ("convert.mkv", PendingAction::Convert),
            ("remux.mkv", PendingAction::Remux),
            ("subtitles.mkv", PendingAction::SubtitleMux),
        ] {
            database
                .upsert_pending_file(Path::new(name), "mkv", &info, action)
                .expect("Failed to insert pending file");
        }

        let stats = database.get_stats().expect("Failed to query database statistics");

        assert_eq!(stats.total_files, 3);
        assert_eq!(stats.convert_count, 1);
        assert_eq!(stats.remux_count, 1);
        assert_eq!(stats.subtitle_mux_count, 1);
        assert_eq!(stats.total_size, 3_145_728);
    }

    #[test]
    fn database_stats_display_includes_all_totals() {
        let stats = DatabaseStats {
            total_files: 6,
            convert_count: 3,
            remux_count: 2,
            subtitle_mux_count: 1,
            total_size: 1_048_576,
        };

        assert_eq!(
            stats.to_string(),
            "Database Statistics:\n  Total files:    6\n  To convert:     3\n  To remux:       2\n  To subtitle mux: 1\n  Total size:     1.00 MB"
        );
    }

    #[test]
    fn extension_stats_display_formats_extension_count_and_size() {
        let stats = ExtensionStats {
            extension: "mkv".to_string(),
            count: 2,
            total_size: 1_048_576,
        };
        let displayed = stats.to_string();

        assert!(displayed.starts_with(".mkv"));
        assert!(displayed.contains("2 files"));
        assert!(displayed.ends_with("1.00 MB"));
    }

    #[test]
    fn pending_file_video_info_uses_minimum_bit_depth() {
        let pending = PendingFile {
            id: 1,
            full_path: PathBuf::from("legacy.mkv"),
            extension: "mkv".to_string(),
            codec: "h264".to_string(),
            bitrate_kbps: 8_000,
            size_bytes: 1_048_576,
            duration: 90.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 0,
            action: PendingAction::Convert,
            movie_mode: false,
            claimed_by: None,
            claimed_at: None,
            created_time: 0,
            modified_time: None,
            modified_time_ns: 0,
            disk_size_bytes: None,
        };

        assert_eq!(pending.to_video_info().bit_depth, 8);
    }
}

#[cfg(test)]
mod test_unified_db_and_leasing {
    use super::*;

    fn sample_info() -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 12_000,
            size_bytes: 2_000_000,
            duration: 120.0,
            width: 1920,
            height: 800,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        }
    }

    #[test]
    fn claims_block_other_workers_until_released_or_expired() {
        let mut db = Database::open_in_memory().unwrap();
        let path = PathBuf::from("/videos/movie.mkv");
        db.upsert_pending_file_with_mode(&path, "mkv", &sample_info(), PendingAction::Convert, true)
            .unwrap();

        assert!(db.claim_pending_file(&path, "worker-a", 120).unwrap());
        assert!(!db.claim_pending_file(&path, "worker-b", 120).unwrap());
        assert!(db.claim_pending_file(&path, "worker-a", 120).unwrap());

        db.release_pending_claim(&path, "worker-a").unwrap();
        assert!(db.claim_pending_file(&path, "worker-b", 120).unwrap());

        let row = db.get_pending_file(&path).unwrap().expect("row exists");
        assert!(row.movie_mode);
        assert_eq!(row.claimed_by.as_deref(), Some("worker-b"));
    }

    #[test]
    fn filters_by_path_prefix_globs_and_ultrawide_equivalent_height() {
        let db = Database::open_in_memory().unwrap();
        let movie_a = PathBuf::from("/media/movies/Scope.Movie.mkv");
        let movie_b = PathBuf::from("/media/tv/Episode.mkv");
        let info = sample_info(); // 1920x800 -> equivalent height 1080
        db.upsert_pending_file(&movie_a, "mkv", &info, PendingAction::Convert)
            .unwrap();
        db.upsert_pending_file(&movie_b, "mkv", &info, PendingAction::Convert)
            .unwrap();

        let filter = PendingFileFilter {
            path_prefixes: vec![PathBuf::from("/media/movies")],
            min_resolution: Some(1000),
            include: vec!["*.mkv".to_string()],
            ..PendingFileFilter::default()
        };
        let results = db.get_pending_files(&filter).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].full_path, movie_a);
    }

    #[cfg(feature = "legacy-sqlite-import")]
    #[test]
    fn migrates_legacy_vconvert_db_into_cli_tools_redb() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("vconvert.db");
        let unified_path = dir.path().join("cli-tools.redb");

        let legacy_conn = legacy_sqlite::rusqlite::Connection::open(&legacy_path).unwrap();
        legacy_conn
            .execute_batch(
                r"
                CREATE TABLE pending_files (
                    id INTEGER PRIMARY KEY,
                    full_path TEXT NOT NULL UNIQUE,
                    extension TEXT NOT NULL,
                    codec TEXT NOT NULL,
                    bitrate_kbps INTEGER NOT NULL,
                    size_bytes INTEGER NOT NULL,
                    duration REAL NOT NULL,
                    width INTEGER NOT NULL,
                    height INTEGER NOT NULL,
                    frames_per_second REAL NOT NULL,
                    bit_depth INTEGER NOT NULL DEFAULT 10,
                    action TEXT NOT NULL,
                    created_time INTEGER NOT NULL,
                    modified_time INTEGER
                );
                INSERT INTO pending_files (
                    full_path, extension, codec, bitrate_kbps, size_bytes, duration, width, height,
                    frames_per_second, bit_depth, action, created_time
                ) VALUES
                    ('/legacy/clip.mkv', 'mkv', 'h264', 9000, 1000, 60.0, 1920, 1080, 24.0, 10, 'convert', 100),
                    ('/legacy/bad_fps.mkv', 'mkv', 'h264', 9000, 1000, 60.0, 1920, 1080, 0.5, 10, 'convert', 100);
                ",
            )
            .unwrap();
        drop(legacy_conn);

        let db = Database::open_at(&unified_path).unwrap();
        let row = db
            .get_pending_file(Path::new("/legacy/clip.mkv"))
            .unwrap()
            .expect("legacy pending row imported");
        assert_eq!(row.bit_depth, 10);
        assert_eq!(row.action, PendingAction::Convert);
        assert!(db.get_pending_file(Path::new("/legacy/bad_fps.mkv")).unwrap().is_none());
        assert!(legacy_path.is_file());
    }

    #[cfg(feature = "legacy-sqlite-import")]
    #[test]
    fn failed_legacy_pending_import_rolls_back_schema_version_and_retries_once_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("vconvert.db");
        let unified_path = dir.path().join("cli-tools.redb");

        // Create a legacy database whose pending_files table is malformed (missing required columns).
        let legacy_conn = legacy_sqlite::rusqlite::Connection::open(&legacy_path).unwrap();
        legacy_conn
            .execute_batch("CREATE TABLE pending_files (id INTEGER PRIMARY KEY, full_path TEXT NOT NULL);")
            .unwrap();
        drop(legacy_conn);

        assert!(
            Database::open_at(&unified_path).is_err(),
            "opening with a broken legacy pending_files schema should fail"
        );
        let check_conn = store::open_at(&unified_path).unwrap();
        assert_eq!(
            store::current_component_version(&check_conn, PENDING_COMPONENT).unwrap(),
            0,
            "failed legacy import must not mark pending schema as initialized"
        );
        drop(check_conn);

        // Repair the legacy database and reopen.
        // The pending row must now import.
        std::fs::remove_file(&legacy_path).unwrap();
        let legacy_conn = legacy_sqlite::rusqlite::Connection::open(&legacy_path).unwrap();
        legacy_conn
            .execute_batch(
                r"
                CREATE TABLE pending_files (
                    id INTEGER PRIMARY KEY,
                    full_path TEXT NOT NULL UNIQUE,
                    extension TEXT NOT NULL,
                    codec TEXT NOT NULL,
                    bitrate_kbps INTEGER NOT NULL,
                    size_bytes INTEGER NOT NULL,
                    duration REAL NOT NULL,
                    width INTEGER NOT NULL,
                    height INTEGER NOT NULL,
                    frames_per_second REAL NOT NULL,
                    bit_depth INTEGER NOT NULL DEFAULT 10,
                    action TEXT NOT NULL,
                    created_time INTEGER NOT NULL,
                    modified_time INTEGER
                );
                INSERT INTO pending_files (
                    full_path, extension, codec, bitrate_kbps, size_bytes, duration, width, height,
                    frames_per_second, bit_depth, action, created_time
                ) VALUES ('/legacy/repaired.mkv', 'mkv', 'h264', 9000, 1000, 60.0, 1920, 1080, 24.0, 10, 'convert', 100);
                ",
            )
            .unwrap();
        drop(legacy_conn);

        let db = Database::open_at(&unified_path).unwrap();
        let row = db
            .get_pending_file(Path::new("/legacy/repaired.mkv"))
            .unwrap()
            .expect("repaired legacy pending row should import on retry");
        assert_eq!(row.bit_depth, 10);

        // Removing the imported row and reopening must not re-import it from the legacy file.
        db.remove_pending_file(Path::new("/legacy/repaired.mkv")).unwrap();
        drop(db);

        let reopened = Database::open_at(&unified_path).unwrap();
        assert!(
            reopened
                .get_pending_file(Path::new("/legacy/repaired.mkv"))
                .unwrap()
                .is_none(),
            "already-initialized database must not re-import removed legacy rows"
        );
    }

    #[cfg(feature = "legacy-sqlite-import")]
    #[test]
    fn cleared_initialized_unified_sqlite_component_does_not_resurrect_standalone_vconvert_rows() {
        let dir = tempfile::tempdir().unwrap();
        let unified_sqlite = dir.path().join("cli-tools.db");
        let standalone_sqlite = dir.path().join("vconvert.db");
        let unified_redb = dir.path().join("cli-tools.redb");

        let unified_conn = legacy_sqlite::rusqlite::Connection::open(&unified_sqlite).unwrap();
        unified_conn
            .execute_batch(
                r"
                CREATE TABLE schema_migrations (component TEXT PRIMARY KEY, version INTEGER NOT NULL);
                INSERT INTO schema_migrations (component, version) VALUES ('vconvert_pending', 2);
                INSERT INTO schema_migrations (component, version) VALUES ('media_cache', 2);
                CREATE TABLE pending_files (
                    id INTEGER PRIMARY KEY,
                    full_path TEXT NOT NULL UNIQUE,
                    extension TEXT NOT NULL,
                    codec TEXT NOT NULL,
                    bitrate_kbps INTEGER NOT NULL,
                    size_bytes INTEGER NOT NULL,
                    duration REAL NOT NULL,
                    width INTEGER NOT NULL,
                    height INTEGER NOT NULL,
                    frames_per_second REAL NOT NULL,
                    bit_depth INTEGER NOT NULL DEFAULT 10,
                    action TEXT NOT NULL,
                    created_time INTEGER NOT NULL,
                    modified_time INTEGER
                );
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
                    modified_time_ns INTEGER NOT NULL DEFAULT 0
                );
                ",
            )
            .unwrap();
        drop(unified_conn);

        let standalone_conn = legacy_sqlite::rusqlite::Connection::open(&standalone_sqlite).unwrap();
        standalone_conn
            .execute_batch(
                r"
                CREATE TABLE pending_files (
                    id INTEGER PRIMARY KEY,
                    full_path TEXT NOT NULL UNIQUE,
                    extension TEXT NOT NULL,
                    codec TEXT NOT NULL,
                    bitrate_kbps INTEGER NOT NULL,
                    size_bytes INTEGER NOT NULL,
                    duration REAL NOT NULL,
                    width INTEGER NOT NULL,
                    height INTEGER NOT NULL,
                    frames_per_second REAL NOT NULL,
                    bit_depth INTEGER NOT NULL DEFAULT 10,
                    action TEXT NOT NULL,
                    created_time INTEGER NOT NULL,
                    modified_time INTEGER
                );
                INSERT INTO pending_files (
                    full_path, extension, codec, bitrate_kbps, size_bytes, duration, width, height,
                    frames_per_second, bit_depth, action, created_time
                ) VALUES ('/stale/deleted_in_v14.mkv', 'mkv', 'h264', 9000, 1000, 60.0, 1920, 1080, 24.0, 10, 'convert', 100);
                ",
            )
            .unwrap();
        drop(standalone_conn);

        let db = Database::open_at(&unified_redb).unwrap();
        assert!(
            db.get_pending_file(Path::new("/stale/deleted_in_v14.mkv"))
                .unwrap()
                .is_none(),
            "cleared unified cli-tools.db must be authoritative over stale vconvert.db"
        );
    }
}

#[cfg(test)]
mod test_batch_pending_disk_metadata {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    #[test]
    fn each_row_records_the_disk_metadata_of_its_own_file() {
        let tree = TempTree::new();
        let mut paths: Vec<PathBuf> = (0..40)
            .map(|number| tree.file_with(&format!("group{}/clip{number}.mkv", number % 4), "x".repeat(number + 1)))
            .collect();
        paths.push(tree.join("missing.mkv"));
        let info = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8_000,
            size_bytes: 1_000,
            duration: 60.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        };
        let entries: Vec<(&Path, &str, &VideoInfo, PendingAction)> = paths
            .iter()
            .map(|path| (path.as_path(), "MKV", &info, PendingAction::Convert))
            .collect();
        let mut database = Database::open_in_memory().unwrap();

        assert_eq!(database.batch_upsert_pending_files(&entries).unwrap(), 41);

        for path in &paths {
            let row = database.get_pending_file(path).unwrap().unwrap();
            let expected_size = std::fs::metadata(path).ok().map(|metadata| metadata.len());
            assert_eq!(row.disk_size_bytes, expected_size, "{}", path.display());
            assert_eq!(row.modified_time_ns, file_modified_time_ns(path), "{}", path.display());
            assert_eq!(row.extension, "mkv");
            assert!(!row.is_changed_on_disk(), "{}", path.display());
        }
    }
}

#[cfg(test)]
mod test_stale_pending_cleanup {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    /// Pending rows in every disk state, and the paths that stay after a cleanup.
    struct StaleFixture {
        _tree: TempTree,
        database: Database,
        remaining: Vec<PathBuf>,
    }

    /// Video info stored with every fixture row.
    fn video_info() -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8_000,
            size_bytes: 1_000,
            duration: 60.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        }
    }

    /// A path on a volume that is not mounted, when this system has one to offer.
    #[cfg_attr(
        any(target_os = "macos", target_os = "linux"),
        expect(
            clippy::unnecessary_wraps,
            reason = "only Windows and other platforms can return None"
        )
    )]
    fn offline_path() -> Option<PathBuf> {
        #[cfg(windows)]
        {
            (b'D'..=b'Z')
                .rev()
                .map(char::from)
                .find(|letter| !Path::new(&format!(r"{letter}:\")).exists())
                .map(|letter| PathBuf::from(format!(r"{letter}:\Media\offline.mkv")))
        }
        #[cfg(target_os = "macos")]
        {
            Some(PathBuf::from("/Volumes/DefinitelyUnmountedTestDrive99999/offline.mkv"))
        }
        #[cfg(target_os = "linux")]
        {
            Some(PathBuf::from("/mnt/DefinitelyUnmountedTestDrive99999/offline.mkv"))
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            None
        }
    }

    /// Build a database with unchanged, missing, resized, retimed, offline, and directory rows.
    ///
    /// The cleanup removes one missing and two changed rows.
    fn stale_fixture() -> StaleFixture {
        let tree = TempTree::new();
        let unchanged = tree.file_with("unchanged.mkv", b"video");
        let resized = tree.file_with("nested/resized.mkv", b"video");
        let retimed = tree.file_with("nested/deep/retimed.mkv", b"video");
        let missing = tree.file_with("missing.mkv", b"video");
        let directory = tree.dir("folder.mkv");
        let database = Database::open_in_memory().unwrap();
        let mut paths = vec![&unchanged, &resized, &retimed, &missing, &directory];
        let offline = offline_path();
        if let Some(offline) = &offline {
            paths.push(offline);
        }
        for path in paths {
            database
                .upsert_pending_file(path, "mkv", &video_info(), PendingAction::Convert)
                .unwrap();
        }

        let resized_time = std::fs::metadata(&resized).unwrap().modified().unwrap();
        std::fs::write(&resized, b"longer video").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&resized)
            .unwrap()
            .set_modified(resized_time)
            .unwrap();
        let retimed_file = std::fs::File::options().write(true).open(&retimed).unwrap();
        let retimed_time = retimed_file.metadata().unwrap().modified().unwrap();
        retimed_file
            .set_modified(retimed_time - std::time::Duration::from_secs(3600))
            .unwrap();
        std::fs::remove_file(&missing).unwrap();

        let mut remaining = vec![unchanged, directory];
        remaining.extend(offline);
        remaining.sort();
        StaleFixture {
            _tree: tree,
            database,
            remaining,
        }
    }

    /// Paths of the pending rows, sorted.
    fn pending_paths(database: &Database) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = database
            .get_pending_files(&PendingFileFilter::default())
            .unwrap()
            .into_iter()
            .map(|file| file.full_path)
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn stale_cleanup_removes_only_missing_and_changed_rows() {
        let mut fixture = stale_fixture();

        let removed = fixture.database.remove_stale_pending_files().unwrap();

        assert_eq!(removed, StalePendingCounts { missing: 1, changed: 2 });
        assert_eq!(pending_paths(&fixture.database), fixture.remaining);
    }

    #[test]
    fn a_missing_file_with_a_different_recorded_size_counts_only_as_missing() {
        let tree = TempTree::new();
        let missing = tree.file_with("missing.mkv", b"video");
        let mut database = Database::open_in_memory().unwrap();
        database
            .upsert_pending_file(&missing, "mkv", &video_info(), PendingAction::Convert)
            .unwrap();
        std::fs::remove_file(&missing).unwrap();

        let removed = database.remove_stale_pending_files().unwrap();

        assert_eq!(removed, StalePendingCounts { missing: 1, changed: 0 });
        assert_eq!(pending_paths(&database), Vec::<PathBuf>::new());
    }
}

#[cfg(test)]
mod test_pending_filter_literal_fallback {
    use super::*;

    fn sample_info() -> VideoInfo {
        VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8_000,
            size_bytes: 1_024,
            duration: 60.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            warning: None,
        }
    }

    #[test]
    fn get_pending_files_falls_back_to_literal_substring_on_unclosed_bracket() {
        let database = Database::open_in_memory().unwrap();
        let matching = Path::new("/videos/[Group] Movie.mkv");
        let excluded = Path::new("/videos/[Group] Sample.mkv");
        let other = Path::new("/videos/Other.mkv");
        for path in [matching, excluded, other] {
            database
                .upsert_pending_file(path, "mkv", &sample_info(), PendingAction::Convert)
                .unwrap();
        }

        let filter = PendingFileFilter {
            include: vec!["[Group".to_string()],
            exclude: vec!["Sample".to_string()],
            ..PendingFileFilter::default()
        };

        let files = database
            .get_pending_files(&filter)
            .expect("unclosed bracket pattern should fall back to literal substring matching");
        let paths: Vec<&Path> = files.iter().map(|file| file.full_path.as_path()).collect();
        assert_eq!(paths, vec![matching]);
    }
}

#[cfg(test)]
mod test_database_mutation_gaps {
    use super::*;

    #[test]
    fn open_read_only_path_claims_and_timestamp_helpers_work() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("vconvert.redb");
        let mut db = Database::open_at(&db_path).unwrap();
        assert_ne!(Database::path(), PathBuf::new());

        let info = VideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 10_000,
            duration: 120.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            size_bytes: 1_000,
            warning: None,
        };
        let first = dir.path().join("a.mp4");
        let second = dir.path().join("b.mp4");
        std::fs::write(&first, "aaa").unwrap();
        std::fs::write(&second, "bbb").unwrap();
        db.upsert_pending_file(&first, "mp4", &info, PendingAction::Convert)
            .unwrap();
        db.upsert_pending_file(&second, "mp4", &info, PendingAction::Convert)
            .unwrap();

        let ro = Database::open_read_only_at(&db_path).unwrap().unwrap();
        assert_eq!(ro.get_stats().unwrap().total_files, 2);

        let owner_one = "owner-one";
        let _ = db.claim_pending_file(&first, owner_one, 60).unwrap();
        let _ = db.claim_pending_file(&second, owner_one, 60).unwrap();
        assert_eq!(db.release_all_pending_claims(owner_one).unwrap(), 2);

        let _ = db.claim_pending_file(&first, owner_one, 60).unwrap();
        let _ = db.claim_pending_file(&second, owner_one, 60).unwrap();
        assert_eq!(
            Database::release_all_pending_claims_in_db(&db_path, owner_one).unwrap(),
            2
        );
        assert_eq!(
            Database::release_all_pending_claims_in_db(&dir.path().join("missing.db"), owner_one).unwrap(),
            0
        );
        assert!(unix_now_secs() > 1_700_000_000);

        // `PendingFile::is_changed_from` falls back to whole-second `modified_time` when `modified_time_ns == 0`.
        let metadata = std::fs::metadata(&first).unwrap();
        let secs = metadata
            .modified()
            .unwrap()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .cast_signed();
        let same_secs = PendingFile {
            id: 1,
            full_path: first,
            extension: "mp4".to_string(),
            codec: "h264".to_string(),
            bitrate_kbps: 10_000,
            duration: 120.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            size_bytes: metadata.len(),
            disk_size_bytes: Some(metadata.len()),
            modified_time: Some(secs),
            modified_time_ns: 0,
            action: PendingAction::Convert,
            movie_mode: false,
            claimed_by: None,
            claimed_at: None,
            created_time: secs,
        };
        assert!(!same_secs.is_changed_from(&metadata));
        let stale_secs = PendingFile {
            modified_time: Some(secs - 10),
            ..same_secs
        };
        assert!(stale_secs.is_changed_from(&metadata));
    }
}

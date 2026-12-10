//! Shared `pending_files` table schema, record codec, and one-time legacy `SQLite` import.
//!
//! Lives in `cli-tools-media` below `vconvert` so every tool that moves, renames, or deletes media files
//! (`dirmove`, `dupefind`, `vres`, and `vconvert`) can initialize and import legacy `pending_files` rows
//! before mutating paths on disk, keeping queued conversions synchronized even before `vconvert` runs.

#[cfg(feature = "legacy-sqlite-import")]
use std::collections::HashSet;
#[cfg(feature = "legacy-sqlite-import")]
use std::path::Path;
use std::path::PathBuf;

use anyhow::{Context, Result};
#[cfg(feature = "legacy-sqlite-import")]
use cli_tools_db::legacy_sqlite;
use cli_tools_db::store;
use redb::{Database, ReadableTable, Table, TableDefinition};
use serde::{Deserialize, Serialize};

use super::PENDING_FILES_TABLE;

/// Schema migration component name for `pending_files`.
pub const PENDING_COMPONENT: &str = "vconvert_pending";

/// Current schema version for `pending_files`.
pub const PENDING_SCHEMA_VERSION: u64 = 1;

/// Legacy `vconvert` database filename imported on first migration into `cli-tools.redb`.
pub const LEGACY_VCONVERT_DB: &str = "vconvert.db";

/// Metadata table storing monotonic counters for `pending_files`.
pub const PENDING_META_TABLE: TableDefinition<&str, u64> = TableDefinition::new("vconvert_pending_meta");

/// Metadata key for the next generated pending file ID.
pub const NEXT_ID_KEY: &str = "next_id";

/// Persisted `postcard` representation of a pending file row inside `pending_files`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredPendingFile {
    /// Monotonic database row ID.
    pub id: i64,
    /// Lowercase file extension without leading dot.
    pub extension: String,
    /// Video codec name.
    pub codec: String,
    /// Video bitrate in kbps.
    pub bitrate_kbps: u64,
    /// File size in bytes when analyzed.
    pub size_bytes: u64,
    /// Duration in seconds.
    pub duration: f64,
    /// Video width in pixels.
    pub width: u32,
    /// Video height in pixels.
    pub height: u32,
    /// Video frames per second.
    pub frames_per_second: f64,
    /// Per-channel video bit depth, or 0 when unknown.
    pub bit_depth: u8,
    /// Pending conversion action.
    pub action: PendingAction,
    /// Whether the pending job was recorded in movie mode.
    pub movie_mode: bool,
    /// Claim owner identifier when actively claimed.
    pub claimed_by: Option<String>,
    /// Unix timestamp (seconds) when the claim was acquired.
    pub claimed_at: Option<i64>,
    /// Unix timestamp (seconds) when the pending row was inserted.
    pub created_time: i64,
    /// File modification timestamp (seconds) when scanned.
    pub modified_time: Option<i64>,
    /// File modification timestamp (nanoseconds) when scanned.
    pub modified_time_ns: i64,
    /// On-disk size in bytes when scanned.
    pub disk_size_bytes: Option<u64>,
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

impl PendingAction {
    /// Parse action from a legacy string label.
    #[must_use]
    pub fn from_label(value: &str) -> Self {
        match value {
            "remux" => Self::Remux,
            "subtitle_mux" => Self::SubtitleMux,
            _ => Self::Convert,
        }
    }

    /// Convert action to its lowercase string label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Convert => "convert",
            Self::Remux => "remux",
            Self::SubtitleMux => "subtitle_mux",
        }
    }
}

impl std::fmt::Display for PendingAction {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.as_str())
    }
}

/// Serialize a [`StoredPendingFile`] to `postcard` bytes.
///
/// # Errors
/// Returns an error if serialization fails.
pub fn encode_pending(record: &StoredPendingFile) -> Result<Vec<u8>> {
    postcard::to_stdvec(record).context("Failed to serialize pending file record")
}

/// Deserialize a [`StoredPendingFile`] from `postcard` bytes.
///
/// # Errors
/// Returns an error if deserialization fails.
pub fn decode_pending(bytes: &[u8]) -> Result<StoredPendingFile> {
    postcard::from_bytes(bytes).context("Failed to deserialize pending file record")
}

/// Allocate the next monotonic ID from `vconvert_pending_meta`.
///
/// # Errors
/// Returns an error if reading or advancing `next_id` fails.
pub fn allocate_next_id(meta: &mut Table<'_, &str, u64>) -> Result<i64> {
    let next = meta
        .get(NEXT_ID_KEY)
        .context("Failed to read next pending ID")?
        .map_or(1u64, |guard| guard.value());
    meta.insert(NEXT_ID_KEY, next.saturating_add(1))
        .context("Failed to advance next pending ID")?;
    Ok(i64::try_from(next).unwrap_or(i64::MAX))
}

/// Ensure the `pending_files` and `vconvert_pending_meta` tables exist
/// and import legacy `SQLite` `pending_files` rows once.
///
/// Enforces the quiescent cutover check before importing from legacy `SQLite` files
/// and respects `schema_migrations` component authority.
///
/// # Errors
/// Returns an error if legacy workers are active, if reading legacy `SQLite` rows fails,
/// or if committing the migration transaction fails.
pub fn ensure_pending_files_schema(database: &Database, legacy_paths: &[PathBuf]) -> Result<()> {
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

/// Copy `pending_files` rows from a legacy `SQLite` database file into `redb` during initial migration.
#[cfg(feature = "legacy-sqlite-import")]
fn import_legacy_pending_files(
    legacy_path: &Path,
    pending_table: &mut Table<'_, &str, &[u8]>,
    meta_table: &mut Table<'_, &str, u64>,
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
                    action: PendingAction::from_label(&action_str),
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

#[cfg(test)]
mod test_pending_files_helpers {
    use cli_tools_db::store;

    use super::*;

    #[test]
    fn pending_action_round_trips_labels_and_display() {
        for (label, expected) in [
            ("convert", PendingAction::Convert),
            ("remux", PendingAction::Remux),
            ("subtitle_mux", PendingAction::SubtitleMux),
            ("unknown", PendingAction::Convert),
        ] {
            let parsed = PendingAction::from_label(label);
            assert_eq!(parsed, expected);
            assert_eq!(parsed.to_string(), parsed.as_str());
        }
        assert_eq!(PendingAction::Convert.as_str(), "convert");
        assert_eq!(PendingAction::Remux.as_str(), "remux");
        assert_eq!(PendingAction::SubtitleMux.as_str(), "subtitle_mux");
    }

    #[test]
    fn encode_decode_and_allocate_next_id_preserve_values() {
        let record = StoredPendingFile {
            id: 7,
            extension: "mkv".to_string(),
            codec: "h264".to_string(),
            bitrate_kbps: 12_500,
            size_bytes: 987_654,
            duration: 95.5,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 10,
            action: PendingAction::SubtitleMux,
            movie_mode: true,
            claimed_by: Some("worker-1".to_string()),
            claimed_at: Some(1_700_000_000),
            created_time: 1_700_000_000,
            modified_time: Some(1_700_000_100),
            modified_time_ns: 42,
            disk_size_bytes: Some(987_654),
        };
        let encoded = encode_pending(&record).unwrap();
        let decoded = decode_pending(&encoded).unwrap();
        assert_eq!(decoded.id, 7);
        assert_eq!(decoded.action, PendingAction::SubtitleMux);
        assert_eq!(decoded.claimed_by.as_deref(), Some("worker-1"));
        assert!(decoded.movie_mode);

        let database = store::open_in_memory().unwrap();
        let write_txn = database.begin_write().unwrap();
        {
            let mut meta = write_txn.open_table(PENDING_META_TABLE).unwrap();
            assert_eq!(allocate_next_id(&mut meta).unwrap(), 1);
            assert_eq!(allocate_next_id(&mut meta).unwrap(), 2);
            assert_eq!(allocate_next_id(&mut meta).unwrap(), 3);
        }
        write_txn.commit().unwrap();
    }
}

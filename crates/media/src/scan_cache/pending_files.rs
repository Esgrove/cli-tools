//! Shared `pending_files` table schema and record codec.
//!
//! Lives in `cli-tools-media` below `vconvert` so every tool that moves, renames, or deletes media files
//! (`dirmove`, `dupefind`, `vres`, and `vconvert`) can initialize the `pending_files` table
//! before mutating paths on disk, keeping queued conversions synchronized even before `vconvert` runs.

use anyhow::{Context, Result};
use cli_tools_db::store;
use redb::{Database, ReadableTable, Table, TableDefinition};
use serde::{Deserialize, Serialize};

use super::PENDING_FILES_TABLE;

/// Schema migration component name for `pending_files`.
pub const PENDING_COMPONENT: &str = "vconvert_pending";

/// Current schema version for `pending_files`.
pub const PENDING_SCHEMA_VERSION: u64 = 1;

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
    /// Parse action from its string label, treating unknown labels as a conversion.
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

/// Ensure the `pending_files` and `vconvert_pending_meta` tables exist.
///
/// # Errors
/// Returns an error if committing the schema migration transaction fails.
pub fn ensure_pending_files_schema(database: &Database) -> Result<()> {
    store::migrate_component(
        database,
        PENDING_COMPONENT,
        PENDING_SCHEMA_VERSION,
        |write_txn, current_version| {
            if current_version < 1 {
                write_txn
                    .open_table(PENDING_FILES_TABLE)
                    .context("Failed to create pending_files table")?;
                write_txn
                    .open_table(PENDING_META_TABLE)
                    .context("Failed to create vconvert_pending_meta table")?;
            }
            Ok(())
        },
    )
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

//! State of processed tracks in the shared `cli-tools.redb` database.
//!
//! Stores the modified time and the formatter version of each processed file in the `track_rename_tracks` table,
//! so the next run skips the files that have not changed since.

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cli_tools_db::store;
use cli_tools_db::{PostcardValue, StoredValue};
use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};
use serde::{Deserialize, Serialize};

use crate::track::TrackMetadata;
use crate::track::VERSION;
use crate::utils;

/// Schema migration component name of the track state.
const COMPONENT_NAME: &str = "track_rename_state";

/// Current schema version of the `track_rename_tracks` table.
const SCHEMA_VERSION: u64 = 1;

/// Processed tracks table mapping the file path to its stored state.
const TRACKS_TABLE: TableDefinition<&str, PostcardValue<StoredTrackState>> =
    TableDefinition::new("track_rename_tracks");

/// Path reported for a state that lives only in memory.
const IN_MEMORY_PATH: &str = ":memory:";

/// Maintain a database of processed tracks between program runs.
///
/// Enables skipping tracks that have already been processed with the same program version,
/// in case they have not been modified since then.
pub struct State {
    database: Database,
    db_path: PathBuf,
}

/// The stored state of one track.
///
/// Kept separate from [`TrackMetadata`] so the on-disk encoding does not change with that type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredTrackState {
    /// Last modified timestamp provided by the OS.
    modified: u64,
    /// The track-rename library version the file was last processed with.
    version: String,
}

impl State {
    /// Open (or create) the shared `cli-tools.redb` database and initialize the track state table.
    ///
    /// # Errors
    ///
    /// Returns an error if the database path cannot be resolved, or the database or table cannot be opened.
    pub fn open() -> Result<Self> {
        Self::open_at(&store::database_path()?)
    }

    /// Open (or create) the database at `path` and initialize the track state table.
    ///
    /// # Errors
    ///
    /// Returns an error if the database or table cannot be created or opened.
    pub fn open_at(path: &Path) -> Result<Self> {
        let database = store::open_at(path)?;
        Self::initialize(database, path.to_path_buf())
    }

    /// Open an in-memory database and initialize the track state table.
    /// Useful for tests and as the `Default` implementation.
    ///
    /// # Errors
    ///
    /// Returns an error if the in-memory database or table cannot be created.
    pub fn open_in_memory() -> Result<Self> {
        let database = store::open_in_memory()?;
        Self::initialize(database, PathBuf::from(IN_MEMORY_PATH))
    }

    /// Create the track state table when the recorded schema version is older than the current one.
    fn initialize(database: Database, db_path: PathBuf) -> Result<Self> {
        store::migrate_component(&database, COMPONENT_NAME, SCHEMA_VERSION, |write_txn, _from_version| {
            write_txn
                .open_table(TRACKS_TABLE)
                .context("Failed to create track state table")?;
            Ok(())
        })?;
        Ok(Self { database, db_path })
    }

    /// Return the database file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.db_path.as_ref()
    }

    /// Insert or update a track entry.
    ///
    /// Returns `Ok(true)` if an existing entry was updated, `Ok(false)` if a new entry was added.
    ///
    /// # Errors
    ///
    /// Returns an error if the write transaction fails.
    pub fn insert(&self, path: &Path, metadata: &TrackMetadata) -> Result<bool> {
        let (_, updated) = self.batch_insert(&[(path, metadata)])?;
        Ok(updated == 1)
    }

    /// Insert or update track entries in one write transaction.
    ///
    /// Returns `(added_count, updated_count)`.
    ///
    /// # Errors
    ///
    /// Returns an error if the write transaction cannot be started, written, or committed.
    pub fn batch_insert(&self, entries: &[(&Path, &TrackMetadata)]) -> Result<(usize, usize)> {
        if entries.is_empty() {
            return Ok((0, 0));
        }
        let write_txn = self
            .database
            .begin_write()
            .context("Failed to begin track state write transaction")?;
        let mut added: usize = 0;
        let mut updated: usize = 0;
        {
            let mut table = write_txn
                .open_table(TRACKS_TABLE)
                .context("Failed to open track state table")?;
            for (path, metadata) in entries {
                let key = utils::path_to_string(path);
                let stored = StoredTrackState {
                    modified: metadata.modified,
                    version: metadata.version.clone(),
                };
                let previous = table
                    .insert(key.as_str(), &stored)
                    .context("Failed to insert track state")?;
                if previous.is_some() {
                    updated += 1;
                } else {
                    added += 1;
                }
            }
        }
        write_txn.commit().context("Failed to commit track state")?;
        Ok((added, updated))
    }

    /// Look up a track by path.
    ///
    /// # Errors
    ///
    /// Returns an error if the read transaction or lookup fails.
    pub fn get(&self, path: &Path) -> Result<Option<TrackMetadata>> {
        let key = utils::path_to_string(path);
        let read_txn = self
            .database
            .begin_read()
            .context("Failed to begin track state read transaction")?;
        let table = read_txn
            .open_table(TRACKS_TABLE)
            .context("Failed to open track state table")?;
        let stored = table.get(key.as_str()).context("Failed to get track state")?;
        Ok(stored.map(|guard| {
            let StoredTrackState { modified, version } = guard.value();
            TrackMetadata { modified, version }
        }))
    }

    /// Return the number of tracked entries.
    ///
    /// # Errors
    ///
    /// Returns an error if the read transaction fails.
    pub fn len(&self) -> Result<usize> {
        let read_txn = self
            .database
            .begin_read()
            .context("Failed to begin track state read transaction")?;
        let table = read_txn
            .open_table(TRACKS_TABLE)
            .context("Failed to open track state table")?;
        let count = table.len().context("Failed to count track states")?;
        Ok(usize::try_from(count).unwrap_or(usize::MAX))
    }

    /// Return `true` if the database has no tracked entries.
    ///
    /// # Errors
    ///
    /// Returns an error if the read transaction fails.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Remove outdated entries from the database.
    ///
    /// Removes entries where the version does not match the current version
    /// and entries whose path no longer exists on disk.
    /// The file system checks run on a read snapshot,
    /// so the write lock is only held while removing the outdated entries.
    /// Returns the total number of entries removed.
    ///
    /// # Errors
    ///
    /// Returns an error if reading the entries or the removal transaction fails.
    pub fn clean(&self) -> Result<usize> {
        let outdated_keys = self.outdated_keys()?;
        if outdated_keys.is_empty() {
            return Ok(0);
        }
        let write_txn = self
            .database
            .begin_write()
            .context("Failed to begin track state clean transaction")?;
        let mut removed: usize = 0;
        {
            let mut table = write_txn
                .open_table(TRACKS_TABLE)
                .context("Failed to open track state table")?;
            for key in &outdated_keys {
                if table
                    .remove(key.as_str())
                    .context("Failed to remove outdated track state")?
                    .is_some()
                {
                    removed += 1;
                }
            }
        }
        write_txn.commit().context("Failed to commit track state clean")?;
        Ok(removed)
    }

    /// Collect the keys of entries with an outdated version or a path that no longer exists.
    fn outdated_keys(&self) -> Result<Vec<String>> {
        let read_txn = self
            .database
            .begin_read()
            .context("Failed to begin track state read transaction")?;
        let table = read_txn
            .open_table(TRACKS_TABLE)
            .context("Failed to open track state table")?;
        let mut keys = Vec::new();
        for entry in table.iter().context("Failed to iterate track states")? {
            let (key, value) = entry.context("Failed to read track state")?;
            let path = key.value();
            if value.value().version != VERSION || !Path::new(path).exists() {
                keys.push(path.to_owned());
            }
        }
        Ok(keys)
    }
}

impl Default for State {
    fn default() -> Self {
        Self::open_in_memory().expect("Failed to open in-memory state database")
    }
}

impl fmt::Debug for State {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("State")
            .field("db_path", &self.db_path)
            .finish_non_exhaustive()
    }
}

impl StoredValue for StoredTrackState {
    const TYPE_NAME: &'static str = "track_rename::state::StoredTrackState";
}

#[cfg(test)]
mod test_state_insert {
    use std::path::Path;

    use super::*;

    #[test]
    fn insert_and_get_roundtrip() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let path = Path::new("/music/test.aif");
        let metadata = TrackMetadata {
            modified: 123_456_789,
            version: "1.0.0".to_string(),
        };

        state.insert(path, &metadata).expect("Failed to insert");

        let retrieved = state
            .get(path)
            .expect("Failed to get")
            .expect("Should find inserted entry");
        assert_eq!(retrieved.modified, metadata.modified);
        assert_eq!(retrieved.version, metadata.version);
    }

    #[test]
    fn returns_false_for_new_true_for_existing() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let path = Path::new("/music/test.aif");
        let meta = TrackMetadata {
            modified: 100,
            version: "1.0.0".to_string(),
        };

        let was_update = state.insert(path, &meta).expect("Failed to insert");
        assert!(!was_update, "first insert should report new entry");

        let was_update = state.insert(path, &meta).expect("Failed to insert");
        assert!(was_update, "second insert should report existing entry updated");
    }

    #[test]
    fn second_insert_updates_modified_and_version() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let track_path = Path::new("/music/update_test_track.aif");

        let original_metadata = TrackMetadata {
            modified: 100,
            version: "1.0".to_string(),
        };
        state
            .insert(track_path, &original_metadata)
            .expect("Failed to insert original track");

        let updated_metadata = TrackMetadata {
            modified: 200,
            version: "2.0".to_string(),
        };
        state
            .insert(track_path, &updated_metadata)
            .expect("Failed to insert updated track");

        let retrieved = state
            .get(track_path)
            .expect("Failed to get track")
            .expect("Track should exist after insert");

        assert_eq!(retrieved.modified, 200);
        assert_eq!(retrieved.version, "2.0");
    }

    #[test]
    fn inserts_multiple_distinct_paths() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        let paths = [
            Path::new("/music/track_a.aif"),
            Path::new("/music/track_b.mp3"),
            Path::new("/other/dir/track_c.aif"),
        ];
        let meta = TrackMetadata {
            modified: 42,
            version: "1.0".to_string(),
        };

        for path in &paths {
            state.insert(path, &meta).expect("Failed to insert track");
        }

        assert_eq!(state.len().expect("Failed to get length"), 3);

        for path in &paths {
            let retrieved = state
                .get(path)
                .expect("Failed to get track")
                .expect("Track should exist");
            assert_eq!(retrieved.modified, 42);
        }
    }

    #[test]
    fn each_path_has_independent_metadata() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        let path_a = Path::new("/music/track_a.aif");
        let path_b = Path::new("/music/track_b.aif");

        let meta_a = TrackMetadata {
            modified: 100,
            version: "1.0".to_string(),
        };
        let meta_b = TrackMetadata {
            modified: 999,
            version: "2.5".to_string(),
        };

        state.insert(path_a, &meta_a).expect("Failed to insert track_a");
        state.insert(path_b, &meta_b).expect("Failed to insert track_b");

        let retrieved_a = state.get(path_a).expect("Failed to get").expect("Should exist");
        let retrieved_b = state.get(path_b).expect("Failed to get").expect("Should exist");

        assert_eq!(retrieved_a.modified, 100);
        assert_eq!(retrieved_a.version, "1.0");
        assert_eq!(retrieved_b.modified, 999);
        assert_eq!(retrieved_b.version, "2.5");
    }

    #[test]
    fn zero_modified_timestamp() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let path = Path::new("/music/zero_ts.aif");
        let meta = TrackMetadata {
            modified: 0,
            version: "1.0".to_string(),
        };

        state.insert(path, &meta).expect("Failed to insert");
        let retrieved = state.get(path).expect("Failed to get").expect("Should exist");
        assert_eq!(retrieved.modified, 0);
    }

    #[test]
    fn max_u64_modified_timestamp_roundtrips_exactly() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let path = Path::new("/music/max_ts.aif");
        let meta = TrackMetadata {
            modified: u64::MAX,
            version: "1.0".to_string(),
        };

        state.insert(path, &meta).expect("Failed to insert");
        let retrieved = state.get(path).expect("Failed to get").expect("Should exist");
        assert_eq!(retrieved.modified, u64::MAX);
    }

    #[test]
    fn empty_version_string() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let path = Path::new("/music/empty_ver.aif");
        let meta = TrackMetadata {
            modified: 50,
            version: String::new(),
        };

        state.insert(path, &meta).expect("Failed to insert");
        let retrieved = state.get(path).expect("Failed to get").expect("Should exist");
        assert_eq!(retrieved.version, "");
    }

    #[test]
    fn path_with_unicode_characters() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let path = Path::new("/音楽/トラック.aif");
        let meta = TrackMetadata {
            modified: 300,
            version: "1.0".to_string(),
        };

        state.insert(path, &meta).expect("Failed to insert unicode path");
        let retrieved = state.get(path).expect("Failed to get").expect("Should exist");
        assert_eq!(retrieved.modified, 300);
    }

    #[test]
    fn path_with_spaces_and_special_characters() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let path = Path::new("/music/Artist Name - Song Title (Remix) [2024].aif");
        let meta = TrackMetadata {
            modified: 400,
            version: "1.0".to_string(),
        };

        state.insert(path, &meta).expect("Failed to insert");
        let retrieved = state.get(path).expect("Failed to get").expect("Should exist");
        assert_eq!(retrieved.modified, 400);
    }
}

#[cfg(test)]
mod test_state_batch_insert {
    use std::path::Path;
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn empty_batch_returns_zero_counts() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let entries: Vec<(&Path, &TrackMetadata)> = vec![];

        let (added, updated) = state.batch_insert(&entries).expect("Failed to batch insert");
        assert_eq!(added, 0);
        assert_eq!(updated, 0);
        assert!(state.is_empty().expect("Failed to check empty"));
    }

    #[test]
    fn all_new_entries_counted_as_added() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        let path1 = Path::new("/music/new1.aif");
        let path2 = Path::new("/music/new2.aif");
        let path3 = Path::new("/music/new3.mp3");
        let meta = TrackMetadata {
            modified: 100,
            version: "1.0".to_string(),
        };

        let entries: Vec<(&Path, &TrackMetadata)> = vec![(path1, &meta), (path2, &meta), (path3, &meta)];
        let (added, updated) = state.batch_insert(&entries).expect("Failed to batch insert");

        assert_eq!(added, 3);
        assert_eq!(updated, 0);
        assert_eq!(state.len().expect("Failed to get length"), 3);
    }

    #[test]
    fn all_existing_entries_counted_as_updated() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        let path1 = Path::new("/music/existing1.aif");
        let path2 = Path::new("/music/existing2.aif");
        let meta_v1 = TrackMetadata {
            modified: 100,
            version: "1.0".to_string(),
        };
        let meta_v2 = TrackMetadata {
            modified: 200,
            version: "2.0".to_string(),
        };

        state.insert(path1, &meta_v1).expect("Failed to insert");
        state.insert(path2, &meta_v1).expect("Failed to insert");

        let entries: Vec<(&Path, &TrackMetadata)> = vec![(path1, &meta_v2), (path2, &meta_v2)];
        let (added, updated) = state.batch_insert(&entries).expect("Failed to batch insert");

        assert_eq!(added, 0);
        assert_eq!(updated, 2);
        assert_eq!(state.len().expect("Failed to get length"), 2);
    }

    #[test]
    fn mixed_new_and_existing_counts() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        let path1 = Path::new("/music/track1.aif");
        let path2 = Path::new("/music/track2.aif");
        let meta = TrackMetadata {
            modified: 100,
            version: "1.0.0".to_string(),
        };

        // Pre-insert one entry so it counts as an update in the batch.
        state.insert(path1, &meta).expect("Failed to insert");

        let entries: Vec<(&Path, &TrackMetadata)> = vec![(path1, &meta), (path2, &meta)];
        let (added, updated) = state.batch_insert(&entries).expect("Failed to batch insert");
        assert_eq!(added, 1);
        assert_eq!(updated, 1);
        assert_eq!(state.len().expect("Failed to get length"), 2);
    }

    #[test]
    fn batch_inserted_values_are_retrievable() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        let path1 = Path::new("/music/batch_verify1.aif");
        let path2 = Path::new("/music/batch_verify2.mp3");
        let meta1 = TrackMetadata {
            modified: 111,
            version: "1.1".to_string(),
        };
        let meta2 = TrackMetadata {
            modified: 222,
            version: "2.2".to_string(),
        };

        let entries: Vec<(&Path, &TrackMetadata)> = vec![(path1, &meta1), (path2, &meta2)];
        state.batch_insert(&entries).expect("Failed to batch insert");

        let retrieved1 = state.get(path1).expect("Failed to get").expect("Should exist");
        assert_eq!(retrieved1.modified, 111);
        assert_eq!(retrieved1.version, "1.1");

        let retrieved2 = state.get(path2).expect("Failed to get").expect("Should exist");
        assert_eq!(retrieved2.modified, 222);
        assert_eq!(retrieved2.version, "2.2");
    }

    #[test]
    fn batch_update_overwrites_previous_values() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        let path = Path::new("/music/batch_overwrite.aif");
        let old_meta = TrackMetadata {
            modified: 100,
            version: "old".to_string(),
        };
        state.insert(path, &old_meta).expect("Failed to insert");

        let new_meta = TrackMetadata {
            modified: 999,
            version: "new".to_string(),
        };
        let entries: Vec<(&Path, &TrackMetadata)> = vec![(path, &new_meta)];
        state.batch_insert(&entries).expect("Failed to batch insert");

        let retrieved = state.get(path).expect("Failed to get").expect("Should exist");
        assert_eq!(retrieved.modified, 999);
        assert_eq!(retrieved.version, "new");
    }

    #[test]
    fn duplicate_paths_within_single_batch_uses_last_value() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        let path = Path::new("/music/dup.aif");
        let meta_first = TrackMetadata {
            modified: 100,
            version: "1.0".to_string(),
        };
        let meta_second = TrackMetadata {
            modified: 999,
            version: "2.0".to_string(),
        };

        let entries: Vec<(&Path, &TrackMetadata)> = vec![(path, &meta_first), (path, &meta_second)];
        let (added, updated) = state.batch_insert(&entries).expect("Failed to batch insert");

        // First occurrence is new, second is an update
        assert_eq!(added, 1);
        assert_eq!(updated, 1);
        assert_eq!(state.len().expect("Failed to get length"), 1);

        let retrieved = state.get(path).expect("Failed to get").expect("Should exist");
        assert_eq!(retrieved.modified, 999, "Should have the last-written value");
        assert_eq!(retrieved.version, "2.0");
    }

    #[test]
    fn batch_insert_many_entries() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        let meta = TrackMetadata {
            modified: 500,
            version: "1.0".to_string(),
        };

        let paths: Vec<PathBuf> = (0..200)
            .map(|index| PathBuf::from(format!("/music/track_{index}.aif")))
            .collect();

        let entries: Vec<(&Path, &TrackMetadata)> = paths.iter().map(|path| (path.as_path(), &meta)).collect();

        let (added, updated) = state.batch_insert(&entries).expect("Failed to batch insert");
        assert_eq!(added, 200);
        assert_eq!(updated, 0);
        assert_eq!(state.len().expect("Failed to get length"), 200);

        // Verify a sample of entries
        let sample = state
            .get(Path::new("/music/track_99.aif"))
            .expect("Failed to get")
            .expect("Should exist");
        assert_eq!(sample.modified, 500);
    }
}

#[cfg(test)]
mod test_state_clean {
    use std::path::Path;

    use super::*;

    #[test]
    fn clean_on_empty_database_returns_zero() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let removed = state.clean().expect("Failed to clean");
        assert_eq!(removed, 0);
        assert!(state.is_empty().expect("Failed to check empty"));
    }

    #[test]
    fn removes_wrong_version() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let path = Path::new("/music/test.aif");
        let old_meta = TrackMetadata {
            modified: 100,
            version: "old_version".to_string(),
        };

        state.insert(path, &old_meta).expect("Failed to insert");
        assert_eq!(state.len().expect("Failed to get length"), 1);

        let removed = state.clean().expect("Failed to clean");
        assert_eq!(removed, 1);
        assert!(state.is_empty().expect("Failed to check empty"));
    }

    #[test]
    fn removes_entries_with_nonexistent_filesystem_paths() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        let nonexistent_path_one = Path::new("/nonexistent/track_clean_test_one.aif");
        let nonexistent_path_two = Path::new("/nonexistent/track_clean_test_two.aif");

        let metadata_one = TrackMetadata {
            modified: 500,
            version: VERSION.to_string(),
        };
        let metadata_two = TrackMetadata {
            modified: 600,
            version: VERSION.to_string(),
        };

        state
            .insert(nonexistent_path_one, &metadata_one)
            .expect("Failed to insert first track");
        state
            .insert(nonexistent_path_two, &metadata_two)
            .expect("Failed to insert second track");

        assert_eq!(state.len().expect("Failed to get length"), 2);

        let removed_count = state.clean().expect("Failed to clean state");
        assert_eq!(removed_count, 2);
        assert!(state.is_empty().expect("Failed to check if state is empty"));
    }

    #[test]
    fn retains_entries_with_current_version_and_existing_path() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let meta = TrackMetadata {
            modified: 100,
            version: VERSION.to_string(),
        };

        state.insert(&path, &meta).expect("Failed to insert");
        assert_eq!(state.len().expect("Failed to get length"), 1);

        let removed = state.clean().expect("Failed to clean");
        assert_eq!(
            removed, 0,
            "Entry with current version and existing path should be retained"
        );
        assert_eq!(state.len().expect("Failed to get length"), 1);
    }

    #[test]
    fn removes_wrong_version_and_nonexistent_paths_together() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        // Entry 1: wrong version (will be removed by version check)
        let wrong_version_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let wrong_version_meta = TrackMetadata {
            modified: 100,
            version: "ancient_version".to_string(),
        };
        state
            .insert(&wrong_version_path, &wrong_version_meta)
            .expect("Failed to insert");

        // Entry 2: correct version but nonexistent path (will be removed by fs check)
        let nonexistent_path = Path::new("/does/not/exist/track.aif");
        let current_version_meta = TrackMetadata {
            modified: 200,
            version: VERSION.to_string(),
        };
        state
            .insert(nonexistent_path, &current_version_meta)
            .expect("Failed to insert");

        // Entry 3: correct version and existing path (should be retained)
        let valid_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let valid_meta = TrackMetadata {
            modified: 300,
            version: VERSION.to_string(),
        };
        state.insert(&valid_path, &valid_meta).expect("Failed to insert");

        // Entry 1 and entry 3 have the same path so only 2 entries exist.
        // Entry 1 was overwritten by entry 3 (same path, upsert).
        // Entry 2 is the nonexistent path.
        assert_eq!(state.len().expect("Failed to get length"), 2);

        let removed = state.clean().expect("Failed to clean");
        // Only the nonexistent path should be removed (entry 3 replaced entry 1)
        assert_eq!(removed, 1, "Should remove only the nonexistent-path entry");
        assert_eq!(state.len().expect("Failed to get length"), 1);

        // The surviving entry should be the valid one
        let surviving = state.get(&valid_path).expect("Failed to get").expect("Should exist");
        assert_eq!(surviving.modified, 300);
        assert_eq!(surviving.version, VERSION);
    }

    #[test]
    fn removes_both_wrong_version_and_nonexistent_in_separate_passes() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        // Entry with wrong version (will be removed in first pass)
        let path_wrong_ver = Path::new("/music/wrong_version.aif");
        let meta_wrong_ver = TrackMetadata {
            modified: 100,
            version: "0.0.1".to_string(),
        };
        state.insert(path_wrong_ver, &meta_wrong_ver).expect("Failed to insert");

        // Entry with correct version but nonexistent path (removed in second pass)
        let path_nonexistent = Path::new("/nonexistent/correct_version.aif");
        let meta_correct_ver = TrackMetadata {
            modified: 200,
            version: VERSION.to_string(),
        };
        state
            .insert(path_nonexistent, &meta_correct_ver)
            .expect("Failed to insert");

        assert_eq!(state.len().expect("Failed to get length"), 2);

        let removed = state.clean().expect("Failed to clean");
        assert_eq!(removed, 2, "Both entries should be removed");
        assert!(state.is_empty().expect("Failed to check empty"));
    }

    #[test]
    fn return_value_matches_actual_removals() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        // Insert 3 entries with wrong version
        for index in 0..3 {
            let path_string = format!("/music/wrong_v_{index}.aif");
            let path = Path::new(&path_string);
            let meta = TrackMetadata {
                modified: 100,
                version: "wrong".to_string(),
            };
            state.insert(path, &meta).expect("Failed to insert");
        }

        // Insert 2 entries with correct version but nonexistent paths
        for index in 0..2 {
            let path_string = format!("/nonexistent/correct_v_{index}.aif");
            let path = Path::new(&path_string);
            let meta = TrackMetadata {
                modified: 200,
                version: VERSION.to_string(),
            };
            state.insert(path, &meta).expect("Failed to insert");
        }

        assert_eq!(state.len().expect("Failed to get length"), 5);

        let removed = state.clean().expect("Failed to clean");
        assert_eq!(removed, 5, "All 5 entries should be removed");
        assert_eq!(state.len().expect("Failed to get length"), 0);
    }
}

#[cfg(test)]
mod test_state_queries {
    use std::path::Path;

    use super::*;

    #[test]
    fn get_returns_none_for_missing() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let result = state.get(Path::new("/nonexistent/path.aif")).expect("Failed to get");
        assert!(result.is_none());
    }

    #[test]
    fn repeated_gets_return_same_result() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let path = Path::new("/music/stable.aif");
        let meta = TrackMetadata {
            modified: 42,
            version: "1.0".to_string(),
        };
        state.insert(path, &meta).expect("Failed to insert");

        let first = state.get(path).expect("Failed to get").expect("Should exist");
        let second = state.get(path).expect("Failed to get").expect("Should exist");
        let third = state.get(path).expect("Failed to get").expect("Should exist");

        assert_eq!(first.modified, second.modified);
        assert_eq!(second.modified, third.modified);
        assert_eq!(first.version, second.version);
    }

    #[test]
    fn get_missing_path_does_not_affect_existing_entries() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let existing_path = Path::new("/music/exists.aif");
        let missing_path = Path::new("/music/missing.aif");
        let meta = TrackMetadata {
            modified: 42,
            version: "1.0".to_string(),
        };
        state.insert(existing_path, &meta).expect("Failed to insert");

        let result = state.get(missing_path).expect("Failed to get");
        assert!(result.is_none());

        let existing = state.get(existing_path).expect("Failed to get").expect("Should exist");
        assert_eq!(existing.modified, 42);
        assert_eq!(state.len().expect("Failed to get length"), 1);
    }

    #[test]
    fn len_and_is_empty() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        assert!(state.is_empty().expect("Failed to check empty"));
        assert_eq!(state.len().expect("Failed to get length"), 0);

        let path = Path::new("/music/test.aif");
        let meta = TrackMetadata {
            modified: 100,
            version: "1.0.0".to_string(),
        };
        state.insert(path, &meta).expect("Failed to insert");

        assert!(!state.is_empty().expect("Failed to check empty"));
        assert_eq!(state.len().expect("Failed to get length"), 1);
    }

    #[test]
    fn len_tracks_inserts_upserts_and_cleans() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");

        assert_eq!(state.len().expect("Failed to get length"), 0);

        let meta = TrackMetadata {
            modified: 100,
            version: "old".to_string(),
        };

        for index in 0..5 {
            let path_string = format!("/music/track_{index}.aif");
            let path = Path::new(&path_string);
            state.insert(path, &meta).expect("Failed to insert");
        }
        assert_eq!(state.len().expect("Failed to get length"), 5);

        // Upsert one existing entry (len should stay the same)
        let path_zero = Path::new("/music/track_0.aif");
        state.insert(path_zero, &meta).expect("Failed to insert");
        assert_eq!(state.len().expect("Failed to get length"), 5);

        // Clean removes all (wrong version + nonexistent paths)
        let removed = state.clean().expect("Failed to clean");
        assert_eq!(removed, 5);
        assert_eq!(state.len().expect("Failed to get length"), 0);
    }

    #[test]
    fn is_empty_reflects_state_through_lifecycle() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        assert!(state.is_empty().expect("Failed to check empty"));

        let path = Path::new("/nonexistent/track.aif");
        let meta = TrackMetadata {
            modified: 100,
            version: "old".to_string(),
        };
        state.insert(path, &meta).expect("Failed to insert");
        assert!(!state.is_empty().expect("Failed to check empty"));

        state.clean().expect("Failed to clean");
        assert!(state.is_empty().expect("Failed to check empty"));
    }

    #[test]
    fn in_memory_state_path_returns_memory_string() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        assert_eq!(state.path().to_string_lossy(), ":memory:");
    }

    #[test]
    fn debug_impl_contains_struct_name_and_path() {
        let state = State::open_in_memory().expect("Failed to open in-memory state");
        let debug_str = format!("{state:?}");
        assert!(debug_str.contains("State"));
        assert!(debug_str.contains(":memory:"));
    }

    #[test]
    fn default_impl_creates_empty_state() {
        let state = State::default();
        assert!(state.is_empty().expect("Failed to check empty"));
    }

    #[test]
    fn reopening_a_file_database_keeps_entries_and_schema_version() {
        let directory = tempfile::tempdir().expect("Failed to create temp directory");
        let db_path = directory.path().join("cli-tools.redb");
        let path = Path::new("/music/persisted.aif");
        let meta = TrackMetadata {
            modified: 100,
            version: "1.0".to_string(),
        };

        {
            let state = State::open_at(&db_path).expect("First open should succeed");
            assert_eq!(state.path(), db_path);
            state.insert(path, &meta).expect("Failed to insert");
        }

        let state = State::open_at(&db_path).expect("Second open should succeed");
        assert_eq!(state.len().expect("Failed to get length"), 1);
        assert_eq!(state.get(path).expect("Failed to get"), Some(meta));
        assert_eq!(
            store::current_component_version(&state.database, COMPONENT_NAME).expect("Failed to read schema version"),
            SCHEMA_VERSION
        );
    }

    #[test]
    fn shares_a_database_with_other_tables() {
        let directory = tempfile::tempdir().expect("Failed to create temp directory");
        let db_path = directory.path().join("cli-tools.redb");
        let other_table: TableDefinition<&str, u64> = TableDefinition::new("other_tool_items");
        {
            let database = store::open_at(&db_path).expect("Failed to open database");
            let write_txn = database.begin_write().expect("Failed to begin write");
            write_txn
                .open_table(other_table)
                .expect("Failed to open other table")
                .insert("item", 7)
                .expect("Failed to insert other item");
            write_txn.commit().expect("Failed to commit other item");
        }

        let state = State::open_at(&db_path).expect("Failed to open state");
        assert!(state.is_empty().expect("Failed to check empty"));
        let read_txn = state.database.begin_read().expect("Failed to begin read");
        let table = read_txn.open_table(other_table).expect("Failed to open other table");
        assert_eq!(
            table
                .get("item")
                .expect("Failed to get other item")
                .map(|guard| guard.value()),
            Some(7)
        );
    }
}

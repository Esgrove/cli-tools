//! Queue of completed path changes that the filefind daemon and CLI apply to the index in the background.
//!
//! Tools that move, rename, or remove files record their [`PathChange`] values with [`enqueue_default`]
//! or [`enqueue_default_simultaneous_file_moves`] when their run ends.
//! Queuing is one short transaction that resolves no roots and touches no other drive,
//! so the tools exit right after their own work.
//! The daemon drains the queue once per loop tick, and the CLI drains it before it reads the index,
//! both through [`drain_pending`], which applies each batch through an [`IndexUpdater`].
//!
//! Each batch is deleted in the same transaction that applies it,
//! so a crash or a second drainer never applies a batch twice or loses one.
//! Every change is idempotent, so a batch the daemon already followed through the USN journal changes nothing.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cli_tools_common::PathChange;

use crate::config::UserConfig;
use crate::database::Database;
use crate::database::schema::{StoredPendingBatch, StoredPendingChange};
use crate::index_updates::{IndexUpdateReport, IndexUpdater, absolute_path_string};

/// What draining the queue did to the index.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DrainReport {
    /// Number of batches applied and removed from the queue.
    pub batches: usize,
    /// Combined counts and errors of the applied changes.
    pub report: IndexUpdateReport,
    /// The changes that moved or removed a directory, for callers that cache directory paths.
    /// A change that was applied carries the paths the index stores, any other is as it was queued.
    pub directory_changes: Vec<PathChange>,
}

/// Queue `changes` for the user's filefind index, when there is one, and return the warnings to show.
///
/// Tools call this once after a run instead of applying the changes themselves.
/// It returns no warnings when there are no changes or no index database, and never creates the database.
/// Index problems never fail the tool, they only come back as warnings.
#[must_use]
pub fn enqueue_default(changes: &[PathChange]) -> Vec<String> {
    enqueue_with_config(&UserConfig::load(), changes, false)
}

/// Queue a simultaneous batch of file moves for the user's filefind index and return the warnings to show.
///
/// The moves apply together as one unit, so swaps and chains of renames keep each entry with its file.
#[must_use]
pub fn enqueue_default_simultaneous_file_moves(changes: &[PathChange]) -> Vec<String> {
    enqueue_with_config(&UserConfig::load(), changes, true)
}

/// Queue `changes` as one batch in `database`, returning a warning for each change that cannot be stored.
///
/// Relative paths are resolved against the current directory, since the index stores absolute paths.
///
/// # Errors
/// Returns an error if the batch cannot be written.
pub fn enqueue(database: &Database, changes: &[PathChange], simultaneous: bool) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    let mut stored_changes = Vec::with_capacity(changes.len());
    for change in changes {
        match stored_change_from_path_change(change) {
            Ok(stored) => stored_changes.push(stored),
            Err(error) => warnings.push(format!("{}: {error:#}", change.source().display())),
        }
    }
    if stored_changes.is_empty() {
        return Ok(warnings);
    }

    let created_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX));
    let batch = StoredPendingBatch {
        simultaneous,
        created_time,
        changes: stored_changes,
    };
    let _ = database.enqueue_pending_batch(batch)?;
    Ok(warnings)
}

/// Return whether the queue holds any change.
///
/// # Errors
/// Returns an error if the queue cannot be read.
pub fn has_pending(database: &Database) -> Result<bool> {
    database.has_pending_batches()
}

/// Return the number of queued changes.
///
/// # Errors
/// Returns an error if the queue cannot be read.
pub fn pending_count(database: &Database) -> Result<usize> {
    database.pending_change_count()
}

/// Apply every queued batch to the index in order, removing each batch as it is applied.
///
/// Errors of single changes are collected in the report and their batch is still removed,
/// since applying it again would fail the same way.
/// A failure to read the queue or commit a batch stops the drain, keeps that batch queued,
/// and is reported as an error.
#[must_use]
pub fn drain_pending(updater: &IndexUpdater) -> DrainReport {
    let mut drain = DrainReport::default();
    loop {
        match drain_next_batch(updater, &mut drain) {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                drain.report.errors.push(format!("{error:#}"));
                break;
            }
        }
    }
    drain
}

/// Drain the queue of the index named by `config` and return the warnings to show.
///
/// Returns no warnings when there is no index database.
#[must_use]
pub fn drain_with_config(config: &UserConfig) -> Vec<String> {
    match IndexUpdater::open_with_config(config) {
        Ok(Some(updater)) => drain_pending(&updater).report.errors,
        Ok(None) => Vec::new(),
        Err(error) => vec![format!("{error:#}")],
    }
}

/// Convert `change` to its stored form, resolving its paths to absolute UTF-8 strings.
fn stored_change_from_path_change(change: &PathChange) -> Result<StoredPendingChange> {
    Ok(match change {
        PathChange::Moved { from, to, is_directory } => StoredPendingChange::Moved {
            from_path: absolute_path_string(from)?,
            to_path: absolute_path_string(to)?,
            is_directory: *is_directory,
        },
        PathChange::Removed { path, is_directory } => StoredPendingChange::Removed {
            from_path: absolute_path_string(path)?,
            is_directory: *is_directory,
        },
    })
}

/// Convert a [`StoredPendingChange`] back to a [`PathChange`].
fn path_change_from_stored(stored: StoredPendingChange) -> PathChange {
    match stored {
        StoredPendingChange::Moved {
            from_path,
            to_path,
            is_directory,
        } => PathChange::Moved {
            from: from_path.into(),
            to: to_path.into(),
            is_directory,
        },
        StoredPendingChange::Removed {
            from_path,
            is_directory,
        } => PathChange::Removed {
            path: from_path.into(),
            is_directory,
        },
    }
}

/// Build a [`StoredPendingBatch`] from `changes`, returning the batch (when non-empty) and per-path warnings.
fn build_pending_batch(changes: &[PathChange], simultaneous: bool) -> (Option<StoredPendingBatch>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut stored_changes = Vec::with_capacity(changes.len());
    for change in changes {
        match stored_change_from_path_change(change) {
            Ok(stored) => stored_changes.push(stored),
            Err(error) => warnings.push(format!("{}: {error:#}", change.source().display())),
        }
    }
    if stored_changes.is_empty() {
        return (None, warnings);
    }

    let created_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX));
    (
        Some(StoredPendingBatch {
            simultaneous,
            created_time,
            changes: stored_changes,
        }),
        warnings,
    )
}

/// Queue `changes` for the index named by `config` and return the warnings to show.
///
/// When only a legacy `SQLite` index exists and `filefind.redb` has not migrated yet,
/// stages the batch into `filefind.redb` without marking `filefind_index` as migrated
/// so changes replay in order after legacy import.
/// When neither index exists, creates nothing and returns no warnings.
fn enqueue_with_config(config: &UserConfig, changes: &[PathChange], simultaneous: bool) -> Vec<String> {
    if changes.is_empty() {
        return Vec::new();
    }
    let database_path = config.database_path();
    let resolved = match Database::resolve_paths(&database_path) {
        Ok(resolved) => resolved,
        Err(error) => return vec![format!("Failed to resolve the filefind index path: {error:#}")],
    };

    if !resolved.destination.is_file() && resolved.legacy_sources.is_empty() {
        return Vec::new();
    }

    let already_migrated = if resolved.destination.is_file() {
        match cli_tools_db::store::open_read_only_at(&resolved.destination) {
            Ok(Some(redb)) => match cli_tools_db::store::current_component_version(
                &redb,
                crate::database::schema::INDEX_SCHEMA_COMPONENT,
            ) {
                Ok(version) => version >= 1,
                Err(error) => return vec![format!("Failed to inspect the filefind index schema: {error:#}")],
            },
            Ok(None) => false,
            Err(error) => return vec![format!("Failed to open the filefind index: {error:#}")],
        }
    } else {
        false
    };

    if already_migrated {
        let database = match Database::open(&resolved.destination) {
            Ok(database) => database,
            Err(error) => return vec![format!("Failed to open the filefind index: {error:#}")],
        };
        return match enqueue(&database, changes, simultaneous) {
            Ok(warnings) => warnings,
            Err(error) => vec![format!("{error:#}")],
        };
    }

    let (maybe_batch, mut warnings) = build_pending_batch(changes, simultaneous);
    if let Some(batch) = maybe_batch
        && let Err(error) = Database::stage_pre_migration_batch(&resolved.destination, batch)
    {
        warnings.push(format!(
            "Failed to stage pre-migration filefind index changes: {error:#}"
        ));
    }
    warnings
}

/// Apply and remove the oldest queued batch in one transaction, returning false when the queue is empty.
fn drain_next_batch(updater: &IndexUpdater, drain: &mut DrainReport) -> Result<bool> {
    let database = updater.database();
    let session = database
        .begin_write_session()
        .context("Failed to begin applying queued changes")?;
    let Some((batch_id, batch)) = session
        .read_oldest_pending_batch()
        .context("Failed to read the pending index changes")?
    else {
        return Ok(false);
    };

    let changes: Vec<PathChange> = batch.changes.into_iter().map(path_change_from_stored).collect();
    let mut directory_changes = Vec::new();
    let report = if batch.simultaneous {
        updater.apply_simultaneous_file_moves_in_session(&session, &changes)
    } else {
        updater.apply_in_session_reporting_directories(&session, &changes, &mut directory_changes)
    };
    session.delete_pending_batch(batch_id)?;
    session
        .commit()
        .context("Failed to commit the applied queued changes")?;

    drain.batches += 1;
    drain.report.moved += report.moved;
    drain.report.removed += report.removed;
    drain.report.not_indexed += report.not_indexed;
    drain.report.errors.extend(report.errors);
    drain.directory_changes.extend(directory_changes);
    Ok(true)
}

#[cfg(test)]
mod test_index_queue {
    use std::ffi::OsString;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;
    #[cfg(windows)]
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    /// A temporary index whose volume and configured root is the `indexed` directory of a temporary tree.
    struct QueueIndex {
        temp: TempDir,
        config: UserConfig,
    }

    impl QueueIndex {
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            fs::create_dir_all(temp.path().join("indexed")).unwrap();
            let mut config = UserConfig::default();
            config.daemon.database_path = Some(temp.path().join("filefind.redb"));
            config.daemon.paths = vec![temp.path().join("indexed").to_string_lossy().to_string()];
            let index = Self { temp, config };
            index
                .database()
                .upsert_volume(&IndexedVolume::new(
                    "QUEUE".into(),
                    index.temp.path().to_string_lossy().to_string(),
                    VolumeType::Local,
                ))
                .unwrap();
            index
        }

        fn database(&self) -> Database {
            Database::open(&self.config.database_path()).unwrap()
        }

        fn path(&self, name: &str) -> PathBuf {
            self.temp.path().join("indexed").join(name)
        }

        fn index(&self, names: &[&str]) {
            let database = self.database();
            let volume_id = database
                .get_volume_id_for_path(&self.path("").to_string_lossy())
                .unwrap()
                .unwrap();
            for name in names {
                let full_path = self.path(name).to_string_lossy().to_string();
                database
                    .insert_file(&FileEntry::new(volume_id, (*name).to_string(), full_path, false))
                    .unwrap();
            }
        }

        fn indexed_names(&self) -> Vec<String> {
            let mut names: Vec<String> = self
                .database()
                .search_by_path("", 1000)
                .unwrap()
                .into_iter()
                .map(|entry| entry.name)
                .collect();
            names.sort();
            names
        }

        fn updater(&self) -> IndexUpdater {
            IndexUpdater::open_with_config(&self.config).unwrap().unwrap()
        }
    }

    #[test]
    fn queued_changes_do_not_touch_the_index_until_drained() {
        let index = QueueIndex::new();
        index.index(&["a.txt"]);

        let warnings = enqueue_with_config(
            &index.config,
            &[PathChange::moved_file(index.path("a.txt"), index.path("b.txt"))],
            false,
        );

        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(index.indexed_names(), vec!["a.txt"]);
        assert_eq!(pending_count(&index.database()).unwrap(), 1);

        let drain = drain_pending(&index.updater());

        assert_eq!(drain.batches, 1);
        assert_eq!(drain.report.moved, 1);
        assert_eq!(drain.report.errors, Vec::<String>::new());
        assert_eq!(index.indexed_names(), vec!["b.txt"]);
        assert!(!has_pending(&index.database()).unwrap());
    }

    #[test]
    fn batches_drain_in_the_order_they_were_queued() {
        let index = QueueIndex::new();
        index.index(&["a.txt"]);
        let database = index.database();

        enqueue(
            &database,
            &[PathChange::moved_file(index.path("a.txt"), index.path("b.txt"))],
            false,
        )
        .unwrap();
        enqueue(
            &database,
            &[PathChange::moved_file(index.path("b.txt"), index.path("c.txt"))],
            false,
        )
        .unwrap();
        enqueue(&database, &[PathChange::removed_file(index.path("c.txt"))], false).unwrap();

        let drain = drain_pending(&index.updater());

        assert_eq!(drain.batches, 3);
        assert_eq!(drain.report.moved, 2);
        assert_eq!(drain.report.removed, 1);
        assert_eq!(index.indexed_names(), Vec::<String>::new());
    }

    #[test]
    fn a_simultaneous_batch_swaps_entries_as_one_unit() {
        let index = QueueIndex::new();
        index.index(&["a.txt", "b.txt"]);
        let database = index.database();
        let mut entry_a = database
            .get_file_by_path(&index.path("a.txt").to_string_lossy())
            .unwrap()
            .unwrap();
        entry_a.size = 1;
        database.insert_file(&entry_a).unwrap();

        enqueue(
            &database,
            &[
                PathChange::moved_file(index.path("a.txt"), index.path("b.txt")),
                PathChange::moved_file(index.path("b.txt"), index.path("a.txt")),
            ],
            true,
        )
        .unwrap();
        let drain = drain_pending(&index.updater());

        assert_eq!(drain.report.errors, Vec::<String>::new());
        assert_eq!(drain.report.moved, 2);
        let swapped = index
            .database()
            .get_file_by_path(&index.path("b.txt").to_string_lossy())
            .unwrap()
            .unwrap();
        assert_eq!(swapped.size, 1, "the entry of a.txt now lives at b.txt");
    }

    #[test]
    fn draining_twice_applies_each_batch_once() {
        let index = QueueIndex::new();
        index.index(&["a.txt"]);
        enqueue(
            &index.database(),
            &[PathChange::moved_file(index.path("a.txt"), index.path("b.txt"))],
            false,
        )
        .unwrap();

        let first = drain_pending(&index.updater());
        let second = drain_pending(&index.updater());

        assert_eq!(first.batches, 1);
        assert_eq!(second, DrainReport::default());
        assert_eq!(index.indexed_names(), vec!["b.txt"]);
    }

    #[test]
    fn concurrent_drainers_apply_every_batch_exactly_once() {
        let index = QueueIndex::new();
        let names: Vec<String> = (0..40).map(|number| format!("file{number:02}.txt")).collect();
        let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
        index.index(&name_refs);
        let database = index.database();
        for name in &names {
            enqueue(
                &database,
                &[PathChange::moved_file(
                    index.path(name),
                    index.path(&format!("{name}.moved")),
                )],
                false,
            )
            .unwrap();
        }

        let first = index.updater();
        let second = index.updater();
        let (first_drain, second_drain) = std::thread::scope(|scope| {
            let first_handle = scope.spawn(move || drain_pending(&first));
            let second_handle = scope.spawn(move || drain_pending(&second));
            (first_handle.join().unwrap(), second_handle.join().unwrap())
        });

        assert_eq!(first_drain.batches + second_drain.batches, names.len());
        assert_eq!(first_drain.report.moved + second_drain.report.moved, names.len());
        assert!(first_drain.report.errors.is_empty(), "{:?}", first_drain.report.errors);
        assert!(
            second_drain.report.errors.is_empty(),
            "{:?}",
            second_drain.report.errors
        );
        assert!(
            index
                .indexed_names()
                .iter()
                .all(|name| name.rsplit('.').next() == Some("moved"))
        );
    }

    #[test]
    fn directory_changes_are_reported_for_path_caches() {
        let index = QueueIndex::new();
        enqueue(
            &index.database(),
            &[
                PathChange::moved_directory(index.path("old"), index.path("new")),
                PathChange::moved_file(index.path("x.txt"), index.path("y.txt")),
                PathChange::removed_directory(index.path("gone")),
            ],
            false,
        )
        .unwrap();

        let drain = drain_pending(&index.updater());

        assert_eq!(
            drain.directory_changes,
            vec![
                PathChange::moved_directory(index.path("old"), index.path("new")),
                PathChange::removed_directory(index.path("gone")),
            ]
        );
    }

    #[test]
    fn applied_directory_changes_are_reported_in_the_stored_spelling() {
        let index = QueueIndex::new();
        index.index(&["old", "gone"]);
        let mut old_with_separator = index.path("old").into_os_string();
        old_with_separator.push(std::path::MAIN_SEPARATOR_STR);
        let mut gone_with_separator = index.path("gone").into_os_string();
        gone_with_separator.push(std::path::MAIN_SEPARATOR_STR);
        enqueue(
            &index.database(),
            &[
                PathChange::moved_directory(PathBuf::from(old_with_separator), index.path("new")),
                PathChange::removed_directory(PathBuf::from(gone_with_separator)),
            ],
            false,
        )
        .unwrap();

        let drain = drain_pending(&index.updater());

        assert_eq!(drain.report.moved, 1, "{:?}", drain.report);
        assert_eq!(drain.report.removed, 1, "{:?}", drain.report);
        assert_eq!(
            drain.directory_changes,
            vec![
                PathChange::moved_directory(index.path("old"), index.path("new")),
                PathChange::removed_directory(index.path("gone")),
            ]
        );
    }

    #[test]
    #[cfg(windows)]
    fn a_differently_spelled_directory_change_is_reported_in_the_stored_spelling() {
        let index = QueueIndex::new();
        index.index(&["Old", "Gone"]);
        let lowercase = |name: &str| PathBuf::from(index.path(name).to_string_lossy().to_lowercase());
        enqueue(
            &index.database(),
            &[
                PathChange::moved_directory(lowercase("Old"), lowercase("").join("New")),
                PathChange::removed_file(lowercase("Gone")),
            ],
            false,
        )
        .unwrap();
        index
            .database()
            .insert_file(&FileEntry::new(
                1,
                "Gone".into(),
                index.path("Gone").to_string_lossy().to_string(),
                true,
            ))
            .unwrap();

        let drain = drain_pending(&index.updater());

        assert_eq!(drain.report.moved, 1, "{:?}", drain.report);
        assert_eq!(drain.report.removed, 1, "{:?}", drain.report);
        assert_eq!(
            drain.directory_changes,
            vec![
                PathChange::moved_directory(index.path("Old"), index.path("New")),
                PathChange::removed_directory(index.path("Gone")),
            ]
        );
    }

    #[test]
    fn queuing_without_an_index_does_nothing_and_creates_no_database() {
        let temp = TempDir::new().unwrap();
        let mut config = UserConfig::default();
        let database_path = temp.path().join("filefind.redb");
        config.daemon.database_path = Some(database_path.clone());

        let warnings = enqueue_with_config(
            &config,
            &[PathChange::moved_file(temp.path().join("a"), temp.path().join("b"))],
            false,
        );

        assert_eq!(warnings, Vec::<String>::new());
        assert!(!database_path.exists());
        assert_eq!(drain_with_config(&config), Vec::<String>::new());
        assert!(!database_path.exists());
    }

    #[test]
    fn a_change_with_a_path_the_index_cannot_store_is_a_warning_and_the_rest_are_queued() {
        let index = QueueIndex::new();

        let warnings = enqueue(
            &index.database(),
            &[
                PathChange::removed_file(non_utf8_path(&index.path(""))),
                PathChange::removed_file(index.path("a.txt")),
            ],
            false,
        )
        .unwrap();

        assert_eq!(warnings.len(), 1);
        assert_eq!(pending_count(&index.database()).unwrap(), 1);
    }

    #[test]
    fn queued_relative_paths_are_stored_as_absolute_paths() {
        let index = QueueIndex::new();
        let database = index.database();

        enqueue(&database, &[PathChange::removed_file(Path::new("relative.txt"))], false).unwrap();

        let session = database.begin_write_session().unwrap();
        let (_, batch) = session.read_oldest_pending_batch().unwrap().unwrap();
        let StoredPendingChange::Removed { from_path, .. } = &batch.changes[0] else {
            panic!("expected removed change");
        };
        assert_eq!(
            from_path,
            &std::env::current_dir()
                .unwrap()
                .join("relative.txt")
                .to_string_lossy()
                .into_owned()
        );
    }

    /// A path under `parent` whose file name is not valid UTF-8.
    fn non_utf8_path(parent: &Path) -> PathBuf {
        #[cfg(windows)]
        let name = OsString::from_wide(&[0xD800, u16::from(b'x')]);
        #[cfg(unix)]
        let name = OsString::from_vec(vec![0xFF, b'x']);
        parent.join(name)
    }
}

#[cfg(all(test, feature = "legacy-sqlite-import"))]
mod test_pre_migration_queue {
    use std::path::Path;

    use cli_tools_db::legacy_sqlite::rusqlite::Connection;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn enqueue_creates_nothing_when_neither_redb_nor_legacy_sqlite_exists() {
        let directory = TempDir::new().unwrap();
        let redb_path = directory.path().join("filefind.redb");
        let mut config = UserConfig::default();
        config.daemon.database_path = Some(redb_path.clone());

        let warnings = enqueue_with_config(
            &config,
            &[PathChange::removed_file(directory.path().join("gone.txt"))],
            false,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(
            !redb_path.exists(),
            "enqueue must not create filefind.redb when no index exists"
        );
    }

    fn seed_legacy_sqlite_with_move(legacy_path: &Path, root: &Path, original_path: &Path, legacy_moved_path: &Path) {
        let connection = Connection::open(legacy_path).expect("create legacy filefind sqlite");
        connection
            .execute_batch(
                "CREATE TABLE volumes (
                     id INTEGER PRIMARY KEY,
                     serial_number TEXT NOT NULL UNIQUE,
                     label TEXT,
                     mount_point TEXT NOT NULL,
                     volume_type TEXT NOT NULL,
                     is_online INTEGER NOT NULL DEFAULT 1,
                     last_scan_time INTEGER,
                     last_usn INTEGER
                 );
                 CREATE TABLE files (
                     id INTEGER PRIMARY KEY,
                     volume_id INTEGER NOT NULL,
                     parent_id INTEGER,
                     name TEXT NOT NULL,
                     full_path TEXT NOT NULL UNIQUE,
                     is_directory INTEGER NOT NULL DEFAULT 0,
                     size INTEGER NOT NULL DEFAULT 0,
                     created_time INTEGER,
                     modified_time INTEGER,
                     mft_reference INTEGER
                 );
                 CREATE TABLE pending_path_changes (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     batch_id INTEGER NOT NULL,
                     batch_kind TEXT NOT NULL,
                     change_kind TEXT NOT NULL,
                     from_path TEXT NOT NULL,
                     to_path TEXT,
                     is_directory INTEGER NOT NULL DEFAULT 0,
                     created_time INTEGER NOT NULL DEFAULT 0
                 );",
            )
            .expect("create legacy tables");
        connection
            .execute(
                "INSERT INTO volumes VALUES (1, 'SER-1', 'Root', ?1, 'local', 1, NULL, NULL)",
                [root.to_string_lossy().as_ref()],
            )
            .expect("insert legacy volume");
        connection
            .execute(
                "INSERT INTO files VALUES (1, 1, NULL, 'alpha.mkv', ?1, 0, 5, NULL, NULL, NULL)",
                [original_path.to_string_lossy().as_ref()],
            )
            .expect("insert legacy file");
        connection
            .execute(
                "INSERT INTO pending_path_changes (batch_id, batch_kind, change_kind, from_path, to_path, is_directory, created_time)
                 VALUES (1, 'ordered', 'moved', ?1, ?2, 0, 100)",
                [
                    original_path.to_string_lossy().as_ref(),
                    legacy_moved_path.to_string_lossy().as_ref(),
                ],
            )
            .expect("insert legacy pending change");
    }

    #[test]
    fn pre_migration_batches_stage_without_marking_migrated_and_replay_after_legacy_import() {
        let directory = TempDir::new().unwrap();
        let root = directory.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let legacy_path = directory.path().join("filefind.db");
        let redb_path = directory.path().join("filefind.redb");

        let original_path = root.join("alpha.mkv");
        let legacy_moved_path = root.join("beta.mkv");
        let final_moved_path = root.join("gamma.mkv");
        std::fs::write(&final_moved_path, b"video").unwrap();
        seed_legacy_sqlite_with_move(&legacy_path, &root, &original_path, &legacy_moved_path);

        let mut config = UserConfig::default();
        config.daemon.database_path = Some(redb_path.clone());
        config.daemon.paths = vec![root.to_string_lossy().into_owned()];

        // Later v15 tool move before migration: beta.mkv -> gamma.mkv.
        let warnings = enqueue_with_config(
            &config,
            &[PathChange::moved_file(&legacy_moved_path, &final_moved_path)],
            false,
        );
        assert!(warnings.is_empty(), "{warnings:?}");

        // Staging must NOT mark filefind_index as migrated yet!
        assert!(
            Database::pending_migration(&redb_path).unwrap().is_some(),
            "staging pre-migration changes must leave filefind_index pending migration"
        );

        // Now migrate and drain: legacy alpha->beta runs FIRST, then staged beta->gamma runs SECOND!
        let drain_warnings = drain_with_config(&config);
        assert!(drain_warnings.is_empty(), "{drain_warnings:?}");

        let database = Database::open(&redb_path).unwrap();
        assert!(
            database
                .get_file_by_path(&original_path.to_string_lossy())
                .unwrap()
                .is_none()
        );
        assert!(
            database
                .get_file_by_path(&legacy_moved_path.to_string_lossy())
                .unwrap()
                .is_none()
        );
        assert!(
            database
                .get_file_by_path(&final_moved_path.to_string_lossy())
                .unwrap()
                .is_some(),
            "expected legacy move followed by pre-migration staged move to reach final destination"
        );
    }
}

#[cfg(test)]
mod test_simultaneous_replay_preservation {
    use std::fs;
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    use super::*;
    use crate::database::SimultaneousFileMove;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    struct ReplayIndex {
        temp: TempDir,
        config: UserConfig,
        volume_id: i64,
    }

    impl ReplayIndex {
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            fs::create_dir_all(temp.path().join("indexed")).unwrap();
            fs::create_dir_all(temp.path().join("outside")).unwrap();
            let mut config = UserConfig::default();
            config.daemon.database_path = Some(temp.path().join("filefind.redb"));
            config.daemon.paths = vec![temp.path().join("indexed").to_string_lossy().to_string()];
            let database = Database::open(&config.database_path()).unwrap();
            let volume_id = database
                .upsert_volume(&IndexedVolume::new(
                    "REPLAY".into(),
                    temp.path().to_string_lossy().to_string(),
                    VolumeType::Local,
                ))
                .unwrap();
            drop(database);
            Self {
                temp,
                config,
                volume_id,
            }
        }

        fn database(&self) -> Database {
            Database::open(&self.config.database_path()).unwrap()
        }

        fn indexed_path(&self, name: &str) -> PathBuf {
            self.temp.path().join("indexed").join(name)
        }

        fn outside_path(&self, name: &str) -> PathBuf {
            self.temp.path().join("outside").join(name)
        }

        fn insert_entry(&self, path: &Path, size: u64, mft_reference: Option<u64>) {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let full_path = path.to_string_lossy().into_owned();
            let mut entry = FileEntry::new(self.volume_id, name, full_path, false);
            entry.size = size;
            entry.mft_reference = mft_reference;
            self.database().insert_file(&entry).unwrap();
        }

        fn updater(&self) -> IndexUpdater {
            IndexUpdater::open_with_config(&self.config).unwrap().unwrap()
        }
    }

    #[test]
    fn first_drain_of_already_observed_single_rename_preserves_destination_and_revision() {
        let index = ReplayIndex::new();
        let old_path = index.indexed_path("a.txt");
        let new_path = index.indexed_path("b.txt");

        enqueue(&index.database(), &[PathChange::moved_file(&old_path, &new_path)], true).unwrap();
        // Daemon already observed A -> B before the queue drained.
        index.insert_entry(&new_path, 42, Some(100));
        let revision_before = index.database().index_revision().unwrap();

        let drain = drain_pending(&index.updater());

        assert_eq!(drain.report.errors, Vec::<String>::new());
        assert_eq!(drain.report.not_indexed, 1);
        assert_eq!(pending_count(&index.database()).unwrap(), 0);
        let row = index
            .database()
            .get_file_by_path(&new_path.to_string_lossy())
            .unwrap()
            .expect("already-observed destination row must survive");
        assert_eq!(row.size, 42);
        assert_eq!(row.mft_reference, Some(100));
        assert_eq!(index.database().index_revision().unwrap(), revision_before);
    }

    #[test]
    fn scope_boundary_simultaneous_moves_remove_outgoing_and_preserve_observed_incoming() {
        let index = ReplayIndex::new();
        let outgoing_src = index.indexed_path("out.txt");
        let outgoing_dst = index.outside_path("out.txt");
        let incoming_src = index.outside_path("in.txt");
        let incoming_dst = index.indexed_path("in.txt");

        index.insert_entry(&outgoing_src, 10, Some(1));
        // Incoming destination already observed by daemon.
        index.insert_entry(&incoming_dst, 20, Some(2));

        enqueue(
            &index.database(),
            &[
                PathChange::moved_file(&outgoing_src, &outgoing_dst),
                PathChange::moved_file(&incoming_src, &incoming_dst),
            ],
            true,
        )
        .unwrap();

        let drain = drain_pending(&index.updater());

        assert_eq!(drain.report.errors, Vec::<String>::new());
        assert_eq!(drain.report.removed, 1);
        assert_eq!(drain.report.not_indexed, 1);
        assert!(
            index
                .database()
                .get_file_by_path(&outgoing_src.to_string_lossy())
                .unwrap()
                .is_none()
        );
        let kept = index
            .database()
            .get_file_by_path(&incoming_dst.to_string_lossy())
            .unwrap()
            .expect("already-observed incoming destination must survive");
        assert_eq!(kept.size, 20);
    }

    #[test]
    fn partially_and_fully_observed_chains_preserve_exact_metadata() {
        // Partially observed A -> B -> C where B -> C was already observed (DB has A and C).
        let partial = ReplayIndex::new();
        let a = partial.indexed_path("a.txt");
        let b = partial.indexed_path("b.txt");
        let c = partial.indexed_path("c.txt");
        partial.insert_entry(&a, 11, Some(11));
        partial.insert_entry(&c, 22, Some(22));
        enqueue(
            &partial.database(),
            &[PathChange::moved_file(&a, &b), PathChange::moved_file(&b, &c)],
            true,
        )
        .unwrap();

        let drain = drain_pending(&partial.updater());
        assert_eq!(drain.report.errors, Vec::<String>::new());
        assert!(
            partial
                .database()
                .get_file_by_path(&a.to_string_lossy())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            partial
                .database()
                .get_file_by_path(&b.to_string_lossy())
                .unwrap()
                .unwrap()
                .size,
            11
        );
        assert_eq!(
            partial
                .database()
                .get_file_by_path(&c.to_string_lossy())
                .unwrap()
                .unwrap()
                .size,
            22
        );

        // Fully observed A -> B -> C (DB already has B=11 and C=22, A absent).
        let full = ReplayIndex::new();
        let a2 = full.indexed_path("a.txt");
        let b2 = full.indexed_path("b.txt");
        let c2 = full.indexed_path("c.txt");
        full.insert_entry(&b2, 11, Some(11));
        full.insert_entry(&c2, 22, Some(22));
        let rev_before = full.database().index_revision().unwrap();
        enqueue(
            &full.database(),
            &[PathChange::moved_file(&a2, &b2), PathChange::moved_file(&b2, &c2)],
            true,
        )
        .unwrap();

        let drain2 = drain_pending(&full.updater());
        assert_eq!(drain2.report.errors, Vec::<String>::new());
        assert_eq!(
            full.database()
                .get_file_by_path(&b2.to_string_lossy())
                .unwrap()
                .unwrap()
                .size,
            11
        );
        assert_eq!(
            full.database()
                .get_file_by_path(&c2.to_string_lossy())
                .unwrap()
                .unwrap()
                .size,
            22
        );
        assert_eq!(full.database().index_revision().unwrap(), rev_before);
    }

    #[test]
    fn already_observed_swap_preserves_metadata_via_mft_and_via_disk_metadata() {
        // 1. Portable MFT-reference check at database layer.
        let index = ReplayIndex::new();
        let first = index.indexed_path("first.txt");
        let second = index.indexed_path("second.txt");
        // Already swapped in DB: first holds mft 20 (size 200), second holds mft 10 (size 100).
        index.insert_entry(&first, 200, Some(20));
        index.insert_entry(&second, 100, Some(10));
        let rev_before = index.database().index_revision().unwrap();

        let counts = index
            .database()
            .reconcile_simultaneous_file_moves(&[
                SimultaneousFileMove {
                    old_path: first.to_string_lossy().into_owned(),
                    new_path: Some(second.to_string_lossy().into_owned()),
                    new_name: "second.txt".to_string(),
                    mft_reference: Some(10),
                },
                SimultaneousFileMove {
                    old_path: second.to_string_lossy().into_owned(),
                    new_path: Some(first.to_string_lossy().into_owned()),
                    new_name: "first.txt".to_string(),
                    mft_reference: Some(20),
                },
            ])
            .unwrap();
        assert_eq!(counts.moved, 0);
        assert_eq!(counts.not_indexed, 2);
        assert_eq!(index.database().index_revision().unwrap(), rev_before);
        assert_eq!(
            index
                .database()
                .get_file_by_path(&first.to_string_lossy())
                .unwrap()
                .unwrap()
                .size,
            200
        );
        assert_eq!(
            index
                .database()
                .get_file_by_path(&second.to_string_lossy())
                .unwrap()
                .unwrap()
                .size,
            100
        );

        // 2. Non-NTFS disk-metadata check through queue drain (mft_reference = None).
        let disk_index = ReplayIndex::new();
        let a = disk_index.indexed_path("a.txt");
        let b = disk_index.indexed_path("b.txt");
        fs::write(&a, b"longer swapped file").unwrap();
        fs::write(&b, b"short").unwrap();
        disk_index.insert_entry(&a, 19, None);
        disk_index.insert_entry(&b, 5, None);
        enqueue(
            &disk_index.database(),
            &[PathChange::moved_file(&a, &b), PathChange::moved_file(&b, &a)],
            true,
        )
        .unwrap();

        let drain = drain_pending(&disk_index.updater());
        assert_eq!(drain.report.errors, Vec::<String>::new());
        assert_eq!(
            disk_index
                .database()
                .get_file_by_path(&a.to_string_lossy())
                .unwrap()
                .unwrap()
                .size,
            19
        );
        assert_eq!(
            disk_index
                .database()
                .get_file_by_path(&b.to_string_lossy())
                .unwrap()
                .unwrap()
                .size,
            5
        );
    }

    #[test]
    fn legacy_queued_batch_drains_in_order_before_newer_batch() {
        let index = ReplayIndex::new();
        let a = index.indexed_path("a.txt");
        let b = index.indexed_path("b.txt");
        let c = index.indexed_path("c.txt");
        index.insert_entry(&a, 77, None);

        // Enqueue an older simultaneous batch (A -> B), then a newer batch (B -> C).
        enqueue(&index.database(), &[PathChange::moved_file(&a, &b)], true).unwrap();
        enqueue(&index.database(), &[PathChange::moved_file(&b, &c)], false).unwrap();

        let drain = drain_pending(&index.updater());
        assert_eq!(drain.batches, 2);
        assert_eq!(drain.report.errors, Vec::<String>::new());
        assert!(
            index
                .database()
                .get_file_by_path(&a.to_string_lossy())
                .unwrap()
                .is_none()
        );
        assert!(
            index
                .database()
                .get_file_by_path(&b.to_string_lossy())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            index
                .database()
                .get_file_by_path(&c.to_string_lossy())
                .unwrap()
                .unwrap()
                .size,
            77
        );
    }

    #[test]
    fn ordinary_queued_rename_preserves_reused_source_while_still_applying_real_overwrites() {
        // Case 1: Watcher already observed A -> B (50 bytes) and a replacement file (9 bytes) took A.
        let reused = ReplayIndex::new();
        let a = reused.indexed_path("a.txt");
        let b = reused.indexed_path("b.txt");
        std::fs::create_dir_all(a.parent().unwrap()).unwrap();
        std::fs::write(&a, vec![b'r'; 9]).unwrap();
        std::fs::write(&b, vec![b'o'; 50]).unwrap();
        reused.insert_entry(&a, 9, None);
        reused.insert_entry(&b, 50, None);
        enqueue(&reused.database(), &[PathChange::moved_file(&a, &b)], false).unwrap();
        let rev_before = reused.database().index_revision().unwrap();

        let drain = drain_pending(&reused.updater());
        assert_eq!(drain.report.errors, Vec::<String>::new());
        assert_eq!(drain.report.not_indexed, 1);
        assert_eq!(reused.database().index_revision().unwrap(), rev_before);

        let db = reused.database();
        assert_eq!(db.get_file_by_path(&a.to_string_lossy()).unwrap().unwrap().size, 9);
        assert_eq!(db.get_file_by_path(&b.to_string_lossy()).unwrap().unwrap().size, 50);

        // MemoryIndex loaded from the database matches exact rows too.
        let memory = crate::MemoryIndex::load_from_database(&db).unwrap();
        assert_eq!(memory.get_file_by_path(&a.to_string_lossy()).unwrap().size, 9);
        assert_eq!(memory.get_file_by_path(&b.to_string_lossy()).unwrap().size, 50);

        // Case 2: Actual overwrite of an old destination (A moved to B on disk, A no longer exists).
        let overwrite = ReplayIndex::new();
        let src = overwrite.indexed_path("src.txt");
        let dst = overwrite.indexed_path("dst.txt");
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::write(&dst, vec![b'o'; 50]).unwrap();
        overwrite.insert_entry(&src, 50, None);
        overwrite.insert_entry(&dst, 20, None);
        enqueue(&overwrite.database(), &[PathChange::moved_file(&src, &dst)], false).unwrap();

        let overwrite_drain = drain_pending(&overwrite.updater());
        assert_eq!(overwrite_drain.report.errors, Vec::<String>::new());
        assert_eq!(overwrite_drain.report.moved, 1);
        assert!(
            overwrite
                .database()
                .get_file_by_path(&src.to_string_lossy())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            overwrite
                .database()
                .get_file_by_path(&dst.to_string_lossy())
                .unwrap()
                .unwrap()
                .size,
            50
        );
    }
}

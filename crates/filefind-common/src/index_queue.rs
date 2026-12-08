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
use rusqlite::{OptionalExtension, params};

use crate::config::UserConfig;
use crate::database::{Database, WriteScope};
use crate::index_updates::{IndexUpdateReport, IndexUpdater, absolute_path_string};

/// Stored kind of a batch whose changes apply one after another.
const SEQUENTIAL_BATCH: &str = "sequential";

/// Stored kind of a batch of file moves that happen at the same time, such as swaps and chains.
const SIMULTANEOUS_BATCH: &str = "simultaneous";

/// Stored kind of a moved or renamed entry.
const MOVED_CHANGE: &str = "moved";

/// Stored kind of a removed or trashed entry.
const REMOVED_CHANGE: &str = "removed";

/// What draining the queue did to the index.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DrainReport {
    /// Number of batches applied and removed from the queue.
    pub batches: usize,
    /// Combined counts and errors of the applied changes.
    pub report: IndexUpdateReport,
    /// The applied changes that moved or removed a directory, for callers that cache directory paths.
    pub directory_changes: Vec<PathChange>,
}

/// One batch read from the queue.
struct QueuedBatch {
    /// Identifier shared by the rows of the batch.
    batch_id: i64,
    /// Whether the batch applies as one simultaneous set of file moves.
    simultaneous: bool,
    /// The changes of the batch in the order they were recorded.
    changes: Vec<PathChange>,
}

/// One change in the column form the queue stores.
struct QueuedRow {
    /// "moved" or "removed".
    change_kind: &'static str,
    /// Absolute source path, or the removed path.
    from_path: String,
    /// Absolute destination path of a move.
    to_path: Option<String>,
    /// Whether the entry is a directory.
    is_directory: bool,
}

impl QueuedRow {
    /// Convert `change` to its stored form, resolving its paths to absolute UTF-8 strings.
    fn from_change(change: &PathChange) -> Result<Self> {
        Ok(match change {
            PathChange::Moved { from, to, is_directory } => Self {
                change_kind: MOVED_CHANGE,
                from_path: absolute_path_string(from)?,
                to_path: Some(absolute_path_string(to)?),
                is_directory: *is_directory,
            },
            PathChange::Removed { path, is_directory } => Self {
                change_kind: REMOVED_CHANGE,
                from_path: absolute_path_string(path)?,
                to_path: None,
                is_directory: *is_directory,
            },
        })
    }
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
    let mut rows = Vec::with_capacity(changes.len());
    for change in changes {
        match QueuedRow::from_change(change) {
            Ok(row) => rows.push(row),
            Err(error) => warnings.push(format!("{}: {error:#}", change.source().display())),
        }
    }
    if rows.is_empty() {
        return Ok(warnings);
    }

    let created_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX));
    let batch_kind = if simultaneous {
        SIMULTANEOUS_BATCH
    } else {
        SEQUENTIAL_BATCH
    };
    let transaction = WriteScope::begin_immediate(database.connection()).context("Failed to begin queuing changes")?;
    let batch_id: i64 = transaction.query_row(
        "SELECT COALESCE(MAX(batch_id), 0) + 1 FROM pending_path_changes",
        [],
        |row| row.get(0),
    )?;
    {
        let mut statement = transaction.prepare(
            "INSERT INTO pending_path_changes \
             (batch_id, batch_kind, change_kind, from_path, to_path, is_directory, created_time) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for row in &rows {
            statement.execute(params![
                batch_id,
                batch_kind,
                row.change_kind,
                row.from_path,
                row.to_path,
                row.is_directory,
                created_time,
            ])?;
        }
    }
    transaction.commit().context("Failed to commit the queued changes")?;
    Ok(warnings)
}

/// Return whether the queue holds any change.
///
/// # Errors
/// Returns an error if the queue cannot be read.
pub fn has_pending(database: &Database) -> Result<bool> {
    database
        .connection()
        .query_row("SELECT EXISTS(SELECT 1 FROM pending_path_changes)", [], |row| {
            row.get(0)
        })
        .context("Failed to check the pending index changes")
}

/// Return the number of queued changes.
///
/// # Errors
/// Returns an error if the queue cannot be read.
pub fn pending_count(database: &Database) -> Result<usize> {
    let count: i64 = database
        .connection()
        .query_row("SELECT COUNT(*) FROM pending_path_changes", [], |row| row.get(0))
        .context("Failed to count the pending index changes")?;
    Ok(usize::try_from(count).unwrap_or(0))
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

/// Queue `changes` for the index named by `config` and return the warnings to show.
fn enqueue_with_config(config: &UserConfig, changes: &[PathChange], simultaneous: bool) -> Vec<String> {
    if changes.is_empty() {
        return Vec::new();
    }
    let database_path = config.database_path();
    if !database_path.is_file() {
        return Vec::new();
    }
    let database = match Database::open(&database_path) {
        Ok(database) => database,
        Err(error) => return vec![format!("Failed to open the filefind index: {error:#}")],
    };
    match enqueue(&database, changes, simultaneous) {
        Ok(warnings) => warnings,
        Err(error) => vec![format!("{error:#}")],
    }
}

/// Apply and remove the oldest queued batch in one transaction, returning false when the queue is empty.
fn drain_next_batch(updater: &IndexUpdater, drain: &mut DrainReport) -> Result<bool> {
    let database = updater.database();
    let transaction =
        WriteScope::begin_immediate(database.connection()).context("Failed to begin applying queued changes")?;
    let Some(batch) = read_oldest_batch(database)? else {
        return Ok(false);
    };

    let report = if batch.simultaneous {
        updater.apply_simultaneous_file_moves(&batch.changes)
    } else {
        updater.apply(&batch.changes)
    };
    transaction.execute(
        "DELETE FROM pending_path_changes WHERE batch_id = ?1",
        params![batch.batch_id],
    )?;
    transaction
        .commit()
        .context("Failed to commit the applied queued changes")?;

    drain.batches += 1;
    drain.report.moved += report.moved;
    drain.report.removed += report.removed;
    drain.report.not_indexed += report.not_indexed;
    drain.report.errors.extend(report.errors);
    drain
        .directory_changes
        .extend(batch.changes.into_iter().filter(|change| {
            matches!(
                change,
                PathChange::Moved { is_directory: true, .. } | PathChange::Removed { is_directory: true, .. }
            )
        }));
    Ok(true)
}

/// Read every row of the oldest batch in the queue.
fn read_oldest_batch(database: &Database) -> Result<Option<QueuedBatch>> {
    let connection = database.connection();
    let Some((batch_id, batch_kind)) = connection
        .query_row(
            "SELECT batch_id, batch_kind FROM pending_path_changes ORDER BY id LIMIT 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .context("Failed to read the pending index changes")?
    else {
        return Ok(None);
    };

    let mut statement = connection.prepare(
        "SELECT change_kind, from_path, to_path, is_directory FROM pending_path_changes \
         WHERE batch_id = ?1 ORDER BY id",
    )?;
    let changes = statement
        .query_map(params![batch_id], |row| {
            let change_kind: String = row.get(0)?;
            let from_path: String = row.get(1)?;
            let to_path: Option<String> = row.get(2)?;
            let is_directory: bool = row.get(3)?;
            Ok(match (change_kind.as_str(), to_path) {
                (MOVED_CHANGE, Some(to_path)) => PathChange::Moved {
                    from: from_path.into(),
                    to: to_path.into(),
                    is_directory,
                },
                _ => PathChange::Removed {
                    path: from_path.into(),
                    is_directory,
                },
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("Failed to read the pending index changes")?;

    Ok(Some(QueuedBatch {
        batch_id,
        simultaneous: batch_kind == SIMULTANEOUS_BATCH,
        changes,
    }))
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
            config.daemon.database_path = Some(temp.path().join("filefind.db"));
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
        database
            .connection()
            .execute(
                "UPDATE files SET size = 1 WHERE full_path = ?1",
                params![index.path("a.txt").to_string_lossy()],
            )
            .unwrap();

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
    fn queuing_without_an_index_does_nothing_and_creates_no_database() {
        let temp = TempDir::new().unwrap();
        let mut config = UserConfig::default();
        let database_path = temp.path().join("filefind.db");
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

        let stored: String = database
            .connection()
            .query_row("SELECT from_path FROM pending_path_changes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            stored,
            std::env::current_dir().unwrap().join("relative.txt").to_string_lossy()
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

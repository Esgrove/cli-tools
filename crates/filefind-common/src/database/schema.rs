//! Versioned schema of the filefind index database.
//!
//! The schema is a `cli-tools-db` migration component,
//! so tools outside filefind that update the index can check the schema version they write to.
//! Version 1 is the schema filefind created before it was versioned,
//! so migrating an older database only records the version and keeps its entries.
//! Version 2 adds the `pending_path_changes` queue that tools fill and the daemon and CLI drain.

use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, Transaction};

/// Migration component name of the index schema in the `schema_migrations` table.
pub const INDEX_SCHEMA_COMPONENT: &str = "filefind_index";

/// Current version of the index schema.
pub const INDEX_SCHEMA_VERSION: i64 = 2;

/// How long a connection waits for another process to release the write lock before failing.
///
/// The daemon, the CLI, and tools that queue changes all write to the index, so writers wait their turn.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// Names and definitions of the indexes on `files` besides the unique `full_path` index.
///
/// A clean scan drops them while it rewrites the volumes and recreates them once afterwards,
/// which is several times faster than updating every index for each inserted row.
const SECONDARY_FILE_INDEXES: [SecondaryIndex; 6] = [
    SecondaryIndex {
        name: "idx_files_name",
        columns: "name COLLATE NOCASE",
    },
    SecondaryIndex {
        name: "idx_files_volume",
        columns: "volume_id",
    },
    SecondaryIndex {
        name: "idx_files_parent",
        columns: "parent_id",
    },
    SecondaryIndex {
        name: "idx_files_is_directory",
        columns: "is_directory",
    },
    SecondaryIndex {
        name: "idx_files_modified",
        columns: "modified_time",
    },
    SecondaryIndex {
        name: "idx_files_volume_mft",
        columns: "volume_id, mft_reference",
    },
];

/// One secondary index on the `files` table.
struct SecondaryIndex {
    /// Index name in the schema.
    name: &'static str,
    /// Indexed columns as written inside `ON files(...)`.
    columns: &'static str,
}

/// Apply the connection settings and migrate the index schema to the current version.
///
/// # Errors
/// Returns an error if a pragma or a schema migration fails.
pub(super) fn initialize_schema(connection: &mut Connection) -> Result<()> {
    connection
        .busy_timeout(BUSY_TIMEOUT)
        .context("Failed to set the index database busy timeout")?;
    // Journal mode cannot change inside a transaction, so the pragmas run before the migration.
    // The 512 MB page cache fills only as pages are read, so a large limit costs nothing on small reads.
    // A scan writes hundreds of thousands of rows into seven indexes,
    // and a cache that holds those indexes writes them several times faster than one that keeps evicting them.
    connection
        .execute_batch(
            r"
            PRAGMA foreign_keys = ON;
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA cache_size = -524288;
            PRAGMA temp_store = MEMORY;
            ",
        )
        .context("Failed to configure the index database connection")?;

    cli_tools_db::sqlite::migrate_component(
        connection,
        INDEX_SCHEMA_COMPONENT,
        INDEX_SCHEMA_VERSION,
        |transaction, from_version| {
            if from_version < 1 {
                create_version_1(transaction)?;
            }
            if from_version < 2 {
                create_version_2(transaction)?;
            }
            Ok(())
        },
    )?;

    // A scan that stopped while its secondary indexes were dropped leaves them missing, so every open restores them.
    create_secondary_file_indexes(connection)
}

/// Create every secondary index on `files` that does not exist.
///
/// # Errors
/// Returns an error if an index cannot be created.
pub(super) fn create_secondary_file_indexes(connection: &Connection) -> Result<()> {
    for index in &SECONDARY_FILE_INDEXES {
        connection
            .execute_batch(&format!(
                "CREATE INDEX IF NOT EXISTS {} ON files({});",
                index.name, index.columns
            ))
            .with_context(|| format!("Failed to create the index {}", index.name))?;
    }
    Ok(())
}

/// Drop every secondary index on `files`, keeping the unique `full_path` index that upserts rely on.
///
/// # Errors
/// Returns an error if an index cannot be dropped.
pub(super) fn drop_secondary_file_indexes(connection: &Connection) -> Result<()> {
    for index in &SECONDARY_FILE_INDEXES {
        connection
            .execute_batch(&format!("DROP INDEX IF EXISTS {};", index.name))
            .with_context(|| format!("Failed to drop the index {}", index.name))?;
    }
    Ok(())
}

/// Names of the secondary indexes on `files` that do not exist.
///
/// # Errors
/// Returns an error if the schema cannot be read.
pub(super) fn missing_secondary_file_indexes(connection: &Connection) -> Result<Vec<&'static str>> {
    let mut statement = connection.prepare("SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1")?;
    let mut missing = Vec::new();
    for index in &SECONDARY_FILE_INDEXES {
        if !statement.exists([index.name])? {
            missing.push(index.name);
        }
    }
    Ok(missing)
}

/// Create the volumes and files tables with their indexes.
///
/// Every statement uses `IF NOT EXISTS`, so an unversioned database from before the migrations keeps its data.
fn create_version_1(transaction: &Transaction<'_>) -> Result<()> {
    transaction
        .execute_batch(
            r"
            -- Indexed volumes/drives
            CREATE TABLE IF NOT EXISTS volumes (
                id INTEGER PRIMARY KEY,
                serial_number TEXT NOT NULL UNIQUE,
                label TEXT,
                mount_point TEXT NOT NULL,
                volume_type TEXT NOT NULL,
                last_scan_time INTEGER,
                last_usn INTEGER,
                is_online INTEGER NOT NULL DEFAULT 1
            );

            -- Indexed files and directories
            CREATE TABLE IF NOT EXISTS files (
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

            -- Indexes for fast searching
            CREATE UNIQUE INDEX IF NOT EXISTS idx_files_path ON files(full_path);
            ",
        )
        .context("Failed to create the index schema")?;
    create_secondary_file_indexes(transaction)
}

/// Create the queue of path changes that tools record for the daemon and the CLI to apply.
///
/// Rows of one batch share a `batch_id` and apply in `id` order.
/// A batch of kind "simultaneous" applies as one unit, so swaps and chains of file moves stay correct.
fn create_version_2(transaction: &Transaction<'_>) -> Result<()> {
    transaction
        .execute_batch(
            r"
            CREATE TABLE IF NOT EXISTS pending_path_changes (
                id INTEGER PRIMARY KEY,
                batch_id INTEGER NOT NULL,
                batch_kind TEXT NOT NULL,
                change_kind TEXT NOT NULL,
                from_path TEXT NOT NULL,
                to_path TEXT,
                is_directory INTEGER NOT NULL,
                created_time INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_pending_path_changes_batch ON pending_path_changes(batch_id);
            ",
        )
        .context("Failed to create the pending path change queue")
}

#[cfg(test)]
mod test_connection_settings {
    use crate::Database;

    #[test]
    fn index_connection_uses_a_large_page_cache_and_memory_temp_store() {
        let database = Database::open_in_memory().unwrap();
        let connection = database.connection();

        let cache_size: i64 = connection.query_row("PRAGMA cache_size", [], |row| row.get(0)).unwrap();
        let temp_store: i64 = connection.query_row("PRAGMA temp_store", [], |row| row.get(0)).unwrap();

        assert_eq!(cache_size, -524_288);
        assert_eq!(temp_store, 2, "2 means MEMORY");
    }
}

#[cfg(test)]
mod test_secondary_file_indexes {
    use tempfile::tempdir;

    use crate::Database;

    #[test]
    fn new_database_has_every_secondary_index() {
        let database = Database::open_in_memory().unwrap();

        assert_eq!(database.missing_secondary_file_indexes().unwrap(), Vec::<&str>::new());
    }

    #[test]
    fn dropped_indexes_are_missing_until_created_again() {
        let database = Database::open_in_memory().unwrap();

        database.drop_secondary_file_indexes().unwrap();
        assert_eq!(database.missing_secondary_file_indexes().unwrap().len(), 6);

        database.create_secondary_file_indexes().unwrap();
        assert_eq!(database.missing_secondary_file_indexes().unwrap(), Vec::<&str>::new());
    }

    #[test]
    fn reopening_restores_indexes_a_stopped_scan_left_dropped() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("filefind.db");
        Database::open(&path).unwrap().drop_secondary_file_indexes().unwrap();

        let reopened = Database::open(&path).unwrap();

        assert_eq!(reopened.missing_secondary_file_indexes().unwrap(), Vec::<&str>::new());
    }

    #[test]
    fn dropping_keeps_the_unique_path_index() {
        let database = Database::open_in_memory().unwrap();

        database.drop_secondary_file_indexes().unwrap();

        let exists: bool = database
            .connection()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_files_path')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(exists);
    }
}

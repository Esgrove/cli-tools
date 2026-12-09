//! Read-only helpers for one-time data import from legacy `SQLite` `.db` files.
//!
//! Compiled only when the default `legacy-sqlite-import` feature is enabled.
//! Legacy `.db` files are opened strictly read-only and are never modified or deleted.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
pub use rusqlite;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::store;

/// Busy timeout applied when reading from a legacy `SQLite` database.
const LEGACY_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Open a legacy `SQLite` database file in read-only mode, returning `Ok(None)` if it does not exist.
///
/// # Errors
/// Returns an error if an existing legacy file cannot be opened or configured read-only.
pub fn open_legacy_read_only(path: &Path) -> Result<Option<Connection>> {
    if !path.is_file() {
        return Ok(None);
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = Connection::open_with_flags(path, flags)
        .with_context(|| format!("Failed to open legacy SQLite database read-only: {}", path.display()))?;
    connection
        .busy_timeout(LEGACY_BUSY_TIMEOUT)
        .context("Failed to set legacy SQLite busy timeout")?;
    connection
        .execute_batch("PRAGMA query_only = ON;")
        .context("Failed to configure legacy SQLite connection read-only")?;
    Ok(Some(connection))
}

/// Return whether `table_name` exists in the main schema of `connection`.
///
/// # Errors
/// Returns an error if querying `sqlite_master` fails.
pub fn table_exists(connection: &Connection, table_name: &str) -> Result<bool> {
    let found = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
            params![table_name],
            |_| Ok(true),
        )
        .optional()
        .with_context(|| format!("Failed to check whether legacy table {table_name} exists"))?;
    Ok(found.unwrap_or(false))
}

/// Return whether `column_name` exists on `table_name` in `connection`.
///
/// # Errors
/// Returns an error if `PRAGMA table_info` fails.
pub fn column_exists(connection: &Connection, table_name: &str, column_name: &str) -> Result<bool> {
    let mut statement = connection
        .prepare(&format!("PRAGMA table_info({table_name})"))
        .with_context(|| format!("Failed to inspect columns of legacy table {table_name}"))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == column_name {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Return the recorded schema version for `component` inside a legacy `SQLite` database, or `0` if absent.
///
/// # Errors
/// Returns an error if inspecting `schema_migrations` fails.
pub fn legacy_component_version(connection: &Connection, component: &str) -> Result<i64> {
    if !table_exists(connection, "schema_migrations")? {
        return Ok(0);
    }
    let version = connection
        .query_row(
            "SELECT version FROM schema_migrations WHERE component = ?1",
            params![component],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .with_context(|| format!("Failed to query legacy schema_migrations for {component}"))?;
    Ok(version.unwrap_or(0))
}

/// Select the authoritative legacy `SQLite` source files for `component` from priority-ordered `candidates`.
///
/// If a higher-priority candidate (such as unified `cli-tools.db`) recorded `component` in `schema_migrations`,
/// that database is authoritative even when its tables are empty,
/// and lower-priority standalone `.db` files are not imported.
/// When no candidate records `component` in `schema_migrations`,
/// candidates containing any table in `table_names` are returned in priority order
/// so pre-unified standalone databases and unmarked test fixtures continue to import cleanly.
///
/// # Errors
/// Returns an error if an existing candidate cannot be opened or inspected as a `SQLite` database.
pub fn select_authoritative_legacy_sources(
    candidates: &[PathBuf],
    component: &str,
    table_names: &[&str],
) -> Result<Vec<PathBuf>> {
    let mut unmarked_matches = Vec::new();
    for candidate in candidates {
        let Some(connection) = open_legacy_read_only(candidate)? else {
            continue;
        };
        if legacy_component_version(&connection, component)? > 0 {
            return Ok(vec![candidate.clone()]);
        }
        let mut has_any_table = false;
        for &table_name in table_names {
            if table_exists(&connection, table_name)? {
                has_any_table = true;
                break;
            }
        }
        if has_any_table {
            unmarked_matches.push(candidate.clone());
        }
    }
    Ok(unmarked_matches)
}

/// Return existing sibling legacy `SQLite` database files to import from, in priority order.
///
/// Checks `cli-tools.db` first, followed by each filename in `extra_filenames`.
#[must_use]
pub fn legacy_candidates(db_path: &Path, extra_filenames: &[&str]) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(unified) = store::legacy_database_path(db_path, store::LEGACY_DATABASE_FILENAME) {
        candidates.push(unified);
    }
    for filename in extra_filenames {
        if let Some(candidate) = store::legacy_database_path(db_path, filename)
            && !candidates.contains(&candidate)
        {
            candidates.push(candidate);
        }
    }
    candidates
}

#[cfg(test)]
mod test_legacy_sqlite {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn opens_existing_legacy_database_read_only_and_inspects_schema() {
        let dir = TempDir::new().unwrap();
        let legacy_path = dir.path().join("cli-tools.db");
        assert!(open_legacy_read_only(&legacy_path).unwrap().is_none());

        let connection = Connection::open(&legacy_path).unwrap();
        connection
            .execute_batch("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);")
            .unwrap();
        drop(connection);

        let read_only = open_legacy_read_only(&legacy_path)
            .unwrap()
            .expect("legacy database should open");
        assert!(table_exists(&read_only, "items").unwrap());
        assert!(!table_exists(&read_only, "missing").unwrap());
        assert!(column_exists(&read_only, "items", "name").unwrap());
        assert!(!column_exists(&read_only, "items", "extra").unwrap());
        assert!(read_only.execute("CREATE TABLE nope (id INTEGER)", []).is_err());
    }

    #[test]
    fn legacy_candidates_orders_unified_before_tool_specific_and_deduplicates() {
        let dir = TempDir::new().unwrap();
        let redb_path = dir.path().join("cli-tools.redb");
        let unified = dir.path().join("cli-tools.db");
        let tool_legacy = dir.path().join("vconvert.db");
        std::fs::write(&unified, b"db1").unwrap();
        std::fs::write(&tool_legacy, b"db2").unwrap();

        let candidates = legacy_candidates(&redb_path, &["vconvert.db", "cli-tools.db", "missing.db"]);
        assert_eq!(candidates, vec![unified, tool_legacy]);
    }

    #[test]
    fn initialized_unified_component_is_authoritative_even_when_empty() {
        let dir = TempDir::new().unwrap();
        let unified = dir.path().join("cli-tools.db");
        let standalone = dir.path().join("dirmove.db");

        let unified_conn = Connection::open(&unified).unwrap();
        unified_conn
            .execute_batch(
                r"
                CREATE TABLE schema_migrations (component TEXT PRIMARY KEY, version INTEGER NOT NULL);
                INSERT INTO schema_migrations (component, version) VALUES ('dirmove_names', 1);
                CREATE TABLE directory_names (id INTEGER PRIMARY KEY, normalized_name TEXT, display_name TEXT);
                ",
            )
            .unwrap();
        drop(unified_conn);

        let standalone_conn = Connection::open(&standalone).unwrap();
        standalone_conn
            .execute_batch(
                r"
                CREATE TABLE directory_names (id INTEGER PRIMARY KEY, normalized_name TEXT, display_name TEXT);
                INSERT INTO directory_names (normalized_name, display_name) VALUES ('old', 'Old');
                ",
            )
            .unwrap();
        drop(standalone_conn);

        let selected =
            select_authoritative_legacy_sources(&[unified.clone(), standalone], "dirmove_names", &["directory_names"])
                .unwrap();
        assert_eq!(selected, vec![unified]);
    }

    #[test]
    fn partial_unified_migration_falls_back_to_standalone_for_unmigrated_components() {
        let dir = TempDir::new().unwrap();
        let unified = dir.path().join("cli-tools.db");
        let standalone = dir.path().join("vconvert.db");

        let unified_conn = Connection::open(&unified).unwrap();
        unified_conn
            .execute_batch(
                r"
                CREATE TABLE schema_migrations (component TEXT PRIMARY KEY, version INTEGER NOT NULL);
                INSERT INTO schema_migrations (component, version) VALUES ('visaparse', 1);
                CREATE TABLE visa_statements (id INTEGER PRIMARY KEY);
                ",
            )
            .unwrap();
        drop(unified_conn);

        let standalone_conn = Connection::open(&standalone).unwrap();
        standalone_conn
            .execute_batch("CREATE TABLE pending_files (id INTEGER PRIMARY KEY);")
            .unwrap();
        drop(standalone_conn);

        let selected_pending = select_authoritative_legacy_sources(
            &[unified.clone(), standalone.clone()],
            "vconvert_pending",
            &["pending_files"],
        )
        .unwrap();
        assert_eq!(selected_pending, vec![standalone]);

        let selected_visa = select_authoritative_legacy_sources(
            std::slice::from_ref(&unified),
            "visaparse",
            &["visa_statements", "visa_items"],
        )
        .unwrap();
        assert_eq!(selected_visa, vec![unified]);
    }

    #[test]
    fn unmarked_fixtures_retain_union_compatibility() {
        let dir = TempDir::new().unwrap();
        let unified = dir.path().join("cli-tools.db");
        let standalone = dir.path().join("vconvert.db");

        let unified_conn = Connection::open(&unified).unwrap();
        unified_conn
            .execute_batch("CREATE TABLE scanned_files (id INTEGER PRIMARY KEY);")
            .unwrap();
        drop(unified_conn);

        let standalone_conn = Connection::open(&standalone).unwrap();
        standalone_conn
            .execute_batch("CREATE TABLE file_hashes (id INTEGER PRIMARY KEY);")
            .unwrap();
        drop(standalone_conn);

        let selected = select_authoritative_legacy_sources(
            &[unified.clone(), standalone.clone()],
            "media_cache",
            &["scanned_files", "file_hashes"],
        )
        .unwrap();
        assert_eq!(selected, vec![unified, standalone]);
    }
}

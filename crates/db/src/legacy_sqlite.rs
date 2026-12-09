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
}

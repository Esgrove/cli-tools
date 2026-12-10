//! `redb` database operations for `dirmove` stored in the unified `cli-tools.redb`.
//!
//! Stores directory names that have been used or seen in `directory_names`,
//! importing existing rows from a legacy `cli-tools.db` or `dirmove.db` file on first migration.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cli_tools_db::{legacy_sqlite, store};
use redb::{
    Database as RedbDatabase, ReadOnlyDatabase, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition,
};

use cli_tools_dirmove::utils;

/// Schema migration component name for `dirmove`.
const COMPONENT_NAME: &str = "dirmove_names";
/// Current schema version for `directory_names`.
const SCHEMA_VERSION: u64 = 1;
/// Legacy database filename imported on first migration into `cli-tools.redb`.
const LEGACY_DIRMOVE_DB: &str = "dirmove.db";

/// Directory names table mapping `normalized_name -> display_name`.
const DIRECTORY_NAMES_TABLE: TableDefinition<&str, &str> = TableDefinition::new("directory_names");

/// Database wrapper for directory name operations.
pub struct Database {
    backend: DatabaseBackend,
}

/// A directory name entry from the database.
#[derive(Debug, Clone)]
pub struct DirectoryEntry {
    /// Normalized name for lookups (lowercase, no spaces).
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only the tests check the stored normalized form")
    )]
    pub normalized_name: String,
    /// Display name with original casing and spacing.
    pub display_name: String,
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

    /// Open or create the database at a specific path, importing from legacy `SQLite` files if applicable.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or initialized.
    pub fn open_at(path: &Path) -> Result<Self> {
        let resolved = store::resolve_unified_database_paths(path, &[LEGACY_DIRMOVE_DB])?;
        if !resolved.legacy_sources.is_empty() {
            cli_tools_db::locks::ensure_no_active_legacy_workers(&resolved.legacy_sources)?;
        }
        let database = store::open_at(&resolved.destination)?;
        ensure_schema(&database, &resolved.legacy_sources)?;
        Ok(Self {
            backend: DatabaseBackend::ReadWrite(database),
        })
    }

    /// Open an in-memory database for testing.
    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let database = store::open_in_memory()?;
        ensure_schema(&database, &[])?;
        Ok(Self {
            backend: DatabaseBackend::ReadWrite(database),
        })
    }

    /// Open the database at the default path read-only if it already exists, without creating or mutating anything.
    ///
    /// # Errors
    /// Returns an error if an existing database cannot be opened.
    pub fn open_existing() -> Result<Option<Self>> {
        let path = store::database_path()?;
        Self::open_read_only(&path)
    }

    /// Open an existing database in read-only mode without creating files or running migrations.
    fn open_read_only(path: &Path) -> Result<Option<Self>> {
        let resolved = store::resolve_unified_database_paths(path, &[LEGACY_DIRMOVE_DB])?;
        let Some(database) = store::open_read_only_at(&resolved.destination)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            backend: DatabaseBackend::ReadOnly(database),
        }))
    }

    /// Add or update a directory name in the database.
    ///
    /// # Errors
    /// Returns an error if the database is read-only or the write transaction fails.
    pub fn upsert(&self, display_name: &str) -> Result<()> {
        let normalized_name = utils::normalize_name(display_name);
        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin directory name write transaction")?;
        {
            let mut table = write_txn
                .open_table(DIRECTORY_NAMES_TABLE)
                .context("Failed to open directory_names table")?;
            table
                .insert(normalized_name.as_str(), display_name)
                .context("Failed to upsert directory name")?;
        }
        write_txn.commit().context("Failed to commit directory name upsert")?;
        Ok(())
    }

    /// Upsert multiple directory names in a single write transaction, keeping display casing current.
    ///
    /// # Errors
    /// Returns an error if the transaction cannot be started or committed.
    pub fn batch_upsert(&self, display_names: &[String]) -> Result<usize> {
        if display_names.is_empty() {
            return Ok(0);
        }
        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin directory name batch write transaction")?;
        let mut count = 0;
        {
            let mut table = write_txn
                .open_table(DIRECTORY_NAMES_TABLE)
                .context("Failed to open directory_names table")?;
            for display_name in display_names {
                let normalized_name = utils::normalize_name(display_name);
                table
                    .insert(normalized_name.as_str(), display_name.as_str())
                    .context("Failed to upsert directory name")?;
                count += 1;
            }
        }
        write_txn
            .commit()
            .context("Failed to commit directory name batch upsert")?;
        Ok(count)
    }

    /// Add a directory name only if it does not already exist.
    #[cfg(test)]
    pub fn insert_if_new(&self, display_name: &str) -> Result<bool> {
        let normalized_name = utils::normalize_name(display_name);
        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin directory name insert transaction")?;
        let inserted = {
            let mut table = write_txn
                .open_table(DIRECTORY_NAMES_TABLE)
                .context("Failed to open directory_names table")?;
            if table
                .get(normalized_name.as_str())
                .context("Failed to check existing directory name")?
                .is_some()
            {
                false
            } else {
                table
                    .insert(normalized_name.as_str(), display_name)
                    .context("Failed to insert directory name")?;
                true
            }
        };
        write_txn.commit().context("Failed to commit directory name insert")?;
        Ok(inserted)
    }

    /// Remove a directory name by exact or normalized name.
    ///
    /// # Errors
    /// Returns an error if the delete transaction fails.
    pub fn remove(&self, name: &str) -> Result<bool> {
        let normalized_name = utils::normalize_name(name);
        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin directory name delete transaction")?;
        let removed = {
            let mut table = write_txn
                .open_table(DIRECTORY_NAMES_TABLE)
                .context("Failed to open directory_names table")?;
            let mut any_removed = table
                .remove(normalized_name.as_str())
                .context("Failed to remove normalized directory name")?
                .is_some();

            let exact_keys: Vec<String> = {
                let mut keys = Vec::new();
                for entry in table.iter().context("Failed to iterate directory_names")? {
                    let (key, value) = entry.context("Failed to read directory_names entry")?;
                    if value.value() == name {
                        keys.push(key.value().to_owned());
                    }
                }
                keys
            };
            for key in exact_keys {
                if table
                    .remove(key.as_str())
                    .context("Failed to remove exact directory name")?
                    .is_some()
                {
                    any_removed = true;
                }
            }
            any_removed
        };
        write_txn.commit().context("Failed to commit directory name delete")?;
        Ok(removed)
    }

    /// Clear all stored directory names.
    ///
    /// # Errors
    /// Returns an error if the delete transaction fails.
    pub fn clear(&self) -> Result<usize> {
        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin directory name clear transaction")?;
        let removed = {
            let mut table = write_txn
                .open_table(DIRECTORY_NAMES_TABLE)
                .context("Failed to open directory_names table")?;
            let keys: Vec<String> = table
                .iter()
                .context("Failed to iterate directory_names")?
                .map(|entry| entry.map(|(key, _)| key.value().to_owned()))
                .collect::<std::result::Result<Vec<_>, _>>()
                .context("Failed to collect directory_names keys")?;
            let count = keys.len();
            for key in keys {
                table
                    .remove(key.as_str())
                    .context("Failed to remove directory_names key")?;
            }
            count
        };
        write_txn.commit().context("Failed to commit directory name clear")?;
        Ok(removed)
    }

    /// Get all directory entries sorted by display name.
    ///
    /// # Errors
    /// Returns an error if the read transaction or table iteration fails.
    pub fn get_all_entries(&self) -> Result<Vec<DirectoryEntry>> {
        let read_txn = self.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, DIRECTORY_NAMES_TABLE)? else {
            return Ok(Vec::new());
        };

        let mut entries = Vec::new();
        for entry in table.iter().context("Failed to iterate directory_names")? {
            let (normalized, display) = entry.context("Failed to read directory_names entry")?;
            entries.push(DirectoryEntry {
                normalized_name: normalized.value().to_owned(),
                display_name: display.value().to_owned(),
            });
        }
        entries.sort_by(|left, right| left.display_name.cmp(&right.display_name));
        Ok(entries)
    }

    /// Get the stored display name for a directory name when its normalized form matches exactly.
    pub fn exact_match_display_name(&self, directory_name: &str) -> Option<String> {
        let read_txn = self.begin_read().ok()?;
        let table = store::open_table_if_exists(&read_txn, DIRECTORY_NAMES_TABLE).ok()??;
        let normalized = utils::normalize_name(directory_name);
        table
            .get(normalized.as_str())
            .ok()?
            .map(|guard| guard.value().to_owned())
    }

    /// Print where the database is and every stored name to standard error.
    pub fn print_debug_info(&self) {
        eprintln!("Database: {}", database_path().display());
        match self.get_all_entries() {
            Ok(entries) if entries.is_empty() => eprintln!("Database: empty"),
            Ok(entries) => {
                eprintln!("Database entries ({}):", entries.len());
                for entry in entries {
                    eprintln!("  {entry}");
                }
            }
            Err(error) => eprintln!("Failed to get database entries: {error}"),
        }
    }

    /// Get the count of directory names in the database.
    #[cfg(test)]
    pub fn count(&self) -> Result<u64> {
        let read_txn = self.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, DIRECTORY_NAMES_TABLE)? else {
            return Ok(0);
        };
        Ok(table.iter().context("Failed to iterate directory_names")?.count() as u64)
    }

    /// Inspect whether legacy `dirmove` `SQLite` directory names are waiting to migrate into
    /// the default unified `cli-tools.redb` database without creating or mutating any files.
    ///
    /// # Errors
    /// Returns an error if database paths cannot be resolved or inspected.
    pub fn pending_migration() -> Result<Option<store::PendingMigrationInfo>> {
        let path = store::database_path()?;
        Self::pending_migration_at(&path)
    }

    /// Inspect whether legacy `dirmove` `SQLite` directory names are waiting to migrate at `path`
    /// without creating or mutating any files.
    ///
    /// # Errors
    /// Returns an error if database paths cannot be resolved or inspected.
    pub fn pending_migration_at(path: &Path) -> Result<Option<store::PendingMigrationInfo>> {
        store::pending_unified_component_migration(path, &[LEGACY_DIRMOVE_DB], COMPONENT_NAME, &["directory_names"])
    }

    /// Begin a read transaction against the underlying database.
    fn begin_read(&self) -> Result<ReadTransaction> {
        match &self.backend {
            DatabaseBackend::ReadWrite(database) => database.begin_read(),
            DatabaseBackend::ReadOnly(database) => database.begin_read(),
        }
        .context("Failed to begin read transaction on directory_names database")
    }

    /// Return a writable database reference or an error if opened read-only.
    fn require_writable(&self) -> Result<&RedbDatabase> {
        match &self.backend {
            DatabaseBackend::ReadWrite(database) => Ok(database),
            DatabaseBackend::ReadOnly(_) => anyhow::bail!("Directory database was opened read-only"),
        }
    }
}

impl std::fmt::Display for DirectoryEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.display_name)
    }
}

/// Print the number of directory names in the default database and every stored name.
///
/// A missing database is reported and not created.
/// Unmigrated legacy `SQLite` state is reported without mutating any files.
///
/// # Errors
/// Returns an error if legacy migration is pending, the database cannot be opened,
/// or its entries cannot be read.
pub fn print_entries() -> Result<()> {
    if let Some(pending) = Database::pending_migration()? {
        anyhow::bail!("{}", pending.format_message("dirmove", "dirmove database migrate"));
    }
    let Some(database) = Database::open_existing()? else {
        println!("No database at {}", database_path().display());
        return Ok(());
    };
    let entries = database.get_all_entries()?;
    println!("Database entries: {}", entries.len());
    for entry in entries {
        println!("  {}", entry.display_name);
    }
    Ok(())
}

/// Explicitly migrate legacy `dirmove` `SQLite` directory names into `cli-tools.redb`.
///
/// # Errors
/// Returns an error if legacy workers are active or if the database cannot be migrated.
pub fn migrate_entries() -> Result<()> {
    let database = Database::open_default()?;
    let entries = database.get_all_entries()?;
    println!(
        "Database ready at {}: {} directory name(s)",
        database_path().display(),
        entries.len()
    );
    Ok(())
}

/// Add a directory name to the default database.
///
/// # Errors
/// Returns an error if the database cannot be opened or updated.
pub fn add_entry(name: &str) -> Result<()> {
    let database = Database::open_default()?;
    database.upsert(name)?;
    println!("Saved '{name}' to database");
    Ok(())
}

/// Remove a directory name from the default database.
///
/// # Errors
/// Returns an error if the database cannot be opened or updated.
pub fn remove_entry(name: &str) -> Result<()> {
    let database = Database::open_default()?;
    if database.remove(name)? {
        println!("Removed '{name}' from database");
    } else {
        println!("No matching entry found for '{name}'");
    }
    Ok(())
}

/// Clear all directory names from the default database.
///
/// # Errors
/// Returns an error if the database cannot be opened or cleared.
pub fn clear_entries() -> Result<()> {
    let database = Database::open_default()?;
    let removed = database.clear()?;
    println!("Cleared {removed} entries from database");
    Ok(())
}

/// Ensure the `directory_names` table exists and import legacy `SQLite` rows once.
fn ensure_schema(database: &RedbDatabase, legacy_paths: &[PathBuf]) -> Result<()> {
    store::migrate_component(
        database,
        COMPONENT_NAME,
        SCHEMA_VERSION,
        |write_txn, current_version| {
            if current_version < 1 {
                cli_tools_db::locks::ensure_no_active_legacy_workers(legacy_paths)?;
                let mut table = write_txn
                    .open_table(DIRECTORY_NAMES_TABLE)
                    .context("Failed to create directory_names table")?;

                let authoritative = legacy_sqlite::select_authoritative_legacy_sources(
                    legacy_paths,
                    COMPONENT_NAME,
                    &["directory_names"],
                )?;
                for legacy_path in &authoritative {
                    import_legacy_sqlite_file(legacy_path, &mut table)?;
                }
            }
            Ok(())
        },
    )
}

/// Import `directory_names` rows from a legacy `SQLite` database file into `redb`.
fn import_legacy_sqlite_file(legacy_path: &Path, table: &mut redb::Table<'_, &str, &str>) -> Result<()> {
    let Some(connection) = legacy_sqlite::open_legacy_read_only(legacy_path)? else {
        return Ok(());
    };
    if !legacy_sqlite::table_exists(&connection, "directory_names")? {
        return Ok(());
    }

    let mut statement = connection
        .prepare("SELECT normalized_name, display_name FROM directory_names")
        .with_context(|| {
            format!(
                "Failed to prepare legacy directory_names query on {}",
                legacy_path.display()
            )
        })?;
    let rows = statement
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
        .with_context(|| format!("Failed to read legacy directory_names from {}", legacy_path.display()))?;

    for row in rows {
        let (normalized_name, display_name) = row.context("Failed to decode legacy directory_names row")?;
        if table
            .get(normalized_name.as_str())
            .context("Failed to check existing directory name during legacy import")?
            .is_none()
        {
            table
                .insert(normalized_name.as_str(), display_name.as_str())
                .context("Failed to insert legacy directory name")?;
        }
    }

    Ok(())
}

/// Resolve the unified `redb` database destination path for display.
fn database_path() -> PathBuf {
    store::database_path()
        .and_then(|path| {
            store::resolve_unified_database_paths(&path, &[LEGACY_DIRMOVE_DB]).map(|resolved| resolved.destination)
        })
        .unwrap_or_else(|_| PathBuf::from(store::DATABASE_FILENAME))
}

#[cfg(test)]
mod test_database {
    use cli_tools_db::legacy_sqlite::rusqlite::Connection;

    use super::*;

    #[test]
    fn open_in_memory() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.count().unwrap(), 0);
    }

    #[test]
    fn upsert_and_batch_upsert_update_display_casing() {
        let db = Database::open_in_memory().unwrap();

        db.upsert("my show").unwrap();
        db.batch_upsert(&["My Show".to_string(), "Another Show".to_string()])
            .unwrap();

        assert_eq!(db.count().unwrap(), 2);
        assert_eq!(db.exact_match_display_name("myshow"), Some("My Show".to_string()));
    }

    #[test]
    fn remove_and_clear_manage_entries() {
        let db = Database::open_in_memory().unwrap();
        db.upsert("Alpha").unwrap();
        db.upsert("Beta").unwrap();

        assert!(db.remove("alpha").unwrap());
        assert!(!db.remove("missing").unwrap());
        assert_eq!(db.count().unwrap(), 1);

        assert_eq!(db.clear().unwrap(), 1);
        assert_eq!(db.count().unwrap(), 0);
    }

    #[test]
    fn insert_if_new_preserves_original() {
        let db = Database::open_in_memory().unwrap();

        assert!(db.insert_if_new("New Name").unwrap());
        assert!(!db.insert_if_new("new name").unwrap());
        assert!(!db.insert_if_new("NewName").unwrap());

        let entries = db.get_all_entries().unwrap();
        assert_eq!(entries[0].display_name, "New Name");
        assert_eq!(entries[0].normalized_name, "newname");
    }

    #[test]
    fn migrates_legacy_dirmove_db_into_cli_tools_redb() {
        let temp_dir = tempfile::tempdir().unwrap();
        let legacy_path = temp_dir.path().join("dirmove.db");
        let unified_path = temp_dir.path().join("cli-tools.redb");

        let legacy = Connection::open(&legacy_path).unwrap();
        legacy
            .execute_batch(
                r"
                CREATE TABLE directory_names (
                    id INTEGER PRIMARY KEY,
                    normalized_name TEXT NOT NULL UNIQUE,
                    display_name TEXT NOT NULL
                );
                INSERT INTO directory_names (normalized_name, display_name) VALUES ('janedoe', 'Jane Doe');
                ",
            )
            .unwrap();
        drop(legacy);

        let db = Database::open_at(&unified_path).unwrap();
        assert_eq!(db.exact_match_display_name("Jane.Doe"), Some("Jane Doe".to_string()));
        assert!(legacy_path.is_file());
    }

    #[test]
    fn cleared_initialized_unified_dirmove_component_ignores_stale_standalone_db() {
        let temp_dir = tempfile::tempdir().unwrap();
        let unified_sqlite = temp_dir.path().join("cli-tools.db");
        let standalone_sqlite = temp_dir.path().join("dirmove.db");
        let unified_redb = temp_dir.path().join("cli-tools.redb");

        let unified = Connection::open(&unified_sqlite).unwrap();
        unified
            .execute_batch(
                r"
                CREATE TABLE schema_migrations (component TEXT PRIMARY KEY, version INTEGER NOT NULL);
                INSERT INTO schema_migrations (component, version) VALUES ('dirmove_names', 1);
                CREATE TABLE directory_names (
                    id INTEGER PRIMARY KEY,
                    normalized_name TEXT NOT NULL UNIQUE,
                    display_name TEXT NOT NULL
                );
                ",
            )
            .unwrap();
        drop(unified);

        let standalone = Connection::open(&standalone_sqlite).unwrap();
        standalone
            .execute_batch(
                r"
                CREATE TABLE directory_names (
                    id INTEGER PRIMARY KEY,
                    normalized_name TEXT NOT NULL UNIQUE,
                    display_name TEXT NOT NULL
                );
                INSERT INTO directory_names (normalized_name, display_name) VALUES ('stale', 'Stale Name');
                ",
            )
            .unwrap();
        drop(standalone);

        let db = Database::open_at(&unified_redb).unwrap();
        assert_eq!(db.get_all_entries().unwrap().len(), 0);
    }

    #[test]
    fn open_read_only_reads_existing_entries_without_writing() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let db_path = temp_dir.path().join("cli-tools.redb");
        {
            let writable = Database::open_at(&db_path).expect("create db");
            writable.upsert("The Best Show").expect("upsert");
        }

        let mut permissions = std::fs::metadata(&db_path).expect("meta").permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&db_path, permissions).expect("set readonly");

        let read_only = Database::open_read_only(&db_path)
            .expect("open read-only")
            .expect("existing db");
        let entries = read_only.get_all_entries().expect("read entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].display_name, "The Best Show");
        assert!(read_only.upsert("Blocked Write").is_err());

        let mut restore = std::fs::metadata(&db_path).expect("meta").permissions();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "clearing the read-only flag is intended here"
        )]
        restore.set_readonly(false);
        let _ = std::fs::set_permissions(&db_path, restore);
    }

    #[test]
    fn open_at_refuses_active_legacy_worker_even_when_redb_already_exists() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let redb_path = temp_dir.path().join("cli-tools.redb");
        let legacy_path = temp_dir.path().join("cli-tools.db");

        drop(Database::open_at(&redb_path).unwrap());

        let conn = Connection::open(&legacy_path).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE active_locks (
                 canonical_path TEXT PRIMARY KEY,
                 owner_id TEXT NOT NULL,
                 tool TEXT NOT NULL,
                 pid INTEGER NOT NULL,
                 hostname TEXT NOT NULL,
                 expires_at INTEGER NOT NULL
             );
             INSERT INTO active_locks VALUES (
                 '/media/clip.mkv', 'owner-1', 'dirmove', {}, 'legacy-host', {}
             );",
            std::process::id(),
            i64::MAX / 2
        ))
        .unwrap();
        drop(conn);

        let Err(error) = Database::open_at(&redb_path) else {
            panic!("read-write dirmove Database::open_at must fail closed while legacy worker is active");
        };
        assert!(error.to_string().contains("legacy v14 worker"), "{error}");
        assert!(Database::open_read_only(&redb_path).unwrap().is_some());
    }
}

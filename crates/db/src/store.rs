//! Shared `redb` database connection setup, multi-process configuration, and per-component migrations.
//!
//! All database-backed tools in `cli-tools` share a single `cli-tools.redb` file in the platform local data directory
//! (overridable via `CLI_TOOLS_DB` for testing).
//! Databases open in `ConcurrencyMode::MultiWriter`
//! so multiple tool processes can read and write concurrently on Windows, macOS, and Linux,
//! and each crate versions its own tables independently through `schema_versions`
//! so already-migrated opens take no write lock.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use redb::{
    Builder, ConcurrencyMode, Database, DatabaseError, Key, MultimapTableDefinition, MultimapTableHandle,
    ReadOnlyDatabase, ReadOnlyMultimapTable, ReadOnlyTable, ReadTransaction, ReadableDatabase, ReadableTable,
    TableDefinition, TableError, TableHandle, Value, WriteTransaction, backends::InMemoryBackend,
};

/// Unified `redb` database filename stored inside the platform local data directory.
pub const DATABASE_FILENAME: &str = "cli-tools.redb";

/// Legacy unified `SQLite` database filename checked during one-time migration.
pub const LEGACY_DATABASE_FILENAME: &str = "cli-tools.db";

/// Environment variable that overrides the unified database path.
pub const DATABASE_PATH_ENV: &str = "CLI_TOOLS_DB";

/// Default page cache size for `cli-tools.redb` handles (64 MiB).
pub const DEFAULT_CACHE_SIZE_BYTES: usize = 64 * 1024 * 1024;

/// Shared table recording per-component schema versions.
const SCHEMA_VERSIONS_TABLE: TableDefinition<&str, u64> = TableDefinition::new("schema_versions");

/// Maximum retries when racing on initial database file creation across processes or threads.
const OPEN_RETRY_ATTEMPTS: usize = 20;

/// Delay between transient open retries.
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);

/// Resolve the path to the unified `cli-tools.redb` file.
///
/// Honors `CLI_TOOLS_DB` when set to a non-empty path,
/// and returns an error when `CLI_TOOLS_DB` is set to an empty value.
/// Rejects unisolated lookups inside workspace test processes so tests cannot open the user's database.
/// Otherwise uses `data_local_dir()/cli-tools/cli-tools.redb`.
///
/// # Errors
/// Returns an error if `CLI_TOOLS_DB` is empty,
/// if called from a workspace test without `CLI_TOOLS_DB`,
/// or if the local data directory cannot be determined.
pub fn database_path() -> Result<PathBuf> {
    let override_path = env::var_os(DATABASE_PATH_ENV);
    let in_workspace_test = cfg!(test) || current_process_is_workspace_test();
    resolve_database_path(override_path.as_deref(), in_workspace_test)
}

/// Return a sibling legacy database path (such as `cli-tools.db`, `vconvert.db`, or `dirmove.db`)
/// when it exists alongside `db_path` and is a distinct file.
#[must_use]
pub fn legacy_database_path(db_path: &Path, legacy_filename: &str) -> Option<PathBuf> {
    let candidate = db_path.parent()?.join(legacy_filename);
    if candidate != db_path && candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

/// Open (or create) the default unified `cli-tools.redb` database configured for concurrent multi-writer access.
///
/// # Errors
/// Returns an error if the database path cannot be resolved, created, or opened.
pub fn open_default() -> Result<Database> {
    let path = database_path()?;
    open_at(&path)
}

/// Open (or create) a `redb` database at `path` in `MultiWriter` mode with the default cache size.
///
/// # Errors
/// Returns an error if the parent directory cannot be created or the database cannot be opened.
pub fn open_at(path: &Path) -> Result<Database> {
    open_at_with_cache(path, DEFAULT_CACHE_SIZE_BYTES)
}

/// Open (or create) a `redb` database at `path` in `MultiWriter` mode with `cache_size_bytes`.
///
/// # Errors
/// Returns an error if the parent directory cannot be created or the database cannot be opened.
pub fn open_at_with_cache(path: &Path, cache_size_bytes: usize) -> Result<Database> {
    ensure_parent_directory(path)?;
    let mut attempt = 0;
    loop {
        let mut builder = Builder::new();
        builder
            .set_cache_size(cache_size_bytes)
            .set_concurrency_mode(ConcurrencyMode::MultiWriter);
        match builder.create(path) {
            Ok(database) => return Ok(database),
            Err(DatabaseError::DatabaseAlreadyOpen) if attempt < OPEN_RETRY_ATTEMPTS => {
                attempt += 1;
                thread::sleep(OPEN_RETRY_DELAY);
            }
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to open redb database: {}", path.display()));
            }
        }
    }
}

/// Open the default unified database in read-only mode, returning `Ok(None)` if it does not exist yet.
///
/// Read-only commands use this so they never create database files or acquire write locks.
///
/// # Errors
/// Returns an error if the path cannot be resolved or an existing database cannot be opened.
pub fn open_read_only_default() -> Result<Option<ReadOnlyDatabase>> {
    let path = database_path()?;
    open_read_only_at(&path)
}

/// Open a `redb` database at `path` in `MultiWriter`-compatible read-only mode,
/// returning `Ok(None)` if `path` does not exist.
///
/// # Errors
/// Returns an error if an existing database cannot be opened.
pub fn open_read_only_at(path: &Path) -> Result<Option<ReadOnlyDatabase>> {
    open_read_only_at_with_cache(path, DEFAULT_CACHE_SIZE_BYTES)
}

/// Open a `redb` database at `path` in `MultiWriter`-compatible read-only mode with `cache_size_bytes`,
/// returning `Ok(None)` if `path` does not exist.
///
/// # Errors
/// Returns an error if an existing database cannot be opened.
pub fn open_read_only_at_with_cache(path: &Path, cache_size_bytes: usize) -> Result<Option<ReadOnlyDatabase>> {
    if !path.is_file() {
        return Ok(None);
    }
    let mut builder = Builder::new();
    builder
        .set_cache_size(cache_size_bytes)
        .set_concurrency_mode(ConcurrencyMode::MultiWriter);
    let database = builder
        .open_read_only(path)
        .with_context(|| format!("Failed to open redb database read-only: {}", path.display()))?;
    Ok(Some(database))
}

/// Open an in-memory `redb` database backed by [`InMemoryBackend`], for testing and benchmarks.
///
/// # Errors
/// Returns an error if the in-memory database cannot be created.
pub fn open_in_memory() -> Result<Database> {
    Builder::new()
        .create_with_backend(InMemoryBackend::new())
        .context("Failed to open in-memory redb database")
}

/// Open `definition` inside `read_txn`, returning `Ok(None)` when the table has not been created yet.
///
/// # Errors
/// Returns an error if opening the table fails for any reason other than the table not existing.
pub fn open_table_if_exists<K, V>(
    read_txn: &ReadTransaction,
    definition: TableDefinition<K, V>,
) -> Result<Option<ReadOnlyTable<K, V>>>
where
    K: Key + 'static,
    V: Value + 'static,
{
    match read_txn.open_table(definition) {
        Ok(table) => Ok(Some(table)),
        Err(TableError::TableDoesNotExist(_)) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Failed to open table {}", definition.name())),
    }
}

/// Open multimap `definition` inside `read_txn`, returning `Ok(None)` when the table has not been created yet.
///
/// # Errors
/// Returns an error if opening the multimap table fails for any reason other than the table not existing.
pub fn open_multimap_table_if_exists<K, V>(
    read_txn: &ReadTransaction,
    definition: MultimapTableDefinition<K, V>,
) -> Result<Option<ReadOnlyMultimapTable<K, V>>>
where
    K: Key + 'static,
    V: Key + 'static,
{
    match read_txn.open_multimap_table(definition) {
        Ok(table) => Ok(Some(table)),
        Err(TableError::TableDoesNotExist(_)) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Failed to open multimap table {}", definition.name())),
    }
}

/// Return the recorded schema version for `component`, or `0` if not yet initialized.
///
/// # Errors
/// Returns an error if opening the read transaction or querying `schema_versions` fails.
pub fn current_component_version<D: ReadableDatabase>(database: &D, component: &str) -> Result<u64> {
    let read_txn = database
        .begin_read()
        .context("Failed to begin read transaction for schema version lookup")?;
    let Some(table) = open_table_if_exists(&read_txn, SCHEMA_VERSIONS_TABLE)? else {
        return Ok(0);
    };
    let version = table
        .get(component)
        .with_context(|| format!("Failed to query schema_versions for {component}"))?
        .map_or(0, |guard| guard.value());
    Ok(version)
}

/// Run a per-component schema migration when `component` is below `target_version`.
///
/// When `component` is already at or above `target_version`, no write lock is taken.
/// Otherwise a write transaction is acquired, the version is re-checked, `apply` runs,
/// and the updated version is persisted atomically in `schema_versions`.
///
/// # Errors
/// Returns an error if inspecting `schema_versions`, executing the migration, or committing fails.
pub fn migrate_component<F>(database: &Database, component: &str, target_version: u64, apply: F) -> Result<()>
where
    F: FnOnce(&WriteTransaction, u64) -> Result<()>,
{
    if current_component_version(database, component)? >= target_version {
        return Ok(());
    }

    let write_txn = database
        .begin_write()
        .with_context(|| format!("Failed to begin write transaction for {component} migration"))?;

    let current = {
        let table = write_txn
            .open_table(SCHEMA_VERSIONS_TABLE)
            .context("Failed to open schema_versions table")?;
        table
            .get(component)
            .with_context(|| format!("Failed to read schema_versions for {component}"))?
            .map_or(0, |guard| guard.value())
    };

    if current >= target_version {
        write_txn
            .commit()
            .with_context(|| format!("Failed to close migration transaction for {component}"))?;
        return Ok(());
    }

    apply(&write_txn, current)?;

    {
        let mut table = write_txn
            .open_table(SCHEMA_VERSIONS_TABLE)
            .context("Failed to open schema_versions table")?;
        table
            .insert(component, target_version)
            .with_context(|| format!("Failed to record schema version for {component}"))?;
    }

    write_txn
        .commit()
        .with_context(|| format!("Failed to commit schema migration for {component}"))?;
    Ok(())
}

/// Create parent directories for `path` when it has a non-empty parent.
fn ensure_parent_directory(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create database directory: {}", parent.display()))?;
    }
    Ok(())
}

/// Resolve the unified database path from an optional environment override and test-context flag.
fn resolve_database_path(override_path: Option<&OsStr>, in_workspace_test: bool) -> Result<PathBuf> {
    if let Some(path) = override_path {
        if path.is_empty() {
            anyhow::bail!("{DATABASE_PATH_ENV} is empty, disabling default database");
        }
        return Ok(PathBuf::from(path));
    }
    if in_workspace_test {
        anyhow::bail!("{DATABASE_PATH_ENV} must be set to use the default database during workspace tests");
    }
    cli_tools_common::data_file_path(DATABASE_FILENAME)
}

/// Return whether the current process is running inside a Cargo or nextest test in this workspace.
fn current_process_is_workspace_test() -> bool {
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from);
    let target_tmpdir = env::var_os("CARGO_TARGET_TMPDIR").map(PathBuf::from);
    let nextest_active = env::var_os("NEXTEST").is_some();
    let current_exe = env::current_exe().ok();
    is_workspace_test_context(
        manifest_dir.as_deref(),
        target_tmpdir.as_deref(),
        nextest_active,
        current_exe.as_deref(),
    )
}

/// Return whether `directory` lies inside this Cargo workspace, two levels above `crates/db`.
fn is_inside_workspace(directory: &Path) -> bool {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .is_some_and(|workspace_root| directory.starts_with(workspace_root))
}

/// Return whether the supplied process metadata identifies a workspace test runner or child process.
///
/// Cargo sets `CARGO_MANIFEST_DIR` for both `cargo test` and `cargo run`,
/// so `cargo run` is excluded by requiring `CARGO_TARGET_TMPDIR`, `NEXTEST`,
/// or a hashed Cargo test executable path.
fn is_workspace_test_context(
    manifest_dir: Option<&Path>,
    target_tmpdir: Option<&Path>,
    nextest_active: bool,
    current_exe: Option<&Path>,
) -> bool {
    if !manifest_dir.is_some_and(is_inside_workspace) {
        return false;
    }
    if target_tmpdir.is_some() || nextest_active {
        return true;
    }
    current_exe.is_some_and(exe_is_cargo_test_binary)
}

/// Return whether an executable path looks like a Cargo test binary (`<name>-<16 hex chars>` in `deps` or `build`).
fn exe_is_cargo_test_binary(exe_path: &Path) -> bool {
    let Some(stem) = exe_path.file_stem().and_then(|value| value.to_str()) else {
        return false;
    };
    let has_cargo_hash = stem
        .rsplit_once('-')
        .is_some_and(|(_, hash)| hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
    if !has_cargo_hash {
        return false;
    }
    exe_path
        .components()
        .any(|component| matches!(component.as_os_str().to_str(), Some("deps" | "build")))
}

#[cfg(test)]
mod test_store_core {
    use redb::ReadableTable;
    use tempfile::TempDir;

    use super::*;

    const SAMPLE_TABLE: TableDefinition<&str, u64> = TableDefinition::new("sample_items");

    #[test]
    fn runs_component_migration_once_and_persists_version() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("nested/cli-tools.redb");
        let database = open_at(&db_path).unwrap();
        assert!(db_path.parent().unwrap().is_dir());

        let mut runs = 0;
        migrate_component(&database, "sample", 1, |write_txn, from| {
            assert_eq!(from, 0);
            runs += 1;
            let mut table = write_txn.open_table(SAMPLE_TABLE)?;
            table.insert("alpha", 7)?;
            Ok(())
        })
        .unwrap();
        assert_eq!(runs, 1);

        migrate_component(&database, "sample", 1, |_write_txn, _from| {
            runs += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(runs, 1);
        assert_eq!(current_component_version(&database, "sample").unwrap(), 1);

        let read_only = open_read_only_at(&db_path).unwrap().expect("existing db should open");
        assert_eq!(current_component_version(&read_only, "sample").unwrap(), 1);
        let read_txn = read_only.begin_read().unwrap();
        let table = open_table_if_exists(&read_txn, SAMPLE_TABLE).unwrap().unwrap();
        assert_eq!(table.get("alpha").unwrap().unwrap().value(), 7);
    }

    #[test]
    fn open_read_only_returns_none_for_missing_file_and_sees_live_writer_commits() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("missing.redb");
        assert!(open_read_only_at(&db_path).unwrap().is_none());
        assert!(!db_path.exists());

        let writer = open_at(&db_path).unwrap();
        let reader = open_read_only_at(&db_path)
            .unwrap()
            .expect("multi-writer database should allow concurrent read-only open");

        let read_txn = reader.begin_read().unwrap();
        assert!(open_table_if_exists(&read_txn, SAMPLE_TABLE).unwrap().is_none());
        drop(read_txn);

        let write_txn = writer.begin_write().unwrap();
        {
            let mut table = write_txn.open_table(SAMPLE_TABLE).unwrap();
            table.insert("beta", 99).unwrap();
        }
        write_txn.commit().unwrap();

        let read_txn = reader.begin_read().unwrap();
        let table = open_table_if_exists(&read_txn, SAMPLE_TABLE).unwrap().unwrap();
        assert_eq!(table.get("beta").unwrap().unwrap().value(), 99);
    }

    #[test]
    fn legacy_database_path_finds_distinct_existing_sibling() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("cli-tools.redb");
        let legacy_path = dir.path().join("cli-tools.db");
        assert!(legacy_database_path(&db_path, "cli-tools.db").is_none());

        fs::write(&legacy_path, b"placeholder").unwrap();
        assert_eq!(
            legacy_database_path(&db_path, "cli-tools.db").as_deref(),
            Some(legacy_path.as_path())
        );
        assert!(legacy_database_path(&legacy_path, "cli-tools.db").is_none());
    }
}

#[cfg(test)]
mod test_store_path_isolation {
    use super::*;

    #[test]
    fn unisolated_workspace_tests_reject_default_database_lookup() {
        if env::var_os(DATABASE_PATH_ENV).is_some() {
            return;
        }
        assert!(
            database_path().is_err(),
            "workspace tests without CLI_TOOLS_DB must not resolve to the user's real cli-tools.redb"
        );
        assert!(open_default().is_err());
        assert!(open_read_only_default().is_err());
    }

    #[test]
    fn resolve_database_path_handles_empty_explicit_and_test_contexts() {
        assert!(
            resolve_database_path(Some(OsStr::new("")), false).is_err(),
            "empty CLI_TOOLS_DB must disable the default database rather than falling through"
        );
        assert!(resolve_database_path(Some(OsStr::new("")), true).is_err());

        let custom = Path::new("/tmp/custom-cli-tools.redb");
        assert_eq!(resolve_database_path(Some(custom.as_os_str()), true).unwrap(), custom);
        assert_eq!(resolve_database_path(Some(custom.as_os_str()), false).unwrap(), custom);

        assert!(resolve_database_path(None, true).is_err());
        if let Ok(expected) = cli_tools_common::data_file_path(DATABASE_FILENAME) {
            assert_eq!(resolve_database_path(None, false).unwrap(), expected);
        }
    }

    #[test]
    fn workspace_test_detection_distinguishes_tests_from_cargo_run() {
        let workspace_manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let cargo_run_exe = Path::new("/tmp/target/debug/vstats");
        let deps_test_exe = Path::new("/tmp/target/debug/deps/cli_tools_db-0123456789abcdef");
        let build_test_exe = Path::new("/tmp/target/debug/build/cli-tools-db/out/cli_tools_db-0123456789abcdef");
        let external_manifest = Path::new("/tmp/external-crate");

        assert!(!is_workspace_test_context(
            Some(workspace_manifest),
            None,
            false,
            Some(cargo_run_exe),
        ));
        assert!(is_workspace_test_context(
            Some(workspace_manifest),
            None,
            false,
            Some(deps_test_exe),
        ));
        assert!(is_workspace_test_context(
            Some(workspace_manifest),
            None,
            false,
            Some(build_test_exe),
        ));
        assert!(is_workspace_test_context(
            Some(workspace_manifest),
            Some(Path::new("/tmp/target/tmp")),
            false,
            Some(cargo_run_exe),
        ));
        assert!(is_workspace_test_context(
            Some(workspace_manifest),
            None,
            true,
            Some(cargo_run_exe),
        ));
        assert!(!is_workspace_test_context(
            Some(external_manifest),
            Some(Path::new("/tmp/target/tmp")),
            true,
            Some(deps_test_exe),
        ));
        assert!(current_process_is_workspace_test());
    }
}

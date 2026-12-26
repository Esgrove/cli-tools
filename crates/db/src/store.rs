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
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use redb::{
    Builder, ConcurrencyMode, Database, DatabaseError, Key, MultimapTableDefinition, MultimapTableHandle,
    ReadOnlyDatabase, ReadOnlyMultimapTable, ReadOnlyTable, ReadTransaction, ReadableDatabase, ReadableTable,
    TableDefinition, TableError, TableHandle, Value, WriteTransaction, backends::InMemoryBackend,
};

#[cfg(windows)]
use crate::polling_backend::PollingBackend;

/// Unified `redb` database filename stored inside the platform local data directory.
pub const DATABASE_FILENAME: &str = "cli-tools.redb";

/// Environment variable that overrides the unified database path.
pub const DATABASE_PATH_ENV: &str = "CLI_TOOLS_DB";

/// Default page cache size for `cli-tools.redb` handles (64 MiB).
pub const DEFAULT_CACHE_SIZE_BYTES: usize = 64 * 1024 * 1024;

/// Shared table recording per-component schema versions.
const SCHEMA_VERSIONS_TABLE: TableDefinition<&str, u64> = TableDefinition::new("schema_versions");

/// Magic bytes at the start of every `redb` database file.
const REDB_MAGIC: [u8; 9] = [b'r', b'e', b'd', b'b', 0x1A, 0x0A, 0xA9, 0x0D, 0x0A];

/// Maximum retries when racing on initial database file creation across processes or threads.
const OPEN_RETRY_ATTEMPTS: usize = 20;

/// Maximum checks of a database file whose creation is not finished.
const CREATION_RETRY_ATTEMPTS: usize = 100;

/// Delay between transient open retries.
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);

/// Win32 `ERROR_LOCK_VIOLATION`, returned when reading a file region another process has locked.
#[cfg(windows)]
const ERROR_LOCK_VIOLATION: i32 = 33;

/// What a look at a database file found.
#[derive(Debug, Clone, Copy)]
struct InspectedFile {
    /// Format of the file.
    format: DatabaseFileFormat,
    /// Whether the file has zeros where the magic bytes belong.
    ///
    /// `redb` writes the magic bytes last, so another process may still be creating the file.
    is_unfinished: bool,
}

/// Detected on-disk storage format of a database path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseFileFormat {
    /// Path does not exist yet on disk.
    Missing,
    /// Existing zero-byte file that has not been initialized yet.
    Empty,
    /// Existing `redb` database file matching the `redb` magic header.
    Redb,
    /// Existing non-empty file whose header does not match the `redb` magic header.
    Unknown,
}

/// Resolution result for callers that allow the unified database to be explicitly disabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionalDatabasePath {
    /// Default unified database is enabled at the returned path.
    Path(PathBuf),
    /// Default unified database is disabled by an empty `CLI_TOOLS_DB` override or unisolated test context.
    Disabled,
}

impl From<DatabaseFileFormat> for InspectedFile {
    fn from(format: DatabaseFileFormat) -> Self {
        Self {
            format,
            is_unfinished: false,
        }
    }
}

/// Inspect the on-disk format of `path` without modifying it.
///
/// # Errors
/// Returns an error if `path` is a directory or cannot be read.
pub fn inspect_database_file(path: &Path) -> Result<DatabaseFileFormat> {
    inspect_file(path).map(|inspected| inspected.format)
}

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

/// Resolve the default unified database path while distinguishing explicit disablement from errors.
///
/// Returns [`OptionalDatabasePath::Disabled`] when `CLI_TOOLS_DB` is empty
/// or when called from an unisolated workspace test without `CLI_TOOLS_DB`.
///
/// # Errors
/// Returns an error if the platform local data directory cannot be determined.
pub fn optional_database_path() -> Result<OptionalDatabasePath> {
    let override_path = env::var_os(DATABASE_PATH_ENV);
    let in_workspace_test = cfg!(test) || current_process_is_workspace_test();
    resolve_optional_database_path(override_path.as_deref(), in_workspace_test)
}

/// Open (or create) the default unified `cli-tools.redb` database configured for concurrent multi-writer access.
///
/// # Errors
/// Returns an error if the database path cannot be resolved, created, or opened.
pub fn open_default() -> Result<Database> {
    open_at(&database_path()?)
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
/// Returns an error if the parent directory cannot be created, `path` contains a non-`redb` file,
/// or the database cannot be opened.
pub fn open_at_with_cache(path: &Path, cache_size_bytes: usize) -> Result<Database> {
    match inspect_finished_file(path)? {
        DatabaseFileFormat::Missing | DatabaseFileFormat::Empty | DatabaseFileFormat::Redb => {}
        DatabaseFileFormat::Unknown => {
            anyhow::bail!(
                "Refusing to open '{}' because it is not a valid redb database",
                path.display()
            );
        }
    }
    ensure_parent_directory(path)?;
    let mut attempt = 0;
    loop {
        let mut builder = Builder::new();
        builder
            .set_cache_size(cache_size_bytes)
            .set_concurrency_mode(ConcurrencyMode::MultiWriter);
        match create_database(&builder, path) {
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
    open_read_only_at(&database_path()?)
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
/// Returns an error if an existing database cannot be opened or is not a valid `redb` file.
pub fn open_read_only_at_with_cache(path: &Path, cache_size_bytes: usize) -> Result<Option<ReadOnlyDatabase>> {
    match inspect_finished_file(path)? {
        DatabaseFileFormat::Missing => return Ok(None),
        DatabaseFileFormat::Redb => {}
        DatabaseFileFormat::Empty => {
            anyhow::bail!(
                "Cannot open '{}' read-only because the database file is empty",
                path.display()
            );
        }
        DatabaseFileFormat::Unknown => {
            anyhow::bail!(
                "Cannot open '{}' read-only because it is not a valid redb database",
                path.display()
            );
        }
    }
    let mut builder = Builder::new();
    builder
        .set_cache_size(cache_size_bytes)
        .set_concurrency_mode(ConcurrencyMode::MultiWriter);
    let database = open_database_read_only(&builder, path)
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

/// Inspect a database file, waiting a short time for another process that is still creating it.
fn inspect_finished_file(path: &Path) -> Result<DatabaseFileFormat> {
    let mut inspected = inspect_file(path)?;
    for _ in 0..CREATION_RETRY_ATTEMPTS {
        if !inspected.is_unfinished {
            break;
        }
        thread::sleep(OPEN_RETRY_DELAY);
        inspected = inspect_file(path)?;
    }
    Ok(inspected.format)
}

/// Read the format of a database file, and whether its creation may still be going on.
fn inspect_file(path: &Path) -> Result<InspectedFile> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(DatabaseFileFormat::Missing.into());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to inspect database path: {}", path.display()));
        }
    };

    if metadata.is_dir() {
        anyhow::bail!("Database path is a directory: {}", path.display());
    }
    if metadata.len() == 0 {
        return Ok(DatabaseFileFormat::Empty.into());
    }

    let mut header = [0_u8; REDB_MAGIC.len()];
    let bytes_read = match File::open(path).and_then(|mut file| read_header_bytes(&mut file, &mut header)) {
        Ok(bytes_read) => bytes_read,
        Err(error) if is_redb_lock_violation(&error) => return Ok(DatabaseFileFormat::Redb.into()),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to read database header from: {}", path.display()));
        }
    };

    if bytes_read == REDB_MAGIC.len() && header == REDB_MAGIC {
        Ok(DatabaseFileFormat::Redb.into())
    } else {
        Ok(InspectedFile {
            format: DatabaseFileFormat::Unknown,
            is_unfinished: header.iter().all(|byte| *byte == 0),
        })
    }
}

/// Whether reading a database header failed because another process holds a `redb` byte-range lock on it.
///
/// `redb` in `MultiWriter` mode locks file regions with `LockFileEx`, which Windows enforces on plain reads,
/// so a live `redb` process makes the header unreadable with `ERROR_LOCK_VIOLATION`.
/// Such a file is a `redb` database, and opening it through `redb` coordinates with the other process.
/// Unix locks are advisory, so reads there never fail this way.
#[cfg(windows)]
fn is_redb_lock_violation(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_LOCK_VIOLATION)
}

/// Whether reading a database header failed because another process holds a `redb` byte-range lock on it.
///
/// Unix locks are advisory, so reads never fail this way.
#[cfg(not(windows))]
const fn is_redb_lock_violation(_error: &std::io::Error) -> bool {
    false
}

/// Read up to `buffer.len()` header bytes from `file`, retrying short reads until EOF or buffer fill.
fn read_header_bytes(file: &mut File, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut total_read = 0;
    while let Some(remaining) = buffer.get_mut(total_read..) {
        if remaining.is_empty() {
            break;
        }
        let count = file.read(remaining)?;
        if count == 0 {
            break;
        }
        total_read += count;
    }
    Ok(total_read)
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

/// Resolve an optional unified database path, distinguishing disabled overrides from path resolution errors.
fn resolve_optional_database_path(
    override_path: Option<&OsStr>,
    in_workspace_test: bool,
) -> Result<OptionalDatabasePath> {
    if let Some(path) = override_path {
        if path.is_empty() {
            return Ok(OptionalDatabasePath::Disabled);
        }
        return Ok(OptionalDatabasePath::Path(PathBuf::from(path)));
    }
    if in_workspace_test {
        return Ok(OptionalDatabasePath::Disabled);
    }
    cli_tools_common::data_file_path(DATABASE_FILENAME).map(OptionalDatabasePath::Path)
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

/// Open or create the database file, waiting for its locks without blocking the file.
#[cfg(windows)]
fn create_database(builder: &Builder, path: &Path) -> Result<Database, DatabaseError> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    builder.create_with_backend(PollingBackend::new(file))
}

/// Open or create the database file.
#[cfg(not(windows))]
fn create_database(builder: &Builder, path: &Path) -> Result<Database, DatabaseError> {
    builder.create(path)
}

/// Open the database file for reading, waiting for its locks without blocking the file.
#[cfg(windows)]
fn open_database_read_only(builder: &Builder, path: &Path) -> Result<ReadOnlyDatabase, DatabaseError> {
    builder.open_read_only_with_backend(PollingBackend::new(File::open(path)?))
}

/// Open the database file for reading.
#[cfg(not(windows))]
fn open_database_read_only(builder: &Builder, path: &Path) -> Result<ReadOnlyDatabase, DatabaseError> {
    builder.open_read_only(path)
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

        assert_eq!(
            resolve_optional_database_path(Some(OsStr::new("")), false).unwrap(),
            OptionalDatabasePath::Disabled
        );
        assert_eq!(
            resolve_optional_database_path(None, true).unwrap(),
            OptionalDatabasePath::Disabled
        );
        assert_eq!(
            resolve_optional_database_path(Some(custom.as_os_str()), true).unwrap(),
            OptionalDatabasePath::Path(custom.to_path_buf())
        );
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

#[cfg(test)]
mod test_store_file_format {
    use std::io::Write;

    use tempfile::TempDir;

    use super::*;

    /// Header of an `SQLite` 3 database file, which is not a `redb` database.
    const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

    #[test]
    fn inspects_missing_empty_redb_unknown_and_directory_paths() {
        let directory = TempDir::new().unwrap();
        let missing = directory.path().join("missing.redb");
        assert_eq!(inspect_database_file(&missing).unwrap(), DatabaseFileFormat::Missing);

        let empty = directory.path().join("empty.redb");
        fs::write(&empty, b"").unwrap();
        assert_eq!(inspect_database_file(&empty).unwrap(), DatabaseFileFormat::Empty);

        let redb_path = directory.path().join("store.redb");
        let _database = open_at(&redb_path).unwrap();
        assert_eq!(inspect_database_file(&redb_path).unwrap(), DatabaseFileFormat::Redb);

        let sqlite_path = directory.path().join("old.db");
        fs::write(&sqlite_path, SQLITE_HEADER).unwrap();
        assert_eq!(
            inspect_database_file(&sqlite_path).unwrap(),
            DatabaseFileFormat::Unknown
        );

        let unknown_path = directory.path().join("notes.db");
        fs::write(&unknown_path, b"not a database file").unwrap();
        assert_eq!(
            inspect_database_file(&unknown_path).unwrap(),
            DatabaseFileFormat::Unknown
        );

        assert!(inspect_database_file(directory.path()).is_err());
    }

    #[test]
    fn opens_an_existing_redb_file_named_dot_db() {
        let directory = TempDir::new().unwrap();
        let redb_named_db = directory.path().join("custom.db");
        drop(open_at(&redb_named_db).unwrap());

        assert!(open_at(&redb_named_db).is_ok());
        assert!(open_read_only_at(&redb_named_db).unwrap().is_some());
    }

    /// Write a database file as `redb` leaves it while it creates it, with zeros for the magic bytes,
    /// and return the magic bytes.
    fn write_unfinished_database(path: &Path) -> Vec<u8> {
        let complete = path.with_extension("complete");
        drop(open_at(&complete).unwrap());
        let mut bytes = fs::read(&complete).unwrap();
        let magic = bytes[..REDB_MAGIC.len()].to_vec();
        bytes[..REDB_MAGIC.len()].fill(0);
        fs::write(path, &bytes).unwrap();
        magic
    }

    #[test]
    fn waits_for_a_database_that_another_process_is_creating() {
        for is_read_only in [false, true] {
            let directory = TempDir::new().unwrap();
            let path = directory.path().join("cli-tools.redb");
            let magic = write_unfinished_database(&path);
            let creator = thread::spawn({
                let path = path.clone();
                move || {
                    thread::sleep(Duration::from_millis(50));
                    let mut file = File::options().write(true).open(path).unwrap();
                    file.write_all(&magic).unwrap();
                }
            });
            if is_read_only {
                assert!(open_read_only_at(&path).unwrap().is_some());
            } else {
                open_at(&path).unwrap();
            }
            creator.join().unwrap();
        }
    }

    #[test]
    fn refuses_a_database_that_is_never_finished() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("cli-tools.redb");
        write_unfinished_database(&path);
        let bytes = fs::read(&path).unwrap();

        let error = open_at(&path).expect_err("a file without the magic bytes is refused");

        assert!(error.to_string().contains("not a valid redb database"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn refuses_files_that_are_not_redb_without_modifying_them() {
        let directory = TempDir::new().unwrap();

        let unknown_path = directory.path().join("corrupt.redb");
        let unknown_bytes = b"plain text content".to_vec();
        fs::write(&unknown_path, &unknown_bytes).unwrap();

        let mut sqlite_bytes = Vec::from(*SQLITE_HEADER);
        sqlite_bytes.extend_from_slice(b"fixture-payload");
        let sqlite_path = directory.path().join("cli-tools.db");
        fs::write(&sqlite_path, &sqlite_bytes).unwrap();

        for (path, bytes) in [(&unknown_path, &unknown_bytes), (&sqlite_path, &sqlite_bytes)] {
            let error = open_at(path).expect_err("a file that is not redb must be refused");
            assert!(error.to_string().contains("not a valid redb database"), "{error}");
            assert!(open_read_only_at(path).is_err());
            assert_eq!(&fs::read(path).unwrap(), bytes);
        }
    }
}

#[cfg(test)]
mod test_concurrent_handles {
    use std::sync::Arc;
    use std::sync::mpsc;

    use super::*;

    const TABLE: TableDefinition<u32, u32> = TableDefinition::new("numbers");

    /// Read and write in turns on several threads of each handle.
    ///
    /// On Windows a thread that waited for a lock inside the system would block the readers of its handle,
    /// which hold the lock that the writer on the other handle needs to commit.
    #[test]
    fn readers_and_writers_of_two_handles_never_wait_for_each_other() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shared.redb");
        let handles = [open_at(&path).unwrap(), open_at(&path).unwrap()].map(Arc::new);
        let (sender, done) = mpsc::channel();
        for thread_number in 0..8 {
            let database = Arc::clone(&handles[thread_number as usize % 2]);
            let sender = sender.clone();
            thread::spawn(move || {
                for step in 0..15 {
                    let transaction = database.begin_write().unwrap();
                    let key = thread_number * 100 + step;
                    transaction.open_table(TABLE).unwrap().insert(key, step).unwrap();
                    transaction.commit().unwrap();
                    let transaction = database.begin_read().unwrap();
                    assert!(transaction.open_table(TABLE).unwrap().get(key).unwrap().is_some());
                }
                sender.send(()).unwrap();
            });
        }
        for _ in 0..8 {
            done.recv_timeout(Duration::from_secs(30))
                .expect("a thread waits for a lock forever or failed");
        }
        assert_eq!(
            handles[0]
                .begin_read()
                .unwrap()
                .open_table(TABLE)
                .unwrap()
                .iter()
                .unwrap()
                .count(),
            120
        );
    }
}

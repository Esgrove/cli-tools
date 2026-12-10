//! Shared `redb` database connection setup, multi-process configuration, and per-component migrations.
//!
//! All database-backed tools in `cli-tools` share a single `cli-tools.redb` file in the platform local data directory
//! (overridable via `CLI_TOOLS_DB` for testing).
//! Databases open in `ConcurrencyMode::MultiWriter`
//! so multiple tool processes can read and write concurrently on Windows, macOS, and Linux,
//! and each crate versions its own tables independently through `schema_versions`
//! so already-migrated opens take no write lock.

use std::env;
use std::ffi::{OsStr, OsString};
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

/// Magic bytes at the start of every `redb` database file.
const REDB_MAGIC: [u8; 9] = [b'r', b'e', b'd', b'b', 0x1A, 0x0A, 0xA9, 0x0D, 0x0A];

/// Magic bytes at the start of every `SQLite` 3 database file.
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Maximum retries when racing on initial database file creation across processes or threads.
const OPEN_RETRY_ATTEMPTS: usize = 20;

/// Delay between transient open retries.
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);

/// Win32 `ERROR_LOCK_VIOLATION`, returned when reading a file region another process has locked.
#[cfg(windows)]
const ERROR_LOCK_VIOLATION: i32 = 33;

/// Resolved `redb` destination path paired with ordered legacy `SQLite` source candidates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDatabasePaths {
    /// Destination path for the `redb` database file.
    pub destination: PathBuf,
    /// Ordered legacy `SQLite` source files to inspect during first-time migration.
    pub legacy_sources: Vec<PathBuf>,
    /// True when the requested path pointed directly at an existing `SQLite` database
    /// and was redirected to a separate sibling `.redb` destination.
    pub redirected_from_legacy: bool,
}

/// Description of unmigrated legacy `SQLite` state for a single database component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMigrationInfo {
    /// Target `redb` database path that will receive the migrated component.
    pub destination: PathBuf,
    /// Authoritative legacy `SQLite` database files holding unmigrated state for the component.
    pub legacy_sources: Vec<PathBuf>,
    /// True when `destination` already exists (for example created by another migrated component),
    /// false when `destination` has not been created yet.
    pub destination_exists: bool,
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
    /// Existing `SQLite` 3 database file matching the `SQLite format 3` header.
    Sqlite,
    /// Existing non-empty file whose header matches neither `redb` nor `SQLite`.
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

impl PendingMigrationInfo {
    /// Format an actionable error message explaining that legacy `SQLite` state has not been migrated yet.
    #[must_use]
    pub fn format_message(&self, component_label: &str, migrate_command: &str) -> String {
        let sources = self
            .legacy_sources
            .iter()
            .map(|path| format!("'{}'", path.display()))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "Legacy SQLite data for {component_label} in {sources} has not been migrated to '{}' yet. \
             Stop any running v14 tools and run '{migrate_command}' to migrate.",
            self.destination.display()
        )
    }
}

/// Inspect the on-disk format of `path` without modifying it.
///
/// # Errors
/// Returns an error if `path` is a directory or cannot be read.
pub fn inspect_database_file(path: &Path) -> Result<DatabaseFileFormat> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(DatabaseFileFormat::Missing);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to inspect database path: {}", path.display()));
        }
    };

    if metadata.is_dir() {
        anyhow::bail!("Database path is a directory: {}", path.display());
    }
    if metadata.len() == 0 {
        return Ok(DatabaseFileFormat::Empty);
    }

    let mut header = [0_u8; 16];
    let bytes_read = match File::open(path).and_then(|mut file| read_header_bytes(&mut file, &mut header)) {
        Ok(bytes_read) => bytes_read,
        Err(error) if is_redb_lock_violation(&error) => return Ok(DatabaseFileFormat::Redb),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to read database header from: {}", path.display()));
        }
    };

    if bytes_read >= REDB_MAGIC.len() && header.starts_with(&REDB_MAGIC) {
        Ok(DatabaseFileFormat::Redb)
    } else if bytes_read >= SQLITE_MAGIC.len() && header == *SQLITE_MAGIC {
        Ok(DatabaseFileFormat::Sqlite)
    } else {
        Ok(DatabaseFileFormat::Unknown)
    }
}

/// Resolve a `redb` destination path and ordered legacy `SQLite` source candidates from `requested`.
///
/// An existing `SQLite` file at `requested` is preserved as a read-only source for a separate sibling `.redb` file.
/// An existing `redb` file remains the destination even when its filename ends in `.db`.
/// Default sibling names in `default_legacy_filenames` are probed only
/// when `requested` uses `default_redb_filename` or the primary default legacy filename.
/// Custom `.redb` paths probe only a matching-stem `.db` sibling.
///
/// # Errors
/// Returns an error if `requested` or its derived destination has an unknown format,
/// is a directory, has a filename and format disagreement, or aliases a legacy source.
pub fn resolve_database_paths(
    requested: &Path,
    default_redb_filename: &str,
    default_legacy_filenames: &[&str],
) -> Result<ResolvedDatabasePaths> {
    let requested_format = inspect_database_file(requested)?;
    match requested_format {
        DatabaseFileFormat::Unknown => {
            anyhow::bail!(
                "Database path '{}' is neither a valid redb nor a SQLite database",
                requested.display()
            );
        }
        DatabaseFileFormat::Sqlite => resolve_from_sqlite_override(requested, default_legacy_filenames),
        DatabaseFileFormat::Missing | DatabaseFileFormat::Empty | DatabaseFileFormat::Redb => {
            resolve_from_redb_destination(requested, default_redb_filename, default_legacy_filenames)
        }
    }
}

/// Resolve the unified `cli-tools.redb` destination and legacy `SQLite` sources for `requested`.
///
/// Extra legacy filenames such as `vconvert.db` or `dirmove.db` are probed only
/// when `requested` uses the default unified filename (`cli-tools.redb` or `cli-tools.db`).
///
/// # Errors
/// Returns an error if `requested` or its derived destination is invalid, ambiguous, or aliased.
pub fn resolve_unified_database_paths(
    requested: &Path,
    extra_legacy_filenames: &[&str],
) -> Result<ResolvedDatabasePaths> {
    let mut default_legacy = Vec::with_capacity(1 + extra_legacy_filenames.len());
    default_legacy.push(LEGACY_DATABASE_FILENAME);
    for &filename in extra_legacy_filenames {
        if filename != LEGACY_DATABASE_FILENAME && !default_legacy.contains(&filename) {
            default_legacy.push(filename);
        }
    }
    resolve_database_paths(requested, DATABASE_FILENAME, &default_legacy)
}

/// Inspect whether `component` still has unmigrated legacy `SQLite` state without creating or mutating any files.
///
/// Returns `Ok(Some(PendingMigrationInfo))` when `component` has not been migrated into `redb`
/// yet (either because the `redb` file does not exist
/// or because `component` is still at schema version 0 in an existing `redb` file created by another component)
/// and an authoritative legacy `SQLite` source holds state for `component`.
///
/// # Errors
/// Returns an error if database paths cannot be resolved or inspected.
pub fn pending_component_migration(
    requested: &Path,
    default_redb_filename: &str,
    default_legacy_filenames: &[&str],
    component: &str,
    legacy_tables: &[&str],
) -> Result<Option<PendingMigrationInfo>> {
    let resolved = resolve_database_paths(requested, default_redb_filename, default_legacy_filenames)?;
    if resolved.legacy_sources.is_empty() {
        return Ok(None);
    }

    let destination_exists = if let Some(database) = open_read_only_at(&resolved.destination)? {
        if current_component_version(&database, component)? >= 1 {
            return Ok(None);
        }
        true
    } else {
        false
    };

    #[cfg(feature = "legacy-sqlite-import")]
    let legacy_sources =
        crate::legacy_sqlite::select_authoritative_legacy_sources(&resolved.legacy_sources, component, legacy_tables)?;
    #[cfg(not(feature = "legacy-sqlite-import"))]
    let legacy_sources = {
        let _ = legacy_tables;
        resolved.legacy_sources
    };

    if legacy_sources.is_empty() {
        return Ok(None);
    }

    Ok(Some(PendingMigrationInfo {
        destination: resolved.destination,
        legacy_sources,
        destination_exists,
    }))
}

/// Inspect whether a unified `cli-tools.redb` component still has unmigrated legacy `SQLite` state
/// without creating or mutating any files.
///
/// # Errors
/// Returns an error if database paths cannot be resolved or inspected.
pub fn pending_unified_component_migration(
    requested: &Path,
    extra_legacy_filenames: &[&str],
    component: &str,
    legacy_tables: &[&str],
) -> Result<Option<PendingMigrationInfo>> {
    let mut default_legacy = Vec::with_capacity(1 + extra_legacy_filenames.len());
    default_legacy.push(LEGACY_DATABASE_FILENAME);
    for &filename in extra_legacy_filenames {
        if filename != LEGACY_DATABASE_FILENAME && !default_legacy.contains(&filename) {
            default_legacy.push(filename);
        }
    }
    pending_component_migration(requested, DATABASE_FILENAME, &default_legacy, component, legacy_tables)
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
    let resolved = resolve_unified_database_paths(&path, &[])?;
    open_at(&resolved.destination)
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
    match inspect_database_file(path)? {
        DatabaseFileFormat::Missing | DatabaseFileFormat::Empty | DatabaseFileFormat::Redb => {}
        DatabaseFileFormat::Sqlite => {
            anyhow::bail!(
                "Refusing to open SQLite database '{}' directly as redb; resolve a separate redb destination first",
                path.display()
            );
        }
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
    let resolved = resolve_unified_database_paths(&path, &[])?;
    open_read_only_at(&resolved.destination)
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
    match inspect_database_file(path)? {
        DatabaseFileFormat::Missing => return Ok(None),
        DatabaseFileFormat::Redb => {}
        DatabaseFileFormat::Empty => {
            anyhow::bail!(
                "Cannot open '{}' read-only because the database file is empty",
                path.display()
            );
        }
        DatabaseFileFormat::Sqlite => {
            anyhow::bail!(
                "Refusing to open SQLite database '{}' directly as redb; resolve a separate redb destination first",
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

/// Read up to `buffer.len()` header bytes from `file`, retrying short reads until EOF or buffer fill.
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

/// Resolve a sibling `redb` destination and legacy source list when `requested` is an existing `SQLite` database.
fn resolve_from_sqlite_override(requested: &Path, default_legacy_filenames: &[&str]) -> Result<ResolvedDatabasePaths> {
    if has_extension_ignore_ascii_case(requested, "redb") {
        anyhow::bail!(
            "Database path '{}' uses the .redb extension but contains a SQLite database; \
             point to a separate .redb path to migrate without overwriting it",
            requested.display()
        );
    }

    let destination = derive_redb_sibling(requested);
    if destination == requested || paths_alias(requested, &destination) {
        anyhow::bail!(
            "Refusing to open '{}' because the derived redb destination '{}' aliases the SQLite source",
            requested.display(),
            destination.display()
        );
    }

    match inspect_database_file(&destination)? {
        DatabaseFileFormat::Missing | DatabaseFileFormat::Redb => {}
        DatabaseFileFormat::Empty => {
            anyhow::bail!(
                "Refusing to use '{}' as the redb destination for SQLite source '{}' because it is an empty file",
                destination.display(),
                requested.display()
            );
        }
        DatabaseFileFormat::Sqlite => {
            anyhow::bail!(
                "Refusing to use '{}' as the redb destination for SQLite source '{}' because it is also a SQLite database",
                destination.display(),
                requested.display()
            );
        }
        DatabaseFileFormat::Unknown => {
            anyhow::bail!(
                "Refusing to use '{}' as the redb destination for SQLite source '{}' because its format is not recognized",
                destination.display(),
                requested.display()
            );
        }
    }

    let mut legacy_sources = vec![requested.to_path_buf()];
    let primary_legacy_name = default_legacy_filenames.first().copied();
    let matches_primary_legacy = requested
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| Some(name) == primary_legacy_name);

    if matches_primary_legacy {
        for &filename in default_legacy_filenames.iter().skip(1) {
            if let Some(candidate) = distinct_existing_sibling(&destination, filename)?
                && !legacy_sources
                    .iter()
                    .any(|existing| existing == &candidate || paths_alias(existing, &candidate))
            {
                legacy_sources.push(candidate);
            }
        }
    }

    Ok(ResolvedDatabasePaths {
        destination,
        legacy_sources,
        redirected_from_legacy: true,
    })
}

/// Resolve legacy `SQLite` sources when `requested` is a missing, empty, or existing `redb` destination.
fn resolve_from_redb_destination(
    requested: &Path,
    default_redb_filename: &str,
    default_legacy_filenames: &[&str],
) -> Result<ResolvedDatabasePaths> {
    let destination = requested.to_path_buf();
    let mut legacy_sources: Vec<PathBuf> = Vec::new();

    let is_default_redb = requested
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name == default_redb_filename);

    if is_default_redb {
        for &filename in default_legacy_filenames {
            if let Some(candidate) = distinct_existing_sibling(&destination, filename)?
                && !legacy_sources
                    .iter()
                    .any(|existing| existing == &candidate || paths_alias(existing, &candidate))
            {
                legacy_sources.push(candidate);
            }
        }
    } else if has_extension_ignore_ascii_case(&destination, "redb") {
        let matching_legacy = destination.with_extension("db");
        if matching_legacy.exists() {
            if paths_alias(&destination, &matching_legacy) {
                anyhow::bail!(
                    "Refusing to open '{}' because legacy sibling '{}' aliases the redb destination",
                    destination.display(),
                    matching_legacy.display()
                );
            }
            match inspect_database_file(&matching_legacy)? {
                DatabaseFileFormat::Sqlite | DatabaseFileFormat::Unknown => {
                    legacy_sources.push(matching_legacy);
                }
                DatabaseFileFormat::Missing | DatabaseFileFormat::Empty | DatabaseFileFormat::Redb => {}
            }
        }
    }

    Ok(ResolvedDatabasePaths {
        destination,
        legacy_sources,
        redirected_from_legacy: false,
    })
}

/// Derive a sibling `.redb` path for a legacy `SQLite` source path.
///
/// Replaces a `.db` extension with `.redb`, and appends `.redb` for paths without a `.db` extension
/// so dotted custom filenames do not collide.
fn derive_redb_sibling(legacy_path: &Path) -> PathBuf {
    if has_extension_ignore_ascii_case(legacy_path, "db") {
        legacy_path.with_extension("redb")
    } else {
        let mut raw = OsString::from(legacy_path.as_os_str());
        raw.push(".redb");
        PathBuf::from(raw)
    }
}

/// Return whether `path` has `expected` as its extension, ignoring ASCII case.
fn has_extension_ignore_ascii_case(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| extension.eq_ignore_ascii_case(expected))
}

/// Return whether `left` and `right` refer to the same existing file on disk.
fn paths_alias(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    cli_tools_common::paths_refer_to_same_file(left, right)
}

/// Return an existing sibling file named `filename` next to `destination`,
/// rejecting symlink or hardlink aliases to `destination` and skipping sibling `redb` files.
fn distinct_existing_sibling(destination: &Path, filename: &str) -> Result<Option<PathBuf>> {
    let Some(parent) = destination.parent() else {
        return Ok(None);
    };
    let candidate = parent.join(filename);
    if candidate == destination || !candidate.exists() {
        return Ok(None);
    }
    if paths_alias(destination, &candidate) {
        anyhow::bail!(
            "Refusing to open '{}' because legacy sibling '{}' aliases the redb destination",
            destination.display(),
            candidate.display()
        );
    }
    match inspect_database_file(&candidate)? {
        DatabaseFileFormat::Missing | DatabaseFileFormat::Redb => Ok(None),
        DatabaseFileFormat::Empty | DatabaseFileFormat::Sqlite | DatabaseFileFormat::Unknown => Ok(Some(candidate)),
    }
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
mod test_store_path_resolution {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    use tempfile::TempDir;

    use super::*;

    fn write_fake_sqlite(path: &Path) -> Vec<u8> {
        let mut bytes = Vec::from(*SQLITE_MAGIC);
        bytes.extend_from_slice(b"fixture-payload");
        fs::write(path, &bytes).unwrap();
        bytes
    }

    #[test]
    fn inspects_missing_empty_redb_sqlite_unknown_and_directory_paths() {
        let directory = TempDir::new().unwrap();
        let missing = directory.path().join("missing.redb");
        assert_eq!(inspect_database_file(&missing).unwrap(), DatabaseFileFormat::Missing);

        let empty = directory.path().join("empty.redb");
        fs::write(&empty, b"").unwrap();
        assert_eq!(inspect_database_file(&empty).unwrap(), DatabaseFileFormat::Empty);

        let redb_path = directory.path().join("store.redb");
        let _database = open_at(&redb_path).unwrap();
        assert_eq!(inspect_database_file(&redb_path).unwrap(), DatabaseFileFormat::Redb);

        let sqlite_path = directory.path().join("legacy.db");
        write_fake_sqlite(&sqlite_path);
        assert_eq!(inspect_database_file(&sqlite_path).unwrap(), DatabaseFileFormat::Sqlite);

        let unknown_path = directory.path().join("notes.db");
        fs::write(&unknown_path, b"not a database file").unwrap();
        assert_eq!(
            inspect_database_file(&unknown_path).unwrap(),
            DatabaseFileFormat::Unknown
        );

        assert!(inspect_database_file(directory.path()).is_err());
    }

    #[test]
    fn resolves_default_locations_with_legacy_siblings_and_custom_locations_without_unrelated_siblings() {
        let directory = TempDir::new().unwrap();
        let default_redb = directory.path().join("cli-tools.redb");
        let default_legacy = directory.path().join("cli-tools.db");
        let tool_legacy = directory.path().join("vconvert.db");
        write_fake_sqlite(&default_legacy);
        write_fake_sqlite(&tool_legacy);

        let resolved_default = resolve_unified_database_paths(&default_redb, &["vconvert.db"]).unwrap();
        assert_eq!(resolved_default.destination, default_redb);
        assert_eq!(
            resolved_default.legacy_sources,
            vec![default_legacy.clone(), tool_legacy.clone()]
        );
        assert!(!resolved_default.redirected_from_legacy);

        let redirected_default = resolve_unified_database_paths(&default_legacy, &["vconvert.db"]).unwrap();
        assert_eq!(redirected_default.destination, default_redb);
        assert_eq!(redirected_default.legacy_sources, vec![default_legacy, tool_legacy]);
        assert!(redirected_default.redirected_from_legacy);

        let custom_sqlite = directory.path().join("custom.db");
        write_fake_sqlite(&custom_sqlite);
        let custom_redb = directory.path().join("custom.redb");
        let resolved_custom_override = resolve_unified_database_paths(&custom_sqlite, &["vconvert.db"]).unwrap();
        assert_eq!(resolved_custom_override.destination, custom_redb);
        assert_eq!(resolved_custom_override.legacy_sources, vec![custom_sqlite.clone()]);
        assert!(resolved_custom_override.redirected_from_legacy);

        let resolved_custom_redb = resolve_unified_database_paths(&custom_redb, &["vconvert.db"]).unwrap();
        assert_eq!(resolved_custom_redb.destination, custom_redb);
        assert_eq!(resolved_custom_redb.legacy_sources, vec![custom_sqlite]);
        assert!(!resolved_custom_redb.redirected_from_legacy);

        let isolated_custom = directory.path().join("isolated.redb");
        let resolved_isolated = resolve_unified_database_paths(&isolated_custom, &["vconvert.db"]).unwrap();
        assert_eq!(resolved_isolated.destination, isolated_custom);
        assert_eq!(resolved_isolated.legacy_sources, Vec::<PathBuf>::new());
    }

    #[test]
    fn keeps_existing_redb_file_named_dot_db_as_destination() {
        let directory = TempDir::new().unwrap();
        let redb_named_db = directory.path().join("custom.db");
        let _database = open_at(&redb_named_db).unwrap();

        let resolved = resolve_unified_database_paths(&redb_named_db, &["vconvert.db"]).unwrap();
        assert_eq!(resolved.destination, redb_named_db);
        assert_eq!(resolved.legacy_sources, Vec::<PathBuf>::new());
        assert!(!resolved.redirected_from_legacy);
    }

    #[test]
    fn rejects_unknown_format_filename_disagreement_and_ambiguous_destination_without_modifying_files() {
        let directory = TempDir::new().unwrap();

        let unknown_path = directory.path().join("corrupt.db");
        let unknown_bytes = b"plain text content".to_vec();
        fs::write(&unknown_path, &unknown_bytes).unwrap();
        assert!(resolve_unified_database_paths(&unknown_path, &[]).is_err());
        assert!(open_at(&unknown_path).is_err());
        assert_eq!(fs::read(&unknown_path).unwrap(), unknown_bytes);

        let misnamed_sqlite = directory.path().join("wrong.redb");
        let misnamed_bytes = write_fake_sqlite(&misnamed_sqlite);
        assert!(resolve_unified_database_paths(&misnamed_sqlite, &[]).is_err());
        assert!(open_at(&misnamed_sqlite).is_err());
        assert_eq!(fs::read(&misnamed_sqlite).unwrap(), misnamed_bytes);

        let sqlite_source = directory.path().join("ambiguous.db");
        let source_bytes = write_fake_sqlite(&sqlite_source);
        let bad_destination = directory.path().join("ambiguous.redb");
        let bad_destination_bytes = b"not redb bytes".to_vec();
        fs::write(&bad_destination, &bad_destination_bytes).unwrap();
        assert!(resolve_unified_database_paths(&sqlite_source, &[]).is_err());
        assert_eq!(fs::read(&sqlite_source).unwrap(), source_bytes);
        assert_eq!(fs::read(&bad_destination).unwrap(), bad_destination_bytes);

        let empty_destination_source = directory.path().join("empty_dest.db");
        let empty_source_bytes = write_fake_sqlite(&empty_destination_source);
        let empty_destination = directory.path().join("empty_dest.redb");
        fs::write(&empty_destination, b"").unwrap();
        assert!(resolve_unified_database_paths(&empty_destination_source, &[]).is_err());
        assert_eq!(fs::read(&empty_destination_source).unwrap(), empty_source_bytes);
        assert_eq!(fs::read(&empty_destination).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn derives_distinct_redb_sibling_for_extensionless_and_dotted_sqlite_paths() {
        let directory = TempDir::new().unwrap();
        let extensionless = directory.path().join("legacy_store");
        write_fake_sqlite(&extensionless);
        let resolved_extensionless = resolve_unified_database_paths(&extensionless, &[]).unwrap();
        assert_eq!(
            resolved_extensionless.destination,
            directory.path().join("legacy_store.redb")
        );
        assert_eq!(resolved_extensionless.legacy_sources, vec![extensionless]);

        let dotted = directory.path().join("backup.v1");
        write_fake_sqlite(&dotted);
        let resolved_dotted = resolve_unified_database_paths(&dotted, &[]).unwrap();
        assert_eq!(resolved_dotted.destination, directory.path().join("backup.v1.redb"));
        assert_eq!(resolved_dotted.legacy_sources, vec![dotted]);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_alias_between_sqlite_source_and_redb_destination() {
        let directory = TempDir::new().unwrap();
        let sqlite_source = directory.path().join("aliased.db");
        let source_bytes = write_fake_sqlite(&sqlite_source);
        let redb_alias = directory.path().join("aliased.redb");
        symlink(&sqlite_source, &redb_alias).unwrap();

        assert!(resolve_unified_database_paths(&sqlite_source, &[]).is_err());
        assert!(resolve_unified_database_paths(&redb_alias, &[]).is_err());
        assert_eq!(fs::read(&sqlite_source).unwrap(), source_bytes);
    }

    #[test]
    fn repeat_opens_of_sqlite_override_reuse_created_redb_sibling_without_touching_sqlite() {
        let directory = TempDir::new().unwrap();
        let sqlite_source = directory.path().join("repeat.db");
        let source_bytes = write_fake_sqlite(&sqlite_source);
        let expected_redb = directory.path().join("repeat.redb");

        let first = resolve_unified_database_paths(&sqlite_source, &[]).unwrap();
        assert_eq!(first.destination, expected_redb);
        let _database = open_at(&first.destination).unwrap();
        assert!(expected_redb.is_file());

        let second = resolve_unified_database_paths(&sqlite_source, &[]).unwrap();
        assert_eq!(second.destination, expected_redb);
        assert!(second.redirected_from_legacy);
        assert!(open_read_only_at(&second.destination).unwrap().is_some());
        assert_eq!(fs::read(&sqlite_source).unwrap(), source_bytes);
    }
}

#[cfg(all(test, feature = "legacy-sqlite-import"))]
mod test_pending_component_migration {
    use tempfile::TempDir;

    use super::*;
    use crate::legacy_sqlite::rusqlite::Connection;

    #[test]
    fn distinguishes_pending_migration_when_redb_missing_or_partial() {
        let directory = TempDir::new().unwrap();
        let redb_path = directory.path().join(DATABASE_FILENAME);
        let legacy_path = directory.path().join(LEGACY_DATABASE_FILENAME);

        // No legacy SQLite file -> nothing pending.
        assert!(
            pending_unified_component_migration(&redb_path, &[], "dirmove_names", &["directory_names"])
                .unwrap()
                .is_none()
        );

        // Legacy SQLite has dirmove_names -> pending when redb does not exist, and redb is NOT created.
        let connection = Connection::open(&legacy_path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE schema_migrations (component TEXT PRIMARY KEY, version INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES ('dirmove_names', 1);
                 CREATE TABLE directory_names (normalized_name TEXT PRIMARY KEY, display_name TEXT NOT NULL);
                 INSERT INTO directory_names VALUES ('alpha', 'Alpha');",
            )
            .unwrap();
        drop(connection);

        let pending = pending_unified_component_migration(&redb_path, &[], "dirmove_names", &["directory_names"])
            .unwrap()
            .expect("dirmove_names should be pending before migration");
        assert!(!pending.destination_exists);
        assert_eq!(pending.destination, redb_path);
        assert_eq!(pending.legacy_sources, vec![legacy_path.clone()]);
        assert!(!redb_path.exists(), "read-only check must not create redb file");

        // Another component has no legacy state in cli-tools.db -> not pending.
        assert!(
            pending_unified_component_migration(&redb_path, &[], "visaparse", &["visa_statements", "visa_items"])
                .unwrap()
                .is_none()
        );

        // Another component creates cli-tools.redb -> dirmove_names is STILL pending (destination_exists == true).
        let database = open_at(&redb_path).unwrap();
        migrate_component(&database, "visaparse", 1, |_txn, _ver| Ok(())).unwrap();
        drop(database);

        let partial = pending_unified_component_migration(&redb_path, &[], "dirmove_names", &["directory_names"])
            .unwrap()
            .expect("dirmove_names must remain pending when another component created cli-tools.redb");
        assert!(partial.destination_exists);
        assert_eq!(partial.legacy_sources, vec![legacy_path]);

        // Once dirmove_names migrates, it is no longer pending.
        let database = open_at(&redb_path).unwrap();
        migrate_component(&database, "dirmove_names", 1, |_txn, _ver| Ok(())).unwrap();
        drop(database);

        assert!(
            pending_unified_component_migration(&redb_path, &[], "dirmove_names", &["directory_names"])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn pending_migration_format_message_and_inspect_errors_report_details() {
        let directory = tempfile::tempdir().unwrap();
        let redb_path = directory.path().join("cli-tools.redb");
        let legacy_path = directory.path().join("cli-tools.db");

        let info = PendingMigrationInfo {
            destination: redb_path.clone(),
            destination_exists: false,
            legacy_sources: vec![legacy_path.clone()],
        };
        let message = info.format_message("visaparse", "visaparse migrate");
        assert!(message.contains("visaparse"));
        assert!(message.contains("visaparse migrate"));
        assert!(message.contains(&legacy_path.display().to_string()));
        assert!(message.contains(&redb_path.display().to_string()));

        // Passing a directory path to inspect_database_file returns an error (not Missing).
        assert!(inspect_database_file(directory.path()).is_err());
        assert_eq!(
            inspect_database_file(&directory.path().join("missing.redb")).unwrap(),
            DatabaseFileFormat::Missing
        );
    }
}

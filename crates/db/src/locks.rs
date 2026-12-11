//! Cross-tool active file locks stored in `cli-tools.redb`.
//!
//! Coordinates concurrent executions of `vconvert` and sibling tools (`vres`, `thumbs`, `dirmove`, `dupefind`)
//! so two processes do not convert, move, rename, or delete the same file at the same time.
//! Locks carry an owner ID, process ID, host name, and sliding TTL lease refreshed by a background heartbeat thread.
//! Stale locks from crashed processes expire automatically via TTL or same-host PID liveness checks.

use std::collections::HashMap;
use std::env;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cli_tools_common::without_verbatim_prefix;
use redb::{Database, ReadableDatabase, ReadableTable, Table, TableDefinition};
use serde::{Deserialize, Serialize};
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError},
    System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
};

use crate::codec::{PostcardValue, StoredValue};
use crate::store;

/// Schema migration component name for `active_locks`.
const COMPONENT_NAME: &str = "core_locks";
/// Current schema version for `active_locks`.
const SCHEMA_VERSION: u64 = 1;
/// Default lock lease time-to-live in seconds.
pub const DEFAULT_LOCK_TTL_SECS: i64 = 120;
/// `redb` table mapping normalized lock paths to their [`LockInfo`] records.
const ACTIVE_LOCKS_TABLE: TableDefinition<&str, PostcardValue<LockInfo>> = TableDefinition::new("active_locks");
/// Process-wide sequence counter ensuring distinct owner IDs within one process.
static OWNER_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Metadata describing an active lock entry in `active_locks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockInfo {
    /// Canonicalized or normalized path protected by this lock.
    pub canonical_path: String,
    /// Unique owner identifier (`hostname:pid:sequence`).
    pub owner_id: String,
    /// Name of the CLI tool holding the lock.
    pub tool: String,
    /// Operation being performed (for example `"convert"`, `"remux"`, `"rename"`).
    pub operation: String,
    /// Operating system process ID of the lock holder.
    pub pid: u32,
    /// Host name of the machine holding the lock.
    pub hostname: String,
    /// Unix timestamp (seconds) when the lock was acquired.
    pub started_at: i64,
    /// Unix timestamp (seconds) of the last heartbeat refresh.
    pub heartbeat_at: i64,
    /// Unix timestamp (seconds) after which the lock is considered expired.
    pub expires_at: i64,
}

/// RAII guard holding one or more `active_locks` entries until dropped or explicitly released.
#[derive(Debug)]
pub struct FileLockGuard {
    database: Arc<Database>,
    owner_id: String,
    locked_paths: Vec<String>,
    stop: Arc<HeartbeatStop>,
    heartbeat_handle: Option<JoinHandle<()>>,
    released: bool,
}

/// Store for acquiring, inspecting, and releasing cross-tool locks in `cli-tools.redb`.
#[derive(Debug, Clone)]
pub struct ActiveLockStore {
    db_path: PathBuf,
    database: Arc<Database>,
    owner_id: String,
    tool: String,
    pid: u32,
    hostname: String,
    ttl_secs: i64,
    #[cfg(feature = "test-support")]
    injected_acquire_failure: Option<String>,
}

/// Result of acquiring several independent lock groups with [`ActiveLockStore::try_acquire_each`].
#[derive(Debug)]
pub struct BatchAcquire {
    /// Guard holding the entries of every acquired group until dropped or released.
    pub guard: FileLockGuard,
    /// One entry per requested group, in order: `None` when acquired,
    /// or the lock that blocked it, which may belong to an earlier group of the same call.
    pub holders: Vec<Option<LockInfo>>,
}

/// Summary of a live legacy worker discovered in a `SQLite` database before v15 cutover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveLegacyWorker {
    /// Legacy `SQLite` database file holding the live lease or claim.
    pub database_path: PathBuf,
    /// Table reporting the live worker (`"active_locks"` or `"pending_files"`).
    pub source_table: &'static str,
    /// File path protected by the legacy worker.
    pub path: String,
    /// Legacy owner identifier.
    pub owner_id: String,
    /// Tool holding the lease or claim.
    pub tool: String,
    /// Operating system process ID, when known.
    pub pid: Option<u32>,
    /// Host name of the worker, when known.
    pub hostname: Option<String>,
}

/// Shared state used to stop a guard's background heartbeat thread promptly on drop.
#[derive(Debug)]
struct HeartbeatStop {
    mutex: Mutex<bool>,
    condvar: Condvar,
}

/// Result of attempting to acquire a cross-tool lock set.
#[derive(Debug)]
pub enum AcquireOutcome {
    /// All requested paths were locked for this owner.
    Acquired(FileLockGuard),
    /// At least one requested path is already held by another live owner.
    AlreadyLocked(LockInfo),
}

/// Result of attempting to acquire a cross-tool lock set when locking may be intentionally disabled.
///
/// Distinct from `Err(...)`, which indicates that an active lock store failed to complete the transaction.
#[derive(Debug)]
pub enum OptionalAcquireOutcome {
    /// No lock store was configured, for example in dry-run mode or with `CLI_TOOLS_DB=""`.
    Disabled,
    /// All requested paths were locked for this owner.
    Acquired(FileLockGuard),
    /// At least one requested path is already held by another live owner.
    AlreadyLocked(LockInfo),
}

impl StoredValue for LockInfo {
    const TYPE_NAME: &'static str = "cli_tools_db::LockInfo";
}

impl FileLockGuard {
    /// Return the normalized path keys protected by this guard.
    #[must_use]
    pub fn locked_paths(&self) -> &[String] {
        &self.locked_paths
    }

    /// Release the locks immediately instead of waiting for `Drop`.
    pub fn release(mut self) {
        self.release_inner();
    }

    /// Stop the heartbeat thread and delete all lock entries owned by this guard.
    fn release_inner(&mut self) {
        if self.released {
            return;
        }
        self.released = true;

        if let Ok(mut stopped) = self.stop.mutex.lock() {
            *stopped = true;
            self.stop.condvar.notify_all();
        }
        if let Some(handle) = self.heartbeat_handle.take() {
            let _ = handle.join();
        }

        let _ = release_paths_in_database(&self.database, &self.owner_id, &self.locked_paths);
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

impl ActiveLockStore {
    /// Open the cross-tool lock store against the default `cli-tools.redb`.
    ///
    /// # Errors
    /// Returns an error if the database path cannot be resolved or initialized,
    /// or if a live legacy v14 worker is detected.
    pub fn open_default(tool: impl Into<String>) -> Result<Self> {
        let db_path = store::database_path()?;
        Self::open_at(db_path, tool)
    }

    /// Open the cross-tool lock store against the default `cli-tools.redb` when enabled.
    ///
    /// Returns `Ok(None)` only when the database is explicitly disabled (such as `CLI_TOOLS_DB=""`)
    /// or inside an unisolated workspace test without `CLI_TOOLS_DB`.
    /// Propagates errors for active legacy workers, corrupt files, or unreadable lock stores.
    ///
    /// # Errors
    /// Returns an error if the lock store cannot be opened or if a live legacy v14 worker is detected.
    pub fn open_default_optional(tool: impl Into<String>) -> Result<Option<Self>> {
        match store::optional_database_path()? {
            store::OptionalDatabasePath::Disabled => Ok(None),
            store::OptionalDatabasePath::Path(db_path) => Self::open_at(db_path, tool).map(Some),
        }
    }

    /// Open the cross-tool lock store against a specific database path.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or migrated,
    /// or if a live legacy v14 worker is detected in a legacy `SQLite` sibling.
    pub fn open_at(db_path: PathBuf, tool: impl Into<String>) -> Result<Self> {
        let resolved = store::resolve_unified_database_paths(&db_path, &["vconvert.db"])?;
        ensure_no_active_legacy_workers(&resolved.legacy_sources)?;
        let destination = if resolved.destination == db_path {
            db_path
        } else {
            resolved.destination
        };
        let database = store::open_at(&destination)?;
        ensure_schema(&database)?;

        let pid = std::process::id();
        let hostname = current_hostname();
        let seq = OWNER_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let owner_id = format!("{hostname}:{pid}:{seq}");

        Ok(Self {
            db_path: destination,
            database: Arc::new(database),
            owner_id,
            tool: tool.into(),
            pid,
            hostname,
            ttl_secs: DEFAULT_LOCK_TTL_SECS,
            #[cfg(feature = "test-support")]
            injected_acquire_failure: None,
        })
    }

    /// Override the lease TTL in seconds (useful in tests).
    #[must_use]
    pub const fn with_ttl_secs(mut self, ttl_secs: i64) -> Self {
        self.ttl_secs = if ttl_secs < 1 { 1 } else { ttl_secs };
        self
    }

    /// Force subsequent [`Self::try_acquire`] and [`Self::try_acquire_each`] calls to fail with `message`.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn with_injected_acquire_failure(mut self, message: impl Into<String>) -> Self {
        self.injected_acquire_failure = Some(message.into());
        self
    }

    /// Return the path to the backing database file.
    #[must_use]
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Return this store's unique owner identifier.
    #[must_use]
    pub fn owner_id(&self) -> &str {
        &self.owner_id
    }

    /// Atomically acquire locks on all `paths` for `operation`, or report the blocking lock.
    ///
    /// Expired locks and locks held by dead processes on the same host are pruned automatically.
    ///
    /// # Errors
    /// Returns an error if the database transaction fails.
    pub fn try_acquire(&self, paths: &[PathBuf], operation: &str) -> Result<AcquireOutcome> {
        #[cfg(feature = "test-support")]
        if let Some(ref message) = self.injected_acquire_failure {
            anyhow::bail!("{message}");
        }

        let normalized_paths = normalize_unique_lock_paths(paths);
        if normalized_paths.is_empty() {
            return Ok(AcquireOutcome::Acquired(self.guard_for(Vec::new())));
        }

        let write_txn = self
            .database
            .begin_write()
            .context("Failed to begin active lock write transaction")?;
        let now = unix_now_secs();
        let expires_at = now.saturating_add(self.ttl_secs);

        let blocking = {
            let mut table = write_txn
                .open_table(ACTIVE_LOCKS_TABLE)
                .context("Failed to open active_locks table")?;
            prune_stale_locks(&mut table, now, &self.hostname, self.pid, is_process_alive)?;

            // A path held by another guard of this same store is locked too.
            // Guards release their rows by owner and path, so granting it twice would let one release unlock the other.
            let mut existing_holder = None;
            for key in &normalized_paths {
                if let Some(existing) = table.get(key.as_str()).context("Failed to query active_locks")? {
                    existing_holder = Some(existing.value());
                    break;
                }
            }

            if existing_holder.is_none() {
                for key in &normalized_paths {
                    let info = self.build_lock_info(key, operation, now, expires_at);
                    table
                        .insert(key.as_str(), &info)
                        .with_context(|| format!("Failed to acquire active lock for {key}"))?;
                }
            }
            existing_holder
        };

        write_txn.commit().context("Failed to commit active lock transaction")?;

        if let Some(existing) = blocking {
            return Ok(AcquireOutcome::AlreadyLocked(existing));
        }
        Ok(AcquireOutcome::Acquired(self.guard_for(normalized_paths)))
    }

    /// Acquire each group of `paths_per_group` independently for `operation` in one transaction.
    ///
    /// A group is acquired only when none of its paths is locked,
    /// including by an earlier group of the same call, so two groups never share a lock entry.
    /// The one returned guard holds every acquired entry, with one heartbeat thread.
    /// One [`Self::try_acquire`] call per group would run a separate write transaction,
    /// prune stale locks, and start a heartbeat thread for each group.
    ///
    /// # Errors
    /// Returns an error if the database transaction fails. No group is acquired then.
    pub fn try_acquire_each(&self, paths_per_group: &[Vec<PathBuf>], operation: &str) -> Result<BatchAcquire> {
        #[cfg(feature = "test-support")]
        if let Some(ref message) = self.injected_acquire_failure {
            anyhow::bail!("{message}");
        }

        let groups: Vec<Vec<String>> = paths_per_group
            .iter()
            .map(|paths| normalize_unique_lock_paths(paths))
            .collect();
        if groups.iter().all(Vec::is_empty) {
            return Ok(BatchAcquire {
                guard: self.guard_for(Vec::new()),
                holders: vec![None; groups.len()],
            });
        }

        let write_txn = self
            .database
            .begin_write()
            .context("Failed to begin batch active lock write transaction")?;
        let now = unix_now_secs();
        let expires_at = now.saturating_add(self.ttl_secs);

        let mut holders = Vec::with_capacity(groups.len());
        let mut acquired_keys = Vec::new();
        {
            let mut table = write_txn
                .open_table(ACTIVE_LOCKS_TABLE)
                .context("Failed to open active_locks table")?;
            prune_stale_locks(&mut table, now, &self.hostname, self.pid, is_process_alive)?;

            for keys in groups {
                let mut holder = None;
                for key in &keys {
                    if let Some(existing) = table.get(key.as_str()).context("Failed to query active_locks")? {
                        holder = Some(existing.value());
                        break;
                    }
                }
                if holder.is_none() {
                    for key in &keys {
                        let info = self.build_lock_info(key, operation, now, expires_at);
                        table
                            .insert(key.as_str(), &info)
                            .with_context(|| format!("Failed to acquire active lock for {key}"))?;
                    }
                    acquired_keys.extend(keys);
                }
                holders.push(holder);
            }
        }

        write_txn.commit().context("Failed to commit active lock acquisition")?;

        Ok(BatchAcquire {
            guard: self.guard_for(acquired_keys),
            holders,
        })
    }

    /// Check whether `path` is currently locked by a live owner other than this store.
    ///
    /// # Errors
    /// Returns an error if the database query fails.
    pub fn is_locked_by_other(&self, path: &Path) -> Result<Option<LockInfo>> {
        self.is_any_locked_by_other(&[path.to_path_buf()])
    }

    /// Check whether any path in `paths` is currently locked by a live owner other than this store.
    ///
    /// # Errors
    /// Returns an error if the database query fails.
    pub fn is_any_locked_by_other(&self, paths: &[PathBuf]) -> Result<Option<LockInfo>> {
        let keys = normalize_unique_lock_paths(paths);
        if keys.is_empty() {
            return Ok(None);
        }

        let read_txn = self
            .database
            .begin_read()
            .context("Failed to begin read transaction for lock lookup")?;
        let Some(table) = store::open_table_if_exists(&read_txn, ACTIVE_LOCKS_TABLE)? else {
            return Ok(None);
        };

        let now = unix_now_secs();
        for key in &keys {
            if let Some(guard) = table.get(key.as_str()).context("Failed to query active_locks")? {
                let info = guard.value();
                if info.owner_id != self.owner_id && is_lock_live(&info, now, &self.hostname) {
                    return Ok(Some(info));
                }
            }
        }
        Ok(None)
    }

    /// Release every lock entry currently owned by this store (useful in signal handlers).
    ///
    /// # Errors
    /// Returns an error if the database delete fails.
    pub fn release_all_owned(&self) -> Result<usize> {
        release_owner_in_database(&self.database, &self.owner_id)
    }

    /// List all currently live locks in the database.
    ///
    /// # Errors
    /// Returns an error if querying the database fails.
    pub fn list_live_locks(&self) -> Result<Vec<LockInfo>> {
        let read_txn = self
            .database
            .begin_read()
            .context("Failed to begin read transaction for listing locks")?;
        let Some(table) = store::open_table_if_exists(&read_txn, ACTIVE_LOCKS_TABLE)? else {
            return Ok(Vec::new());
        };
        let now = unix_now_secs();
        let mut locks = Vec::new();
        for entry in table.iter().context("Failed to iterate active_locks")? {
            let (_key, value) = entry.context("Failed to read active_locks entry")?;
            let info = value.value();
            if is_lock_live(&info, now, &self.hostname) {
                locks.push(info);
            }
        }
        locks.sort_by_key(|info| info.started_at);
        Ok(locks)
    }

    /// Construct a [`LockInfo`] owned by this store for `key`.
    fn build_lock_info(&self, key: &str, operation: &str, now: i64, expires_at: i64) -> LockInfo {
        LockInfo {
            canonical_path: key.to_string(),
            owner_id: self.owner_id.clone(),
            tool: self.tool.clone(),
            operation: operation.to_string(),
            pid: self.pid,
            hostname: self.hostname.clone(),
            started_at: now,
            heartbeat_at: now,
            expires_at,
        }
    }

    /// Guard holding the committed entries of `locked_paths`, with a heartbeat thread when there are any.
    fn guard_for(&self, locked_paths: Vec<String>) -> FileLockGuard {
        if locked_paths.is_empty() {
            return FileLockGuard {
                database: Arc::clone(&self.database),
                owner_id: self.owner_id.clone(),
                locked_paths,
                stop: Arc::new(HeartbeatStop {
                    mutex: Mutex::new(true),
                    condvar: Condvar::new(),
                }),
                heartbeat_handle: None,
                released: true,
            };
        }
        let stop = Arc::new(HeartbeatStop {
            mutex: Mutex::new(false),
            condvar: Condvar::new(),
        });
        let heartbeat_handle = spawn_heartbeat(
            Arc::clone(&self.database),
            self.owner_id.clone(),
            locked_paths.clone(),
            self.ttl_secs,
            Arc::clone(&stop),
        );
        FileLockGuard {
            database: Arc::clone(&self.database),
            owner_id: self.owner_id.clone(),
            locked_paths,
            stop,
            heartbeat_handle: Some(heartbeat_handle),
            released: false,
        }
    }
}

/// Inspect legacy `SQLite` databases for any live v14 `active_locks` leases or `pending_files` claims.
///
/// Expired entries and dead same-host PIDs are ignored.
/// Live local workers and unexpired remote-host leases or claims are returned so callers can refuse unsafe cutover.
///
/// # Errors
/// Returns an error if an existing legacy `SQLite` file cannot be inspected or read.
#[cfg_attr(
    not(feature = "legacy-sqlite-import"),
    expect(
        clippy::missing_const_for_fn,
        reason = "inspects SQLite files at runtime when legacy-sqlite-import is enabled"
    )
)]
pub fn find_active_legacy_workers(legacy_paths: &[PathBuf]) -> Result<Vec<ActiveLegacyWorker>> {
    #[cfg(feature = "legacy-sqlite-import")]
    {
        let now = unix_now_secs();
        let hostname = current_hostname();
        find_active_legacy_workers_at(legacy_paths, now, &hostname, is_process_alive)
    }
    #[cfg(not(feature = "legacy-sqlite-import"))]
    {
        let _ = legacy_paths;
        Ok(Vec::new())
    }
}

/// Refuse to proceed when any legacy `SQLite` database holds a live v14 lock or pending-file claim.
///
/// # Errors
/// Returns an actionable error listing active legacy workers or any failure inspecting a legacy `SQLite` store.
pub fn ensure_no_active_legacy_workers(legacy_paths: &[PathBuf]) -> Result<()> {
    let active = find_active_legacy_workers(legacy_paths)?;
    if active.is_empty() {
        return Ok(());
    }
    let summary = active
        .iter()
        .take(5)
        .map(format_active_legacy_worker)
        .collect::<Vec<_>>()
        .join(", ");
    let extra = active.len().saturating_sub(5);
    let suffix = if extra > 0 {
        format!(" and {extra} more")
    } else {
        String::new()
    };
    anyhow::bail!(
        "Refusing to proceed while legacy v14 worker(s) are active ({summary}{suffix}). \
         Stop all running v14 cli-tools processes and wait for active jobs to finish before running v15."
    );
}

/// Ensure the `active_locks` table exists in `database`.
///
/// # Errors
/// Returns an error if the migration fails.
pub fn ensure_schema(database: &Database) -> Result<()> {
    store::migrate_component(
        database,
        COMPONENT_NAME,
        SCHEMA_VERSION,
        |write_txn, current_version| {
            if current_version < 1 {
                let _table = write_txn
                    .open_table(ACTIVE_LOCKS_TABLE)
                    .context("Failed to create active_locks table")?;
            }
            Ok(())
        },
    )
}

/// Release every active lock owned by `owner_id` in the database at `db_path`.
///
/// Intended for signal or forced-exit cleanup handlers that only hold the database path and owner ID.
///
/// # Errors
/// Returns an error if the database cannot be opened or updated.
pub fn release_owner_in_db(db_path: &Path, owner_id: &str) -> Result<usize> {
    let resolved = store::resolve_unified_database_paths(db_path, &[])?;
    if !resolved.destination.is_file() {
        return Ok(0);
    }
    let database = store::open_at(&resolved.destination)?;
    release_owner_in_database(&database, owner_id)
}

/// Check whether `path` is currently locked by any live process in the default `cli-tools.redb`.
///
/// Intended for read-mostly or lightweight callers that only want to skip actively locked files
/// without holding a long-lived `ActiveLockStore`.
#[must_use]
pub fn is_path_locked_in_default_db(path: &Path) -> Option<LockInfo> {
    let db_path = store::database_path().ok()?;
    let resolved = store::resolve_unified_database_paths(&db_path, &[]).ok()?;
    let database = store::open_read_only_at(&resolved.destination).ok()??;
    let read_txn = database.begin_read().ok()?;
    let table = store::open_table_if_exists(&read_txn, ACTIVE_LOCKS_TABLE).ok()??;
    let key = normalize_lock_path(path);
    let info = table.get(key.as_str()).ok()??.value();
    let now = unix_now_secs();
    let hostname = current_hostname();
    is_lock_live(&info, now, &hostname).then_some(info)
}

/// Return whether operating system process `pid` appears to be alive on the local machine.
#[must_use]
pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(pid_i32) = i32::try_from(pid) else {
            return false;
        };
        // SAFETY: `kill(pid, 0)` performs existence and permission checks without delivering a signal.
        #[expect(unsafe_code, reason = "checking process liveness with kill signal 0")]
        let result = unsafe { libc::kill(pid_i32, 0) };
        if result == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        const STILL_ACTIVE: u32 = 259;

        // SAFETY: `OpenProcess` and `GetExitCodeProcess` read process state and `CloseHandle` releases the handle.
        #[expect(unsafe_code, reason = "checking process liveness through the Win32 API")]
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                // A process the caller may not query, such as one of another user, still exists.
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &raw mut exit_code) != 0;
            let _ = CloseHandle(handle);
            ok && exit_code == STILL_ACTIVE
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        true
    }
}

/// Normalize a file path into a stable canonical lock key, even when the target does not exist yet.
///
/// Relative paths are resolved against the current working directory first.
/// The deepest existing ancestor is canonicalized to resolve symbolic links,
/// remaining `.` and `..` segments are collapsed lexically,
/// case is folded on Windows and macOS,
/// and non-UTF-8 bytes are percent-encoded losslessly so distinct paths never collide.
#[must_use]
pub fn normalize_lock_path(path: &Path) -> String {
    let current_dir = env::current_dir().ok();
    normalize_lock_path_with_cwd(path, current_dir.as_deref())
}

/// Attempt to acquire locks on `paths` when an active lock store is present.
///
/// Returns [`OptionalAcquireOutcome::Disabled`] only when `store` is `None`.
/// Propagates database transaction failures as `Err` so callers never mistake a store error for disabled locking.
///
/// # Errors
/// Returns an error if `store` is `Some` and the lock transaction fails.
pub fn try_acquire_optional(
    store: Option<&ActiveLockStore>,
    paths: &[PathBuf],
    operation: &str,
) -> Result<OptionalAcquireOutcome> {
    let Some(store) = store else {
        return Ok(OptionalAcquireOutcome::Disabled);
    };
    match store.try_acquire(paths, operation)? {
        AcquireOutcome::Acquired(guard) => Ok(OptionalAcquireOutcome::Acquired(guard)),
        AcquireOutcome::AlreadyLocked(holder) => Ok(OptionalAcquireOutcome::AlreadyLocked(holder)),
    }
}

/// Normalize `path` into a stable lock key using `current_dir` to resolve relative paths.
fn normalize_lock_path_with_cwd(path: &Path, current_dir: Option<&Path>) -> String {
    if path.as_os_str().is_empty() {
        return String::new();
    }

    let resolved = if path.is_relative() {
        current_dir.map_or_else(|| path.to_path_buf(), |cwd| cwd.join(path))
    } else {
        path.to_path_buf()
    };

    let mut components = resolved.components();
    let mut remaining_reversed = Vec::new();
    let mut canonical_base: Option<PathBuf> = None;

    loop {
        let candidate = components.as_path();
        if !candidate.as_os_str().is_empty()
            && let Ok(canonical) = canonicalize_for_lock_key(candidate)
        {
            canonical_base = Some(canonical);
            break;
        }
        let Some(component) = components.next_back() else {
            break;
        };
        remaining_reversed.push(component);
    }

    let mut normalized = canonical_base.unwrap_or_default();
    let mut saw_parent_dir = false;
    for component in remaining_reversed.into_iter().rev() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                pop_lexical_component(&mut normalized);
                saw_parent_dir = true;
            }
            Component::Normal(name) => {
                normalized.push(name);
                if saw_parent_dir && let Ok(re_canonicalized) = canonicalize_for_lock_key(&normalized) {
                    normalized = re_canonicalized;
                }
            }
        }
    }

    encode_lock_key(&normalized)
}

/// Canonicalize `path` into the plain form that lock keys are built from.
///
/// On Windows a canonical path of 260 characters or more keeps its `\\?\` prefix.
/// A missing path is built from a shorter existing ancestor and has no prefix,
/// so the prefix is removed to give a path the same key before and after it exists.
fn canonicalize_for_lock_key(path: &Path) -> std::io::Result<PathBuf> {
    dunce::canonicalize(path).map(|canonical| without_verbatim_prefix(&canonical))
}

/// Pop one lexical path segment for `..` without crossing a filesystem root or collapsing leading `..`.
fn pop_lexical_component(path: &mut PathBuf) {
    match path.components().next_back() {
        Some(Component::Normal(_)) => {
            path.pop();
        }
        Some(Component::RootDir | Component::Prefix(_)) => {}
        Some(Component::ParentDir) | None => {
            path.push(Component::ParentDir.as_os_str());
        }
        Some(Component::CurDir) => {
            path.pop();
            path.push(Component::ParentDir.as_os_str());
        }
    }
}

/// Encode a normalized path into an injective `String` lock key, folding case on Windows and macOS.
fn encode_lock_key(path: &Path) -> String {
    let fold_case = cfg!(any(windows, target_os = "macos"));
    encode_os_str_lossless(path.as_os_str(), fold_case)
}

/// Losslessly encode an [`OsStr`] as UTF-8, escaping `%` as `%%` and invalid UTF-8 bytes as `%XX`.
fn encode_os_str_lossless(value: &OsStr, fold_case: bool) -> String {
    let bytes = value.as_encoded_bytes();
    let mut encoded = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for character in chunk.valid().chars() {
            if character == '%' {
                encoded.push_str("%%");
            } else if fold_case {
                for lower in character.to_lowercase() {
                    encoded.push(lower);
                }
            } else {
                encoded.push(character);
            }
        }
        for &byte in chunk.invalid() {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// Normalize and deduplicate a list of paths into stable lock keys.
fn normalize_unique_lock_paths(paths: &[PathBuf]) -> Vec<String> {
    let mut keys = Vec::with_capacity(paths.len());
    for path in paths {
        let key = normalize_lock_path(path);
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// Spawn the background heartbeat refresher thread for a lock guard.
fn spawn_heartbeat(
    database: Arc<Database>,
    owner_id: String,
    locked_paths: Vec<String>,
    ttl_secs: i64,
    stop: Arc<HeartbeatStop>,
) -> JoinHandle<()> {
    let interval_secs = u64::try_from((ttl_secs / 4).max(1)).unwrap_or(1);
    let interval = Duration::from_secs(interval_secs);

    thread::spawn(move || {
        let Ok(mut stopped) = stop.mutex.lock() else {
            return;
        };
        while !*stopped {
            let wait_result = stop.condvar.wait_timeout(stopped, interval);
            match wait_result {
                Ok((guard, _)) => {
                    stopped = guard;
                    if *stopped {
                        break;
                    }
                }
                Err(_) => break,
            }
            drop(stopped);
            let _ = refresh_heartbeat(&database, &owner_id, &locked_paths, ttl_secs);
            stopped = match stop.mutex.lock() {
                Ok(guard) => guard,
                Err(_) => break,
            };
        }
    })
}

/// Extend `heartbeat_at` and `expires_at` for all lock entries held by `owner_id`.
fn refresh_heartbeat(database: &Database, owner_id: &str, locked_paths: &[String], ttl_secs: i64) -> Result<()> {
    if locked_paths.is_empty() {
        return Ok(());
    }
    let write_txn = database
        .begin_write()
        .context("Failed to begin heartbeat transaction")?;
    let now = unix_now_secs();
    let expires_at = now.saturating_add(ttl_secs);
    {
        let mut table = write_txn
            .open_table(ACTIVE_LOCKS_TABLE)
            .context("Failed to open active_locks table for heartbeat")?;
        for key in locked_paths {
            let updated = table
                .get(key.as_str())
                .context("Failed to read lock for heartbeat")?
                .map(|guard| guard.value())
                .filter(|info| info.owner_id == owner_id)
                .map(|mut info| {
                    info.heartbeat_at = now;
                    info.expires_at = expires_at;
                    info
                });
            if let Some(info) = updated {
                table
                    .insert(key.as_str(), &info)
                    .context("Failed to refresh active lock heartbeat")?;
            }
        }
    }
    write_txn.commit().context("Failed to commit heartbeat refresh")?;
    Ok(())
}

/// Format one [`ActiveLegacyWorker`] entry for diagnostic error messages.
fn format_active_legacy_worker(worker: &ActiveLegacyWorker) -> String {
    let process_detail = match (worker.pid, worker.hostname.as_deref()) {
        (Some(pid), Some(host)) => format!("pid {pid} on {host}"),
        (Some(pid), None) => format!("pid {pid}"),
        (None, Some(host)) => format!("host {host}"),
        (None, None) => format!("owner {}", worker.owner_id),
    };
    format!(
        "{} ({}, {}, path '{}', db '{}')",
        worker.tool,
        worker.source_table,
        process_detail,
        worker.path,
        worker.database_path.display()
    )
}

/// Inspect legacy `SQLite` files for live leases and pending claims using caller-supplied clock and liveness check.
#[cfg(feature = "legacy-sqlite-import")]
fn find_active_legacy_workers_at<F>(
    legacy_paths: &[PathBuf],
    now: i64,
    current_host: &str,
    mut check_pid: F,
) -> Result<Vec<ActiveLegacyWorker>>
where
    F: FnMut(u32) -> bool,
{
    let mut active = Vec::new();
    for legacy_path in legacy_paths {
        match store::inspect_database_file(legacy_path)? {
            store::DatabaseFileFormat::Sqlite => {}
            store::DatabaseFileFormat::Missing
            | store::DatabaseFileFormat::Empty
            | store::DatabaseFileFormat::Redb
            | store::DatabaseFileFormat::Unknown => continue,
        }
        let Some(connection) = crate::legacy_sqlite::open_legacy_read_only(legacy_path)? else {
            continue;
        };
        collect_legacy_active_locks(legacy_path, &connection, now, current_host, &mut check_pid, &mut active)?;
        collect_legacy_pending_claims(legacy_path, &connection, now, current_host, &mut check_pid, &mut active)?;
    }
    Ok(active)
}

/// Collect live `active_locks` rows from a legacy `SQLite` database connection.
#[cfg(feature = "legacy-sqlite-import")]
fn collect_legacy_active_locks<F>(
    legacy_path: &Path,
    connection: &crate::legacy_sqlite::rusqlite::Connection,
    now: i64,
    current_host: &str,
    check_pid: &mut F,
    active: &mut Vec<ActiveLegacyWorker>,
) -> Result<()>
where
    F: FnMut(u32) -> bool,
{
    if !crate::legacy_sqlite::table_exists(connection, "active_locks")? {
        return Ok(());
    }
    let mut statement = connection
        .prepare(
            "SELECT canonical_path, owner_id, tool, pid, hostname, expires_at \
             FROM active_locks",
        )
        .with_context(|| format!("Failed to inspect legacy active_locks in {}", legacy_path.display()))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let canonical_path: String = row.get(0)?;
        let owner_id: String = row.get(1)?;
        let tool: String = row.get(2)?;
        let pid_raw: i64 = row.get(3)?;
        let hostname: String = row.get(4)?;
        let expires_at: i64 = row.get(5)?;

        if expires_at <= now {
            continue;
        }
        let pid = u32::try_from(pid_raw).unwrap_or(0);
        if hostname == current_host && !check_pid(pid) {
            continue;
        }
        active.push(ActiveLegacyWorker {
            database_path: legacy_path.to_path_buf(),
            source_table: "active_locks",
            path: canonical_path,
            owner_id,
            tool,
            pid: Some(pid),
            hostname: Some(hostname),
        });
    }
    Ok(())
}

/// Collect live `pending_files` claims from a legacy `SQLite` database connection.
#[cfg(feature = "legacy-sqlite-import")]
fn collect_legacy_pending_claims<F>(
    legacy_path: &Path,
    connection: &crate::legacy_sqlite::rusqlite::Connection,
    now: i64,
    current_host: &str,
    check_pid: &mut F,
    active: &mut Vec<ActiveLegacyWorker>,
) -> Result<()>
where
    F: FnMut(u32) -> bool,
{
    if !crate::legacy_sqlite::table_exists(connection, "pending_files")?
        || !crate::legacy_sqlite::column_exists(connection, "pending_files", "claimed_by")?
        || !crate::legacy_sqlite::column_exists(connection, "pending_files", "claimed_at")?
    {
        return Ok(());
    }
    let mut statement = connection
        .prepare(
            "SELECT full_path, claimed_by, claimed_at \
             FROM pending_files \
             WHERE claimed_by IS NOT NULL AND claimed_by != ''",
        )
        .with_context(|| {
            format!(
                "Failed to inspect legacy pending_files claims in {}",
                legacy_path.display()
            )
        })?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let full_path: String = row.get(0)?;
        let owner_id: String = row.get(1)?;
        let claimed_at: Option<i64> = row.get(2)?;

        let Some(timestamp) = claimed_at else {
            continue;
        };
        if timestamp.saturating_add(DEFAULT_LOCK_TTL_SECS) <= now {
            continue;
        }

        let (hostname, pid) = match parse_owner_host_and_pid(&owner_id) {
            Some((host, parsed_pid)) => {
                if host == current_host && !check_pid(parsed_pid) {
                    continue;
                }
                (Some(host.to_string()), Some(parsed_pid))
            }
            None => (None, None),
        };

        active.push(ActiveLegacyWorker {
            database_path: legacy_path.to_path_buf(),
            source_table: "pending_files",
            path: full_path,
            owner_id,
            tool: "vconvert".to_string(),
            pid,
            hostname,
        });
    }
    Ok(())
}

/// Parse an owner identifier formatted as `hostname:pid:sequence` into `(hostname, pid)`.
#[cfg(feature = "legacy-sqlite-import")]
fn parse_owner_host_and_pid(owner_id: &str) -> Option<(&str, u32)> {
    let (host_and_pid, seq) = owner_id.rsplit_once(':')?;
    if seq.parse::<u64>().is_err() {
        return None;
    }
    let (hostname, pid_text) = host_and_pid.rsplit_once(':')?;
    if hostname.is_empty() {
        return None;
    }
    let pid = pid_text.parse::<u32>().ok()?;
    Some((hostname, pid))
}

/// Delete the specified locked paths owned by `owner_id`.
fn release_paths_in_database(database: &Database, owner_id: &str, locked_paths: &[String]) -> Result<()> {
    if locked_paths.is_empty() {
        return Ok(());
    }
    let write_txn = database
        .begin_write()
        .context("Failed to begin active lock release transaction")?;
    {
        let mut table = write_txn
            .open_table(ACTIVE_LOCKS_TABLE)
            .context("Failed to open active_locks table for release")?;
        for key in locked_paths {
            let owned = table
                .get(key.as_str())
                .context("Failed to inspect active lock during release")?
                .is_some_and(|guard| guard.value().owner_id == owner_id);
            if owned {
                table
                    .remove(key.as_str())
                    .context("Failed to remove active lock during release")?;
            }
        }
    }
    write_txn.commit().context("Failed to commit active lock release")?;
    Ok(())
}

/// Delete every entry owned by `owner_id` inside `database`.
fn release_owner_in_database(database: &Database, owner_id: &str) -> Result<usize> {
    let write_txn = database
        .begin_write()
        .context("Failed to begin owner lock cleanup transaction")?;
    let deleted = {
        let mut table = write_txn
            .open_table(ACTIVE_LOCKS_TABLE)
            .context("Failed to open active_locks table")?;
        let mut keys_to_remove = Vec::new();
        for entry in table.iter().context("Failed to iterate active_locks")? {
            let (key, value) = entry.context("Failed to read active_locks entry")?;
            if value.value().owner_id == owner_id {
                keys_to_remove.push(key.value().to_string());
            }
        }
        let count = keys_to_remove.len();
        for key in &keys_to_remove {
            table.remove(key.as_str()).context("Failed to remove owned lock")?;
        }
        count
    };
    write_txn.commit().context("Failed to commit active lock release")?;
    Ok(deleted)
}

/// Prune expired locks and locks whose same-host process ID is no longer alive.
///
/// Entries of `own_pid` belong to the running process and are never checked.
/// Every other process ID on this host is checked once with `is_alive`, however many entries it holds.
fn prune_stale_locks(
    table: &mut Table<'_, &str, PostcardValue<LockInfo>>,
    now: i64,
    local_hostname: &str,
    own_pid: u32,
    is_alive: impl Fn(u32) -> bool,
) -> Result<()> {
    let mut keys_to_delete = Vec::new();
    let mut pid_liveness: HashMap<u32, bool> = HashMap::new();

    for entry in table.iter().context("Failed to scan active_locks for stale entries")? {
        let (key, value) = entry.context("Failed to read active_locks entry")?;
        let info = value.value();
        if info.expires_at <= now {
            keys_to_delete.push(key.value().to_string());
            continue;
        }
        if info.hostname == local_hostname && info.pid != own_pid {
            let alive = *pid_liveness.entry(info.pid).or_insert_with(|| is_alive(info.pid));
            if !alive {
                keys_to_delete.push(key.value().to_string());
            }
        }
    }

    for key in &keys_to_delete {
        table
            .remove(key.as_str())
            .context("Failed to delete stale active lock")?;
    }
    Ok(())
}

/// Return whether `info` has not expired and, on the local host, belongs to a live PID.
fn is_lock_live(info: &LockInfo, now: i64, local_hostname: &str) -> bool {
    if info.expires_at <= now {
        return false;
    }
    if info.hostname == local_hostname {
        return is_process_alive(info.pid);
    }
    true
}

/// Current Unix timestamp in seconds.
fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
}

/// Best-effort local host name without adding extra crate dependencies.
fn current_hostname() -> String {
    hostname_from(|name| env::var(name).ok())
}

/// Pick the host name from the environment variables that `lookup` reads.
///
/// Windows sets `COMPUTERNAME` for every process, while `HOSTNAME` exists only in shells such as Git Bash.
/// Reading `COMPUTERNAME` first there gives a tool the same owner host from every shell,
/// which the stale lock check relies on to recognize the locks of this machine.
fn hostname_from(lookup: impl Fn(&str) -> Option<String>) -> String {
    let variables: [&str; 2] = if cfg!(windows) {
        ["COMPUTERNAME", "HOSTNAME"]
    } else {
        ["HOSTNAME", "COMPUTERNAME"]
    };
    variables
        .into_iter()
        .filter_map(lookup)
        .find(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "localhost".to_string())
}

#[cfg(test)]
mod test_process_liveness {
    use super::*;

    #[test]
    fn current_process_is_alive() {
        assert!(is_process_alive(std::process::id()));
    }

    #[test]
    fn pid_zero_is_never_alive() {
        assert!(!is_process_alive(0));
    }

    #[test]
    fn exited_child_process_is_not_alive() {
        #[cfg(windows)]
        let mut command = std::process::Command::new("cmd");
        #[cfg(windows)]
        command.args(["/C", "exit 0"]);
        #[cfg(not(windows))]
        let mut command = std::process::Command::new("true");
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        drop(child);
        assert!(!is_process_alive(pid));
    }

    #[cfg(windows)]
    #[test]
    fn protected_system_process_counts_as_alive() {
        // The System process always runs as PID 4 and denies queries from user processes.
        assert!(is_process_alive(4));
    }
}

#[cfg(test)]
mod test_active_locks {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn acquires_blocks_second_owner_and_releases_on_drop() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("cli-tools.redb");
        let file = dir.path().join("video.mp4");
        std::fs::write(&file, b"video").unwrap();

        let owner_one = ActiveLockStore::open_at(db_path.clone(), "vconvert").unwrap();
        let owner_two = ActiveLockStore::open_at(db_path, "vres").unwrap();

        let guard = match owner_one.try_acquire(std::slice::from_ref(&file), "convert").unwrap() {
            AcquireOutcome::Acquired(guard) => guard,
            AcquireOutcome::AlreadyLocked(info) => panic!("unexpected lock: {info:?}"),
        };

        let blocked = owner_two.is_locked_by_other(&file).unwrap();
        assert!(blocked.is_some());
        assert_eq!(blocked.unwrap().tool, "vconvert");

        let second_attempt = owner_two.try_acquire(std::slice::from_ref(&file), "rename").unwrap();
        assert!(matches!(second_attempt, AcquireOutcome::AlreadyLocked(_)));

        drop(guard);

        assert!(owner_two.is_locked_by_other(&file).unwrap().is_none());
        let acquired_after = owner_two.try_acquire(&[file], "rename").unwrap();
        assert!(matches!(acquired_after, AcquireOutcome::Acquired(_)));
    }

    #[test]
    fn guards_of_one_store_exclude_each_other() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("cli-tools.redb");
        let shared = dir.path().join("shared.mp4");
        let other = dir.path().join("other.jpg");
        std::fs::write(&shared, b"video").unwrap();
        let store = ActiveLockStore::open_at(db_path.clone(), "thumbs").unwrap();
        let other_tool = ActiveLockStore::open_at(db_path, "vres").unwrap();

        let first = match store.try_acquire(std::slice::from_ref(&shared), "thumbnail").unwrap() {
            AcquireOutcome::Acquired(guard) => guard,
            AcquireOutcome::AlreadyLocked(info) => panic!("unexpected lock: {info:?}"),
        };
        let second = store.try_acquire(&[shared.clone(), other], "thumbnail").unwrap();
        assert!(
            matches!(second, AcquireOutcome::AlreadyLocked(_)),
            "a second overlapping guard of the same store must not be granted"
        );
        drop(second);

        assert!(other_tool.is_locked_by_other(&shared).unwrap().is_some());
        drop(first);
        assert!(other_tool.is_locked_by_other(&shared).unwrap().is_none());
    }

    #[test]
    fn reclaims_stale_expired_and_dead_pid_locks() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("cli-tools.redb");
        let file = dir.path().join("clip.mkv");
        std::fs::write(&file, b"clip").unwrap();

        let store = ActiveLockStore::open_at(db_path.clone(), "vconvert").unwrap();
        let key = normalize_lock_path(&file);

        // Insert a stale lock whose PID cannot exist and whose TTL has expired.
        let database = store::open_at(&db_path).unwrap();
        let write_txn = database.begin_write().unwrap();
        {
            let mut table = write_txn.open_table(ACTIVE_LOCKS_TABLE).unwrap();
            table
                .insert(
                    key.as_str(),
                    &LockInfo {
                        canonical_path: key.clone(),
                        owner_id: "dead:999999:1".to_string(),
                        tool: "vconvert".to_string(),
                        operation: "convert".to_string(),
                        pid: 999_999,
                        hostname: current_hostname(),
                        started_at: 1,
                        heartbeat_at: 1,
                        expires_at: 2,
                    },
                )
                .unwrap();
        }
        write_txn.commit().unwrap();
        drop(database);

        assert!(store.is_locked_by_other(&file).unwrap().is_none());
        let outcome = store.try_acquire(&[file], "convert").unwrap();
        assert!(matches!(outcome, AcquireOutcome::Acquired(_)));
    }

    #[test]
    fn multi_threaded_workers_acquire_disjoint_locks_safely() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("cli-tools.redb");
        let file = dir.path().join("shared.mkv");
        std::fs::write(&file, b"data").unwrap();

        // Initialize schema once before concurrent workers race.
        let _init = ActiveLockStore::open_at(db_path.clone(), "init").unwrap();

        // Every worker holds its outcome until all workers have tried,
        // so a slow worker cannot acquire the lock after the winner has released it.
        let worker_count = 8;
        let all_attempted = Arc::new(std::sync::Barrier::new(worker_count));
        let acquired_count = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::new();
        for _ in 0..worker_count {
            let db_clone = db_path.clone();
            let file_clone = file.clone();
            let counter = Arc::clone(&acquired_count);
            let barrier = Arc::clone(&all_attempted);
            handles.push(thread::spawn(move || {
                let store = ActiveLockStore::open_at(db_clone, "vconvert").unwrap();
                let outcome = store.try_acquire(&[file_clone], "convert").unwrap();
                if matches!(outcome, AcquireOutcome::Acquired(_)) {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                barrier.wait();
                drop(outcome);
            }));
        }

        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(acquired_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn release_owner_in_db_clears_active_locks_for_owner() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("cli-tools.redb");
        let file = dir.path().join("video.mp4");
        std::fs::write(&file, b"data").unwrap();

        let store = ActiveLockStore::open_at(db_path.clone(), "vconvert").unwrap();
        let guard = match store.try_acquire(std::slice::from_ref(&file), "convert").unwrap() {
            AcquireOutcome::Acquired(guard) => guard,
            AcquireOutcome::AlreadyLocked(info) => panic!("unexpected lock: {info:?}"),
        };
        let released = release_owner_in_db(&db_path, store.owner_id()).unwrap();
        assert_eq!(released, 1);
        assert_eq!(store.list_live_locks().unwrap(), [] as [LockInfo; 0]);
        drop(guard);
    }
}

#[cfg(test)]
mod test_lock_path_normalization {
    #[cfg(unix)]
    use std::ffi::OsStr;
    #[cfg(windows)]
    use std::ffi::OsString;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;
    #[cfg(windows)]
    use std::os::windows::ffi::OsStringExt;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn bare_and_dot_relative_paths_match_absolute_lock_key() {
        let cwd = env::current_dir().unwrap();
        let bare = Path::new("uncreated_cli_tools_lock_test.mp4");
        let dot_relative = Path::new("./uncreated_cli_tools_lock_test.mp4");
        let nested_relative = Path::new("missing_dir/../uncreated_cli_tools_lock_test.mp4");
        let absolute = cwd.join("uncreated_cli_tools_lock_test.mp4");

        let bare_key = normalize_lock_path(bare);
        assert_eq!(bare_key, normalize_lock_path(dot_relative));
        assert_eq!(bare_key, normalize_lock_path(nested_relative));
        assert_eq!(bare_key, normalize_lock_path(&absolute));

        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("cli-tools.redb");
        let owner_one = ActiveLockStore::open_at(db_path.clone(), "vconvert").unwrap();
        let owner_two = ActiveLockStore::open_at(db_path, "vres").unwrap();

        let guard = match owner_one.try_acquire(&[bare.to_path_buf()], "convert").unwrap() {
            AcquireOutcome::Acquired(guard) => guard,
            AcquireOutcome::AlreadyLocked(info) => panic!("unexpected lock: {info:?}"),
        };

        assert!(owner_two.is_locked_by_other(dot_relative).unwrap().is_some());
        assert!(owner_two.is_locked_by_other(&absolute).unwrap().is_some());
        drop(guard);
    }

    #[test]
    fn multi_level_uncreated_paths_resolve_ancestors_and_dot_segments() {
        let dir = TempDir::new().unwrap();
        let real_dir = dir.path().join("real_output");
        std::fs::create_dir(&real_dir).unwrap();

        let direct = real_dir.join("season_01/episodes/out.mp4");
        let with_dots = real_dir.join("season_01/./draft/../episodes/out.mp4");
        assert_eq!(normalize_lock_path(&direct), normalize_lock_path(&with_dots));

        #[cfg(unix)]
        {
            let link_dir = dir.path().join("linked_output");
            std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
            let via_symlink = link_dir.join("season_01/episodes/out.mp4");
            let via_parent_traversal = dir.path().join("uncreated/../linked_output/season_01/episodes/out.mp4");
            assert_eq!(normalize_lock_path(&via_symlink), normalize_lock_path(&direct));
            assert_eq!(normalize_lock_path(&via_parent_traversal), normalize_lock_path(&direct));
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn case_folding_matches_across_uncreated_and_created_paths() {
        let dir = TempDir::new().unwrap();
        let upper_uncreated = dir.path().join("SubDir/Movie.X265.MP4");
        let lower_uncreated = dir.path().join("subdir/movie.x265.mp4");
        assert_eq!(
            normalize_lock_path(&upper_uncreated),
            normalize_lock_path(&lower_uncreated)
        );

        let db_path = dir.path().join("cli-tools.redb");
        let converter = ActiveLockStore::open_at(db_path.clone(), "vconvert").unwrap();
        let scanner = ActiveLockStore::open_at(db_path, "vres").unwrap();

        let target = dir.path().join("Movie.X265.MP4");
        let guard = match converter.try_acquire(std::slice::from_ref(&target), "convert").unwrap() {
            AcquireOutcome::Acquired(guard) => guard,
            AcquireOutcome::AlreadyLocked(info) => panic!("unexpected lock: {info:?}"),
        };

        std::fs::write(&target, b"encoding").unwrap();
        assert!(scanner.is_locked_by_other(&target).unwrap().is_some());
        assert!(
            scanner
                .is_locked_by_other(&dir.path().join("movie.x265.mp4"))
                .unwrap()
                .is_some()
        );
        drop(guard);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_encode_distinct_lock_keys() {
        let dir = TempDir::new().unwrap();
        let first = dir.path().join(OsStr::from_bytes(b"clip_\xff.mp4"));
        let second = dir.path().join(OsStr::from_bytes(b"clip_\xfe.mp4"));
        let literal_percent = dir.path().join("clip_%FF.mp4");

        let first_key = normalize_lock_path(&first);
        let second_key = normalize_lock_path(&second);
        let percent_key = normalize_lock_path(&literal_percent);
        assert_ne!(first_key, second_key);
        assert_ne!(first_key, percent_key);
        assert_ne!(second_key, percent_key);

        let db_path = dir.path().join("cli-tools.redb");
        let owner_one = ActiveLockStore::open_at(db_path.clone(), "vconvert").unwrap();
        let owner_two = ActiveLockStore::open_at(db_path, "vres").unwrap();

        let guard = match owner_one.try_acquire(&[first], "convert").unwrap() {
            AcquireOutcome::Acquired(guard) => guard,
            AcquireOutcome::AlreadyLocked(info) => panic!("unexpected lock: {info:?}"),
        };
        assert!(owner_two.is_locked_by_other(&second).unwrap().is_none());
        assert!(owner_two.is_locked_by_other(&literal_percent).unwrap().is_none());
        drop(guard);
    }

    #[cfg(windows)]
    #[test]
    fn non_utf8_wide_paths_encode_distinct_lock_keys() {
        let dir = TempDir::new().unwrap();
        let make_wide = |surrogate: u16| {
            let mut units: Vec<u16> = "clip_".encode_utf16().collect();
            units.push(surrogate);
            units.extend(".mp4".encode_utf16());
            dir.path().join(OsString::from_wide(&units))
        };
        let first = make_wide(0xD800);
        let second = make_wide(0xDC00);
        let literal_percent = dir.path().join("clip_%ED%A0%80.mp4");

        let first_key = normalize_lock_path(&first);
        let second_key = normalize_lock_path(&second);
        let percent_key = normalize_lock_path(&literal_percent);
        assert_ne!(first_key, second_key);
        assert_ne!(first_key, percent_key);
        assert_ne!(second_key, percent_key);
    }

    #[test]
    fn empty_path_and_custom_cwd_normalize_cleanly() {
        assert_eq!(normalize_lock_path(Path::new("")), "");

        let dir = TempDir::new().unwrap();
        let relative = Path::new("sub/../out.mp4");
        let absolute = dir.path().join("out.mp4");
        assert_eq!(
            normalize_lock_path_with_cwd(relative, Some(dir.path())),
            normalize_lock_path(&absolute)
        );
    }
}

#[cfg(test)]
mod test_locks_mutation_gaps {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn guard_paths_explicit_release_ttl_clamping_live_listing_and_release_all() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("locks.redb");
        let file_a = dir.path().join("a.mp4");
        let file_b = dir.path().join("b.mp4");

        let clamped_zero = ActiveLockStore::open_at(db_path.clone(), "tool")
            .unwrap()
            .with_ttl_secs(0);
        assert_eq!(clamped_zero.ttl_secs, 1);
        let clamped_one = ActiveLockStore::open_at(db_path.clone(), "tool")
            .unwrap()
            .with_ttl_secs(1);
        assert_eq!(clamped_one.ttl_secs, 1);
        let store = ActiveLockStore::open_at(db_path, "tool").unwrap().with_ttl_secs(60);
        assert_eq!(store.ttl_secs, 60);

        let AcquireOutcome::Acquired(guard) = store.try_acquire(&[file_a.clone(), file_b.clone()], "convert").unwrap()
        else {
            panic!("expected lock acquisition");
        };
        assert_eq!(guard.locked_paths().len(), 2);
        assert_eq!(store.list_live_locks().unwrap().len(), 2);

        // Explicit release drops entries immediately before Drop runs.
        guard.release();
        assert_eq!(store.list_live_locks().unwrap().len(), 0);

        // Reacquire two locks and release them via `release_all_owned`.
        let AcquireOutcome::Acquired(guard_two) = store.try_acquire(&[file_a, file_b], "convert").unwrap() else {
            panic!("expected second lock acquisition");
        };
        assert_eq!(store.release_all_owned().unwrap(), 2);
        assert_eq!(store.list_live_locks().unwrap().len(), 0);
        drop(guard_two);
    }

    #[test]
    fn heartbeat_refresh_remote_host_liveness_and_time_helpers_work() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("hb.redb");
        let target = dir.path().join("clip.mp4");

        assert!(unix_now_secs() > 1_700_000_000);
        let host = current_hostname();
        assert_ne!(host, "");

        let store = ActiveLockStore::open_at(db_path, "tool").unwrap().with_ttl_secs(10);
        let AcquireOutcome::Acquired(guard) = store.try_acquire(std::slice::from_ref(&target), "convert").unwrap()
        else {
            panic!("expected lock");
        };
        let key = normalize_lock_path(&target);
        let old_now = unix_now_secs() - 500;
        let write_txn = store.database.begin_write().unwrap();
        {
            let mut table = write_txn.open_table(ACTIVE_LOCKS_TABLE).unwrap();
            let mut info = table.get(key.as_str()).unwrap().unwrap().value();
            info.heartbeat_at = old_now;
            info.expires_at = old_now + 10;
            table.insert(key.as_str(), &info).unwrap();
        }
        write_txn.commit().unwrap();

        refresh_heartbeat(&store.database, store.owner_id(), guard.locked_paths(), 120).unwrap();
        let read_txn = store.database.begin_read().unwrap();
        let table = read_txn.open_table(ACTIVE_LOCKS_TABLE).unwrap();
        let refreshed = table.get(key.as_str()).unwrap().unwrap().value();
        assert!(refreshed.expires_at > unix_now_secs());
        drop(table);
        drop(read_txn);
        drop(guard);

        // A lock owned by another host stays live while unexpired even if its PID is dead locally.
        let remote = LockInfo {
            canonical_path: key,
            owner_id: "remote-owner".to_string(),
            tool: "vconvert".to_string(),
            operation: "convert".to_string(),
            pid: u32::MAX,
            hostname: format!("{host}-other"),
            started_at: unix_now_secs(),
            heartbeat_at: unix_now_secs(),
            expires_at: unix_now_secs() + 60,
        };
        assert!(is_lock_live(&remote, unix_now_secs(), &host));
    }
}

#[cfg(test)]
mod test_batch_locks {
    use std::cell::RefCell;

    use tempfile::TempDir;

    use super::*;

    /// Insert an unexpired lock entry for `pid` on this host that no store owns.
    fn insert_foreign_entry(database: &Database, key: &str, pid: u32) {
        let write_txn = database.begin_write().unwrap();
        {
            let mut table = write_txn.open_table(ACTIVE_LOCKS_TABLE).unwrap();
            table
                .insert(
                    key,
                    &LockInfo {
                        canonical_path: key.to_string(),
                        owner_id: "other".to_string(),
                        tool: "vconvert".to_string(),
                        operation: "convert".to_string(),
                        pid,
                        hostname: current_hostname(),
                        started_at: 1,
                        heartbeat_at: 1,
                        expires_at: unix_now_secs() + 600,
                    },
                )
                .unwrap();
        }
        write_txn.commit().unwrap();
    }

    /// Lock keys stored in `database`, sorted.
    fn stored_keys(database: &Database) -> Vec<String> {
        let read_txn = database.begin_read().unwrap();
        let table = read_txn.open_table(ACTIVE_LOCKS_TABLE).unwrap();
        let mut keys: Vec<String> = table
            .iter()
            .unwrap()
            .map(|entry| entry.unwrap().0.value().to_string())
            .collect();
        keys.sort();
        keys
    }

    #[test]
    fn batch_acquires_free_groups_and_reports_locked_ones() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("cli-tools.redb");
        let [first, busy, last, target] =
            ["first.mkv", "busy.mkv", "last.mkv", "target.mkv"].map(|name| dir.path().join(name));
        let other_tool = ActiveLockStore::open_at(db_path.clone(), "vconvert").unwrap();
        let AcquireOutcome::Acquired(other_guard) =
            other_tool.try_acquire(std::slice::from_ref(&busy), "convert").unwrap()
        else {
            panic!("the other tool should lock the busy file");
        };
        let store = ActiveLockStore::open_at(db_path, "dirmove").unwrap();

        let batch = store
            .try_acquire_each(
                &[
                    vec![first.clone(), target.clone()],
                    vec![busy.clone()],
                    vec![last.clone()],
                    vec![target.clone()],
                    Vec::new(),
                ],
                "move",
            )
            .unwrap();

        let holder_tools: Vec<Option<&str>> = batch
            .holders
            .iter()
            .map(|holder| holder.as_ref().map(|info| info.tool.as_str()))
            .collect();
        assert_eq!(holder_tools, [None, Some("vconvert"), None, Some("dirmove"), None]);
        assert_eq!(batch.guard.locked_paths().len(), 3);
        for path in [&first, &target, &last] {
            assert!(other_tool.is_locked_by_other(path).unwrap().is_some());
        }

        drop(batch);
        for path in [&first, &target, &last] {
            assert!(other_tool.is_locked_by_other(path).unwrap().is_none());
        }
        assert!(store.is_locked_by_other(&busy).unwrap().is_some());
        drop(other_guard);
    }

    #[test]
    fn batch_of_empty_groups_acquires_nothing() {
        let dir = TempDir::new().unwrap();
        let store = ActiveLockStore::open_at(dir.path().join("cli-tools.redb"), "dirmove").unwrap();

        let batch = store.try_acquire_each(&[Vec::new(), Vec::new()], "move").unwrap();

        assert_eq!(batch.holders.len(), 2);
        assert!(batch.holders.iter().all(Option::is_none));
        assert_eq!(batch.guard.locked_paths(), [] as [String; 0]);
        assert_eq!(
            store.try_acquire_each(&[], "move").unwrap().holders,
            [] as [Option<LockInfo>; 0]
        );
    }

    #[test]
    fn pruning_checks_each_other_process_once_and_never_the_own_process() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("cli-tools.redb");
        let store = ActiveLockStore::open_at(db_path, "dirmove").unwrap();
        let own_pid = std::process::id();
        for (key, pid) in [
            ("own-a", own_pid),
            ("own-b", own_pid),
            ("dead-a", 777_777),
            ("dead-b", 777_777),
            ("alive", 888_888),
        ] {
            insert_foreign_entry(&store.database, key, pid);
        }
        let checked = RefCell::new(Vec::new());

        let write_txn = store.database.begin_write().unwrap();
        {
            let mut table = write_txn.open_table(ACTIVE_LOCKS_TABLE).unwrap();
            prune_stale_locks(&mut table, unix_now_secs(), &current_hostname(), own_pid, |pid| {
                checked.borrow_mut().push(pid);
                pid == 888_888
            })
            .unwrap();
        }
        write_txn.commit().unwrap();

        let mut checked = checked.into_inner();
        checked.sort_unstable();
        assert_eq!(checked, [777_777, 888_888]);
        assert_eq!(stored_keys(&store.database), ["alive", "own-a", "own-b"]);
    }
}

#[cfg(all(test, feature = "legacy-sqlite-import"))]
mod test_quiescent_cutover {
    use tempfile::TempDir;

    use super::*;
    use crate::legacy_sqlite::rusqlite::{Connection, params};

    fn create_legacy_locks_db(path: &Path) -> Connection {
        let connection = Connection::open(path).expect("open legacy sqlite db");
        connection
            .execute_batch(
                r"
                CREATE TABLE active_locks (
                    canonical_path TEXT PRIMARY KEY,
                    owner_id TEXT NOT NULL,
                    tool TEXT NOT NULL,
                    operation TEXT NOT NULL,
                    pid INTEGER NOT NULL,
                    hostname TEXT NOT NULL,
                    started_at INTEGER NOT NULL,
                    heartbeat_at INTEGER NOT NULL,
                    expires_at INTEGER NOT NULL
                );
                ",
            )
            .expect("create active_locks table");
        connection
    }

    #[test]
    fn refuses_lock_store_open_when_legacy_sqlite_has_live_local_lock() {
        let dir = TempDir::new().unwrap();
        let legacy_path = dir.path().join("cli-tools.db");
        let redb_path = dir.path().join("cli-tools.redb");
        let now = unix_now_secs();
        let pid = std::process::id();
        let host = current_hostname();

        let connection = create_legacy_locks_db(&legacy_path);
        connection
            .execute(
                "INSERT INTO active_locks VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    "/videos/movie.mkv",
                    format!("{host}:{pid}:1"),
                    "vconvert",
                    "convert",
                    i64::from(pid),
                    host,
                    now,
                    now,
                    now + 120
                ],
            )
            .unwrap();
        drop(connection);

        let error = ActiveLockStore::open_at(redb_path, "dirmove")
            .expect_err("live legacy SQLite lock must block v15 lock store open");
        assert!(
            error.to_string().contains("legacy"),
            "error should explain active legacy worker: {error:#}"
        );
    }

    #[test]
    fn distinguishes_live_local_live_remote_expired_and_dead_pid_legacy_locks() {
        let dir = TempDir::new().unwrap();
        let legacy_path = dir.path().join("cli-tools.db");
        let now = 1_700_000_000_i64;
        let current_host = "workstation";
        let live_pid = 4242_u32;
        let dead_pid = 9999_u32;

        let connection = create_legacy_locks_db(&legacy_path);
        for (path, owner, tool, pid, host, expires_at) in [
            (
                "/locks/live-local.mkv",
                format!("{current_host}:{live_pid}:1"),
                "vconvert",
                live_pid,
                current_host,
                now + 60,
            ),
            (
                "/locks/live-remote.mkv",
                "other-host:1234:2".to_string(),
                "dirmove",
                1234,
                "other-host",
                now + 60,
            ),
            (
                "/locks/expired.mkv",
                format!("{current_host}:{live_pid}:3"),
                "vres",
                live_pid,
                current_host,
                now - 10,
            ),
            (
                "/locks/dead-pid.mkv",
                format!("{current_host}:{dead_pid}:4"),
                "thumbs",
                dead_pid,
                current_host,
                now + 60,
            ),
        ] {
            connection
                .execute(
                    "INSERT INTO active_locks VALUES (?1, ?2, ?3, 'work', ?4, ?5, ?6, ?6, ?7)",
                    params![path, owner, tool, i64::from(pid), host, now, expires_at],
                )
                .unwrap();
        }
        drop(connection);

        let workers = find_active_legacy_workers_at(&[legacy_path], now, current_host, |pid| pid == live_pid).unwrap();
        let mut paths: Vec<&str> = workers.iter().map(|worker| worker.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, ["/locks/live-local.mkv", "/locks/live-remote.mkv"]);
    }

    #[test]
    fn distinguishes_live_local_live_remote_expired_dead_pid_and_custom_legacy_pending_claims() {
        let dir = TempDir::new().unwrap();
        let legacy_path = dir.path().join("cli-tools.db");
        let now = 1_700_000_000_i64;
        let current_host = "workstation";
        let live_pid = 4242_u32;
        let dead_pid = 9999_u32;

        let connection = Connection::open(&legacy_path).unwrap();
        connection
            .execute_batch(
                r"
                CREATE TABLE pending_files (
                    id INTEGER PRIMARY KEY,
                    full_path TEXT NOT NULL UNIQUE,
                    claimed_by TEXT,
                    claimed_at INTEGER
                );
                ",
            )
            .unwrap();
        for (path, owner, claimed_at) in [
            (
                "/claims/live-local.mkv",
                format!("{current_host}:{live_pid}:5"),
                now - 10,
            ),
            ("/claims/live-remote.mkv", "remote-box:77:1".to_string(), now - 10),
            (
                "/claims/expired.mkv",
                format!("{current_host}:{live_pid}:6"),
                now - DEFAULT_LOCK_TTL_SECS - 1,
            ),
            ("/claims/dead-pid.mkv", format!("{current_host}:{dead_pid}:7"), now - 10),
            ("/claims/custom-owner.mkv", "worker-alpha".to_string(), now - 10),
        ] {
            connection
                .execute(
                    "INSERT INTO pending_files (full_path, claimed_by, claimed_at) VALUES (?1, ?2, ?3)",
                    params![path, owner, claimed_at],
                )
                .unwrap();
        }
        drop(connection);

        let workers = find_active_legacy_workers_at(&[legacy_path], now, current_host, |pid| pid == live_pid).unwrap();
        let mut paths: Vec<&str> = workers.iter().map(|worker| worker.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            [
                "/claims/custom-owner.mkv",
                "/claims/live-local.mkv",
                "/claims/live-remote.mkv",
            ]
        );
    }

    #[test]
    fn allows_lock_store_open_when_legacy_sqlite_has_only_expired_or_dead_entries() {
        let dir = TempDir::new().unwrap();
        let legacy_path = dir.path().join("cli-tools.db");
        let redb_path = dir.path().join("cli-tools.redb");
        let now = unix_now_secs();
        let host = current_hostname();

        let connection = create_legacy_locks_db(&legacy_path);
        connection
            .execute(
                "INSERT INTO active_locks VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    "/videos/stale.mkv",
                    format!("{host}:99999999:1"),
                    "vconvert",
                    "convert",
                    99_999_999_i64,
                    host,
                    now - 500,
                    now - 500,
                    now - 100
                ],
            )
            .unwrap();
        drop(connection);

        let store = ActiveLockStore::open_at(redb_path, "dirmove").unwrap();
        assert_eq!(store.tool, "dirmove");
    }
}

#[cfg(test)]
mod test_lease_timing_after_writer_wait {
    use std::sync::mpsc;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn try_acquire_try_acquire_each_and_heartbeat_stamp_leases_after_writer_wait() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("contended.redb");
        let store = Arc::new(ActiveLockStore::open_at(db_path, "vconvert").unwrap().with_ttl_secs(2));
        let path_one = dir.path().join("one.mkv");
        let path_two = dir.path().join("two.mkv");

        // 1. Contended try_acquire: wait exceeds ttl_secs (2s), yet acquired lease must start AFTER writer release.
        let held_write = store.database.begin_write().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let worker_store = Arc::clone(&store);
        let worker_path = path_one.clone();
        let handle = thread::spawn(move || {
            started_tx.send(()).unwrap();
            worker_store
                .try_acquire(std::slice::from_ref(&worker_path), "convert")
                .unwrap()
        });
        started_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(2100));
        let released_at = unix_now_secs();
        held_write.commit().unwrap();

        let AcquireOutcome::Acquired(guard_one) = handle.join().unwrap() else {
            panic!("expected lock acquisition after writer release");
        };
        let key_one = normalize_lock_path(&path_one);
        let info_one = {
            let read_txn = store.database.begin_read().unwrap();
            let table = read_txn.open_table(ACTIVE_LOCKS_TABLE).unwrap();
            table.get(key_one.as_str()).unwrap().unwrap().value()
        };
        assert!(
            info_one.started_at >= released_at,
            "try_acquire must stamp started_at after writer wait: started_at={} released_at={}",
            info_one.started_at,
            released_at
        );
        assert_eq!(info_one.expires_at, info_one.started_at + 2);
        assert!(info_one.expires_at > unix_now_secs());

        // 2. Contended try_acquire_each: stamp after writer release.
        let held_write = store.database.begin_write().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let worker_store = Arc::clone(&store);
        let worker_path = path_two.clone();
        let handle = thread::spawn(move || {
            started_tx.send(()).unwrap();
            worker_store.try_acquire_each(&[vec![worker_path]], "move").unwrap()
        });
        started_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(2100));
        let released_at = unix_now_secs();
        held_write.commit().unwrap();

        let batch = handle.join().unwrap();
        let key_two = normalize_lock_path(&path_two);
        let info_two = {
            let read_txn = store.database.begin_read().unwrap();
            let table = read_txn.open_table(ACTIVE_LOCKS_TABLE).unwrap();
            table.get(key_two.as_str()).unwrap().unwrap().value()
        };
        assert!(
            info_two.started_at >= released_at,
            "try_acquire_each must stamp started_at after writer wait: started_at={} released_at={}",
            info_two.started_at,
            released_at
        );
        assert_eq!(info_two.expires_at, info_two.started_at + 2);

        // 3. Contended refresh_heartbeat: stamp heartbeat_at and expires_at after writer release.
        let held_write = store.database.begin_write().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let worker_db = Arc::clone(&store.database);
        let owner = store.owner_id().to_owned();
        let locked = vec![key_two.clone()];
        let handle = thread::spawn(move || {
            started_tx.send(()).unwrap();
            refresh_heartbeat(&worker_db, &owner, &locked, 2).unwrap();
        });
        started_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(2100));
        let released_at = unix_now_secs();
        held_write.commit().unwrap();
        handle.join().unwrap();

        let refreshed = {
            let read_txn = store.database.begin_read().unwrap();
            let table = read_txn.open_table(ACTIVE_LOCKS_TABLE).unwrap();
            table.get(key_two.as_str()).unwrap().unwrap().value()
        };
        assert!(
            refreshed.heartbeat_at >= released_at,
            "refresh_heartbeat must stamp heartbeat_at after writer wait: heartbeat_at={} released_at={}",
            refreshed.heartbeat_at,
            released_at
        );
        assert_eq!(refreshed.expires_at, refreshed.heartbeat_at + 2);

        drop(batch);
        drop(guard_one);
    }

    #[test]
    fn format_active_legacy_worker_includes_source_pid_host_and_details() {
        let worker = ActiveLegacyWorker {
            database_path: PathBuf::from("/tmp/cli-tools.db"),
            source_table: "active_locks",
            tool: "vconvert".to_string(),
            path: "/media/movie.mkv".to_string(),
            owner_id: "owner-42".to_string(),
            pid: Some(4242),
            hostname: Some("workstation".to_string()),
        };
        let formatted = format_active_legacy_worker(&worker);
        assert!(formatted.contains("active_locks"));
        assert!(formatted.contains("vconvert"));
        assert!(formatted.contains("4242"));
        assert!(formatted.contains("workstation"));
        assert!(formatted.contains("/media/movie.mkv"));
        assert!(formatted.contains("/tmp/cli-tools.db"));
    }
}

#[cfg(test)]
#[cfg(windows)]
mod test_windows_lock_keys {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    /// Windows keeps the verbatim form of a canonical path from this length on.
    const LEGACY_PATH_LIMIT: usize = 260;

    /// A file path under `root` that is longer than the legacy limit, with no single name over 255 characters.
    fn long_file_path(root: &Path) -> PathBuf {
        let mut directory = root.to_path_buf();
        while directory.as_os_str().len() <= LEGACY_PATH_LIMIT {
            directory.push("a_directory_name_that_makes_the_path_long");
        }
        directory.join("file.bin")
    }

    #[test]
    fn a_long_path_has_the_same_key_before_and_after_it_exists() {
        let temp = TempDir::new().unwrap();
        let file = long_file_path(temp.path());
        let key_while_missing = normalize_lock_path(&file);

        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let key_with_parent = normalize_lock_path(&file);
        fs::write(&file, b"data").unwrap();
        let key_when_present = normalize_lock_path(&file);

        assert_eq!(key_with_parent, key_while_missing);
        assert_eq!(key_when_present, key_while_missing);
        assert!(!key_when_present.starts_with(r"\\?\"), "{key_when_present}");
    }

    #[test]
    fn a_verbatim_path_has_the_key_of_its_plain_form() {
        let temp = TempDir::new().unwrap();
        let file = temp.path().join("file.bin");
        fs::write(&file, b"data").unwrap();
        let missing = temp.path().join("missing").join("file.bin");

        assert_eq!(
            normalize_lock_path(&cli_tools_common::with_verbatim_prefix(&file)),
            normalize_lock_path(&file)
        );
        assert_eq!(
            normalize_lock_path(&cli_tools_common::with_verbatim_prefix(&missing)),
            normalize_lock_path(&missing)
        );
    }

    #[test]
    fn a_lock_on_a_long_path_excludes_a_second_acquire_made_before_and_after_the_file_exists() {
        let temp = TempDir::new().unwrap();
        let database_path = temp.path().join("cli-tools.redb");
        let first_owner = ActiveLockStore::open_at(database_path.clone(), "vconvert").unwrap();
        let second_owner = ActiveLockStore::open_at(database_path, "vres").unwrap();
        let file = long_file_path(temp.path());

        let AcquireOutcome::Acquired(guard) = first_owner.try_acquire(std::slice::from_ref(&file), "first").unwrap()
        else {
            panic!("the first acquire should succeed");
        };
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"data").unwrap();

        let second = second_owner.try_acquire(std::slice::from_ref(&file), "second").unwrap();

        assert!(
            matches!(second, AcquireOutcome::AlreadyLocked(_)),
            "the file was created while it was locked, and the lock must still hold"
        );
        drop(guard);
    }
}

#[cfg(test)]
mod test_hostname {
    use super::*;

    /// Look `name` up in a fixed list of environment variables.
    fn lookup_in(variables: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            variables
                .iter()
                .find(|(variable, _)| *variable == name)
                .map(|(_, value)| (*value).to_string())
        }
    }

    #[test]
    fn prefers_the_variable_the_platform_always_sets() {
        let hostname = hostname_from(lookup_in(&[("HOSTNAME", "shell-name"), ("COMPUTERNAME", "MACHINE")]));

        let expected = if cfg!(windows) { "MACHINE" } else { "shell-name" };
        assert_eq!(hostname, expected);
    }

    #[test]
    fn falls_back_to_the_other_variable_and_then_to_localhost() {
        assert_eq!(hostname_from(lookup_in(&[("HOSTNAME", "shell-name")])), "shell-name");
        assert_eq!(hostname_from(lookup_in(&[("COMPUTERNAME", "MACHINE")])), "MACHINE");
        assert_eq!(
            hostname_from(lookup_in(&[("HOSTNAME", "  "), ("COMPUTERNAME", "")])),
            "localhost"
        );
        assert_eq!(hostname_from(lookup_in(&[])), "localhost");
    }

    #[test]
    fn skips_a_blank_preferred_variable() {
        let hostname = hostname_from(lookup_in(&[("HOSTNAME", " "), ("COMPUTERNAME", " ")]));
        assert_eq!(hostname, "localhost");

        let preferred_blank = if cfg!(windows) {
            lookup_in(&[("COMPUTERNAME", ""), ("HOSTNAME", "shell-name")])
        } else {
            lookup_in(&[("HOSTNAME", ""), ("COMPUTERNAME", "shell-name")])
        };
        assert_eq!(hostname_from(preferred_blank), "shell-name");
    }
}

//! Cross-tool active file locks stored in `cli-tools.db`.
//!
//! Coordinates concurrent executions of `vconvert` and sibling tools (`vres`, `thumbs`, `dirmove`, `dupefind`)
//! so two processes do not convert, move, rename, or delete the same file at the same time.
//! Locks carry an owner ID, process ID, host name, and sliding TTL lease refreshed by a background heartbeat thread.
//! Stale locks from crashed processes expire automatically via TTL or same-host PID liveness checks.

use std::env;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError},
    System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
};

use crate::sqlite;

/// Schema migration component name for `active_locks`.
const COMPONENT_NAME: &str = "core_locks";
/// Current schema version for `active_locks`.
const SCHEMA_VERSION: i64 = 1;
/// Default lock lease time-to-live in seconds.
pub const DEFAULT_LOCK_TTL_SECS: i64 = 120;
/// Process-wide sequence counter ensuring distinct owner IDs within one process.
static OWNER_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Metadata describing an active lock row in `active_locks`.
#[derive(Debug, Clone, PartialEq, Eq)]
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

/// RAII guard holding one or more `active_locks` rows until dropped or explicitly released.
#[derive(Debug)]
pub struct FileLockGuard {
    db_path: PathBuf,
    owner_id: String,
    locked_paths: Vec<String>,
    stop: Arc<HeartbeatStop>,
    heartbeat_handle: Option<JoinHandle<()>>,
    released: bool,
}

/// Store for acquiring, inspecting, and releasing cross-tool locks in `cli-tools.db`.
#[derive(Debug, Clone)]
pub struct ActiveLockStore {
    db_path: PathBuf,
    owner_id: String,
    tool: String,
    pid: u32,
    hostname: String,
    ttl_secs: i64,
}

/// Result of acquiring several independent lock groups with [`ActiveLockStore::try_acquire_each`].
#[derive(Debug)]
pub struct BatchAcquire {
    /// Guard holding the rows of every acquired group until dropped or released.
    pub guard: FileLockGuard,
    /// One entry per requested group, in order: `None` when acquired,
    /// or the lock that blocked it, which may belong to an earlier group of the same call.
    pub holders: Vec<Option<LockInfo>>,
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

    /// Stop the heartbeat thread and delete all lock rows owned by this guard.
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

        let _ = release_paths_at(&self.db_path, &self.owner_id, &self.locked_paths);
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

impl ActiveLockStore {
    /// Open the cross-tool lock store against the default `cli-tools.db`.
    ///
    /// # Errors
    /// Returns an error if the database path cannot be resolved or initialized.
    pub fn open_default(tool: impl Into<String>) -> Result<Self> {
        let db_path = sqlite::database_path()?;
        Self::open_at(db_path, tool)
    }

    /// Open the cross-tool lock store against a specific database path.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or migrated.
    pub fn open_at(db_path: PathBuf, tool: impl Into<String>) -> Result<Self> {
        let mut connection = sqlite::open_at(&db_path)?;
        ensure_schema(&mut connection)?;
        drop(connection);

        let pid = std::process::id();
        let hostname = current_hostname();
        let seq = OWNER_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let owner_id = format!("{hostname}:{pid}:{seq}");

        Ok(Self {
            db_path,
            owner_id,
            tool: tool.into(),
            pid,
            hostname,
            ttl_secs: DEFAULT_LOCK_TTL_SECS,
        })
    }

    /// Override the lease TTL in seconds (useful in tests).
    #[must_use]
    pub const fn with_ttl_secs(mut self, ttl_secs: i64) -> Self {
        self.ttl_secs = if ttl_secs < 1 { 1 } else { ttl_secs };
        self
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
        let normalized_paths = normalize_unique_lock_paths(paths);
        if normalized_paths.is_empty() {
            return Ok(AcquireOutcome::Acquired(self.guard_for(Vec::new())));
        }

        let mut connection = sqlite::open_at(&self.db_path)?;
        let now = unix_now_secs();
        let expires_at = now.saturating_add(self.ttl_secs);

        let tx = sqlite::immediate_transaction(&mut connection)?;
        prune_stale_locks(&tx, now, &self.hostname, self.pid, is_process_alive)?;

        // A path held by another guard of this same store is locked too.
        // Guards release their rows by owner and path, so granting it twice would let one release unlock the other.
        for key in &normalized_paths {
            if let Some(existing) = query_lock(&tx, key)? {
                tx.commit().context("Failed to commit stale-lock cleanup")?;
                return Ok(AcquireOutcome::AlreadyLocked(existing));
            }
        }

        for key in &normalized_paths {
            self.insert_lock_row(&tx, key, operation, now, expires_at)?;
        }

        tx.commit().context("Failed to commit active lock acquisition")?;

        Ok(AcquireOutcome::Acquired(self.guard_for(normalized_paths)))
    }

    /// Acquire each group of `paths_per_group` independently for `operation` in one transaction.
    ///
    /// A group is acquired only when none of its paths is locked,
    /// including by an earlier group of the same call, so two groups never share a lock row.
    /// The one returned guard holds every acquired row, with one heartbeat thread.
    /// One [`Self::try_acquire`] call per group would open a connection,
    /// prune stale locks, and start a heartbeat thread for each group.
    ///
    /// # Errors
    /// Returns an error if the database transaction fails. No group is acquired then.
    pub fn try_acquire_each(&self, paths_per_group: &[Vec<PathBuf>], operation: &str) -> Result<BatchAcquire> {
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

        let mut connection = sqlite::open_at(&self.db_path)?;
        let now = unix_now_secs();
        let expires_at = now.saturating_add(self.ttl_secs);
        let tx = sqlite::immediate_transaction(&mut connection)?;
        prune_stale_locks(&tx, now, &self.hostname, self.pid, is_process_alive)?;

        let mut holders = Vec::with_capacity(groups.len());
        let mut acquired_keys = Vec::new();
        for keys in groups {
            let mut holder = None;
            for key in &keys {
                if let Some(existing) = query_lock(&tx, key)? {
                    holder = Some(existing);
                    break;
                }
            }
            if holder.is_none() {
                for key in &keys {
                    self.insert_lock_row(&tx, key, operation, now, expires_at)?;
                }
                acquired_keys.extend(keys);
            }
            holders.push(holder);
        }
        tx.commit().context("Failed to commit active lock acquisition")?;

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

        let Some(connection) = sqlite::open_read_only_at(&self.db_path)? else {
            return Ok(None);
        };
        if !sqlite::table_exists(&connection, "main", "active_locks")? {
            return Ok(None);
        }

        let now = unix_now_secs();
        for key in &keys {
            if let Some(info) = query_lock(&connection, key)?
                && info.owner_id != self.owner_id
                && is_lock_live(&info, now, &self.hostname)
            {
                return Ok(Some(info));
            }
        }
        Ok(None)
    }

    /// Release every lock row currently owned by this store (useful in signal handlers).
    ///
    /// # Errors
    /// Returns an error if the database delete fails.
    pub fn release_all_owned(&self) -> Result<usize> {
        let mut connection = sqlite::open_at(&self.db_path)?;
        let tx = sqlite::immediate_transaction(&mut connection)?;
        let deleted = tx
            .execute("DELETE FROM active_locks WHERE owner_id = ?1", params![&self.owner_id])
            .context("Failed to release owned active locks")?;
        tx.commit().context("Failed to commit active lock release")?;
        Ok(deleted)
    }

    /// List all currently live locks in the database.
    ///
    /// # Errors
    /// Returns an error if querying the database fails.
    pub fn list_live_locks(&self) -> Result<Vec<LockInfo>> {
        let Some(connection) = sqlite::open_read_only_at(&self.db_path)? else {
            return Ok(Vec::new());
        };
        if !sqlite::table_exists(&connection, "main", "active_locks")? {
            return Ok(Vec::new());
        }
        let now = unix_now_secs();
        let mut statement = connection.prepare(
            r"
            SELECT canonical_path, owner_id, tool, operation, pid, hostname, started_at, heartbeat_at, expires_at
            FROM active_locks
            ORDER BY started_at ASC
            ",
        )?;
        let mut rows = statement.query([])?;
        let mut locks = Vec::new();
        while let Some(row) = rows.next()? {
            let info = lock_info_from_row(row)?;
            if is_lock_live(&info, now, &self.hostname) {
                locks.push(info);
            }
        }
        Ok(locks)
    }

    /// Insert or take over the lock row of `key` for this owner.
    fn insert_lock_row(
        &self,
        connection: &Connection,
        key: &str,
        operation: &str,
        now: i64,
        expires_at: i64,
    ) -> Result<()> {
        connection
            .prepare_cached(
                r"
                INSERT INTO active_locks (
                    canonical_path, owner_id, tool, operation, pid, hostname, started_at, heartbeat_at, expires_at
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                ON CONFLICT(canonical_path) DO UPDATE SET
                    owner_id = excluded.owner_id,
                    tool = excluded.tool,
                    operation = excluded.operation,
                    pid = excluded.pid,
                    hostname = excluded.hostname,
                    heartbeat_at = excluded.heartbeat_at,
                    expires_at = excluded.expires_at
                ",
            )?
            .execute(params![
                key,
                &self.owner_id,
                &self.tool,
                operation,
                i64::from(self.pid),
                &self.hostname,
                now,
                now,
                expires_at,
            ])
            .with_context(|| format!("Failed to acquire active lock for {key}"))?;
        Ok(())
    }

    /// Guard holding the committed rows of `locked_paths`, with a heartbeat thread when there are any.
    fn guard_for(&self, locked_paths: Vec<String>) -> FileLockGuard {
        if locked_paths.is_empty() {
            return FileLockGuard {
                db_path: self.db_path.clone(),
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
            self.db_path.clone(),
            self.owner_id.clone(),
            locked_paths.clone(),
            self.ttl_secs,
            Arc::clone(&stop),
        );
        FileLockGuard {
            db_path: self.db_path.clone(),
            owner_id: self.owner_id.clone(),
            locked_paths,
            stop,
            heartbeat_handle: Some(heartbeat_handle),
            released: false,
        }
    }
}

/// Ensure the `active_locks` table and indexes exist in `connection`.
///
/// # Errors
/// Returns an error if the migration fails.
pub fn ensure_schema(connection: &mut Connection) -> Result<()> {
    sqlite::migrate_component(connection, COMPONENT_NAME, SCHEMA_VERSION, |tx, current_version| {
        if current_version < 1 {
            tx.execute_batch(
                r"
                CREATE TABLE IF NOT EXISTS active_locks (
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
                CREATE INDEX IF NOT EXISTS idx_active_locks_owner ON active_locks(owner_id);
                CREATE INDEX IF NOT EXISTS idx_active_locks_expires ON active_locks(expires_at);
                ",
            )
            .context("Failed to create active_locks table")?;
        }
        Ok(())
    })
}

/// Release every active lock owned by `owner_id` in the database at `db_path`.
///
/// Intended for signal or forced-exit cleanup handlers that only hold the database path and owner ID.
///
/// # Errors
/// Returns an error if the database cannot be opened or updated.
pub fn release_owner_in_db(db_path: &Path, owner_id: &str) -> Result<usize> {
    if !db_path.is_file() {
        return Ok(0);
    }
    let mut connection = sqlite::open_at(db_path)?;
    if !sqlite::table_exists(&connection, "main", "active_locks")? {
        return Ok(0);
    }
    let tx = sqlite::immediate_transaction(&mut connection)?;
    let deleted = tx.execute("DELETE FROM active_locks WHERE owner_id = ?1", params![owner_id])?;
    tx.commit()?;
    Ok(deleted)
}

/// Check whether `path` is currently locked by any live process in the default `cli-tools.db`.
///
/// Intended for read-mostly or lightweight callers that only want to skip actively locked files
/// without holding a long-lived `ActiveLockStore`.
#[must_use]
pub fn is_path_locked_in_default_db(path: &Path) -> Option<LockInfo> {
    let db_path = sqlite::database_path().ok()?;
    let connection = sqlite::open_read_only_at(&db_path).ok()??;
    if !sqlite::table_exists(&connection, "main", "active_locks").ok()? {
        return None;
    }
    let key = normalize_lock_path(path);
    let info = query_lock(&connection, &key).ok()??;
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
            && let Ok(canonical) = dunce::canonicalize(candidate)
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
                if saw_parent_dir && let Ok(re_canonicalized) = dunce::canonicalize(&normalized) {
                    normalized = re_canonicalized;
                }
            }
        }
    }

    encode_lock_key(&normalized)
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
    db_path: PathBuf,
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
            let _ = refresh_heartbeat(&db_path, &owner_id, &locked_paths, ttl_secs);
            stopped = match stop.mutex.lock() {
                Ok(guard) => guard,
                Err(_) => break,
            };
        }
    })
}

/// Extend `heartbeat_at` and `expires_at` for all lock rows held by `owner_id`.
fn refresh_heartbeat(db_path: &Path, owner_id: &str, locked_paths: &[String], ttl_secs: i64) -> Result<()> {
    let mut connection = sqlite::open_at(db_path)?;
    let now = unix_now_secs();
    let expires_at = now.saturating_add(ttl_secs);
    let tx = sqlite::immediate_transaction(&mut connection)?;
    for key in locked_paths {
        tx.execute(
            r"
            UPDATE active_locks
            SET heartbeat_at = ?1, expires_at = ?2
            WHERE canonical_path = ?3 AND owner_id = ?4
            ",
            params![now, expires_at, key, owner_id],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Delete the specified locked paths owned by `owner_id`.
fn release_paths_at(db_path: &Path, owner_id: &str, locked_paths: &[String]) -> Result<()> {
    let mut connection = sqlite::open_at(db_path)?;
    let tx = sqlite::immediate_transaction(&mut connection)?;
    for key in locked_paths {
        tx.execute(
            "DELETE FROM active_locks WHERE canonical_path = ?1 AND owner_id = ?2",
            params![key, owner_id],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Prune expired locks and locks whose same-host process ID is no longer alive.
///
/// Rows of `own_pid` belong to the running process and are never checked.
/// Every other process ID on this host is checked once with `is_alive`, however many rows it holds.
fn prune_stale_locks(
    tx: &rusqlite::Transaction<'_>,
    now: i64,
    local_hostname: &str,
    own_pid: u32,
    is_alive: impl Fn(u32) -> bool,
) -> Result<()> {
    tx.execute("DELETE FROM active_locks WHERE expires_at <= ?1", params![now])
        .context("Failed to delete expired active locks")?;

    let mut statement = tx.prepare("SELECT DISTINCT pid FROM active_locks WHERE hostname = ?1 AND pid != ?2")?;
    let pids = statement
        .query_map(params![local_hostname, i64::from(own_pid)], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    drop(statement);

    for stored_pid in pids {
        let pid = u32::try_from(stored_pid).unwrap_or(0);
        if !is_alive(pid) {
            tx.execute(
                "DELETE FROM active_locks WHERE hostname = ?1 AND pid = ?2",
                params![local_hostname, stored_pid],
            )?;
        }
    }
    Ok(())
}

/// Query a single lock row by canonical path key.
fn query_lock(connection: &Connection, canonical_path: &str) -> Result<Option<LockInfo>> {
    connection
        .query_row(
            r"
            SELECT canonical_path, owner_id, tool, operation, pid, hostname, started_at, heartbeat_at, expires_at
            FROM active_locks
            WHERE canonical_path = ?1
            ",
            params![canonical_path],
            lock_info_from_row,
        )
        .optional()
        .context("Failed to query active_locks")
}

/// Decode a [`LockInfo`] from a SQLite row.
fn lock_info_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LockInfo> {
    let pid_i64: i64 = row.get(4)?;
    Ok(LockInfo {
        canonical_path: row.get(0)?,
        owner_id: row.get(1)?,
        tool: row.get(2)?,
        operation: row.get(3)?,
        pid: u32::try_from(pid_i64).unwrap_or(0),
        hostname: row.get(5)?,
        started_at: row.get(6)?,
        heartbeat_at: row.get(7)?,
        expires_at: row.get(8)?,
    })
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
    env::var("HOSTNAME")
        .or_else(|_| env::var("COMPUTERNAME"))
        .ok()
        .filter(|name| !name.trim().is_empty())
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
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn acquires_blocks_second_owner_and_releases_on_drop() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("cli-tools.db");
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
        let db_path = dir.path().join("cli-tools.db");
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
        let db_path = dir.path().join("cli-tools.db");
        let file = dir.path().join("clip.mkv");
        std::fs::write(&file, b"clip").unwrap();

        let store = ActiveLockStore::open_at(db_path.clone(), "vconvert").unwrap();
        let key = normalize_lock_path(&file);

        // Insert a stale lock whose PID cannot exist and whose TTL has expired.
        let conn = sqlite::open_at(&db_path).unwrap();
        conn.execute(
            r"
            INSERT INTO active_locks (
                canonical_path, owner_id, tool, operation, pid, hostname, started_at, heartbeat_at, expires_at
            )
            VALUES (?1, 'dead:999999:1', 'vconvert', 'convert', 999999, ?2, 1, 1, 2)
            ",
            params![key, current_hostname()],
        )
        .unwrap();
        drop(conn);

        assert!(store.is_locked_by_other(&file).unwrap().is_none());
        let outcome = store.try_acquire(&[file], "convert").unwrap();
        assert!(matches!(outcome, AcquireOutcome::Acquired(_)));
    }

    #[test]
    fn multi_threaded_workers_acquire_disjoint_locks_safely() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("cli-tools.db");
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
        let db_path = dir.path().join("cli-tools.db");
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

    use super::*;
    use tempfile::TempDir;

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
        let db_path = dir.path().join("cli-tools.db");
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

        let db_path = dir.path().join("cli-tools.db");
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

        let db_path = dir.path().join("cli-tools.db");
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
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn guard_paths_explicit_release_ttl_clamping_live_listing_and_release_all() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("locks.db");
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

        // Explicit release drops rows immediately before Drop runs.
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
        let db_path = dir.path().join("hb.db");
        let target = dir.path().join("clip.mp4");

        assert!(unix_now_secs() > 1_700_000_000);
        let host = current_hostname();
        assert_ne!(host, "");

        let store = ActiveLockStore::open_at(db_path.clone(), "tool")
            .unwrap()
            .with_ttl_secs(10);
        let AcquireOutcome::Acquired(guard) = store.try_acquire(std::slice::from_ref(&target), "convert").unwrap()
        else {
            panic!("expected lock");
        };
        let key = normalize_lock_path(&target);
        let old_now = unix_now_secs() - 500;
        let conn = sqlite::open_at(&db_path).unwrap();
        conn.execute(
            "UPDATE active_locks SET heartbeat_at = ?1, expires_at = ?2 WHERE canonical_path = ?3",
            rusqlite::params![old_now, old_now + 10, key],
        )
        .unwrap();

        refresh_heartbeat(&db_path, store.owner_id(), guard.locked_paths(), 120).unwrap();
        let refreshed = query_lock(&conn, &key).unwrap().unwrap();
        assert!(refreshed.expires_at > unix_now_secs());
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

    use super::*;
    use tempfile::TempDir;

    /// Insert an unexpired lock row for `pid` on this host that no store owns.
    fn insert_foreign_row(connection: &Connection, key: &str, pid: i64) {
        connection
            .execute(
                r"
                INSERT INTO active_locks (
                    canonical_path, owner_id, tool, operation, pid, hostname, started_at, heartbeat_at, expires_at
                )
                VALUES (?1, 'other', 'vconvert', 'convert', ?2, ?3, 1, 1, ?4)
                ",
                params![key, pid, current_hostname(), unix_now_secs() + 600],
            )
            .unwrap();
    }

    /// Lock keys stored for the local host, sorted.
    fn stored_keys(connection: &Connection) -> Vec<String> {
        let mut statement = connection
            .prepare("SELECT canonical_path FROM active_locks ORDER BY canonical_path")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap()
    }

    #[test]
    fn batch_acquires_free_groups_and_reports_locked_ones() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("cli-tools.db");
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
        let store = ActiveLockStore::open_at(dir.path().join("cli-tools.db"), "dirmove").unwrap();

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
        let db_path = dir.path().join("cli-tools.db");
        let _store = ActiveLockStore::open_at(db_path.clone(), "dirmove").unwrap();
        let own_pid = std::process::id();
        let mut connection = sqlite::open_at(&db_path).unwrap();
        for (key, pid) in [
            ("own-a", i64::from(own_pid)),
            ("own-b", i64::from(own_pid)),
            ("dead-a", 777_777),
            ("dead-b", 777_777),
            ("alive", 888_888),
        ] {
            insert_foreign_row(&connection, key, pid);
        }
        let checked = RefCell::new(Vec::new());

        let tx = sqlite::immediate_transaction(&mut connection).unwrap();
        prune_stale_locks(&tx, unix_now_secs(), &current_hostname(), own_pid, |pid| {
            checked.borrow_mut().push(pid);
            pid == 888_888
        })
        .unwrap();
        tx.commit().unwrap();

        let mut checked = checked.into_inner();
        checked.sort_unstable();
        assert_eq!(checked, [777_777, 888_888]);
        assert_eq!(stored_keys(&connection), ["alive", "own-a", "own-b"]);
    }
}

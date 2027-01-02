//! Data source abstraction backing `filefind-web` across embedded daemon, IPC, and offline modes.
//!
//! [`WebDataSource`] unifies three operating modes behind one interface:
//! - [`DataSourceKind::EmbeddedDaemon`]: Shares `filefindd`'s live `Arc<RwLock<MemoryIndex>>` in-process.
//! - [`DataSourceKind::DaemonIpc`]: Queries a running `filefindd` over 4-byte-framed postcard IPC.
//! - [`DataSourceKind::OfflineDatabase`]: Loads `filefind.redb` directly into a local `MemoryIndex`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};
use cli_tools_common::{PathChange, unix_now_seconds};
use filefind_common::web_health::DataSourceKind;
use filefind_common::{
    AnalyticsQuery, DaemonStateInfo, DaemonStatus, Database, DirectoryListQuery, DirectoryListing, DirectoryRollup,
    IPC_QUERY_TIMEOUT, IndexAnalytics, IndexScope, IndexUpdater, IpcClient, MemoryIndex, VolumeStats, WebSearchFilter,
    WebSearchPage, drain_pending, enqueue, pending_count,
};
use serde::Serialize;

/// Control hook exposed by `filefindd` when hosting `filefind-web` in-process.
pub trait DaemonControl: Send + Sync {
    /// Return the current live daemon status snapshot.
    fn get_status(&self) -> DaemonStatus;

    /// Trigger an index rescan.
    ///
    /// # Errors
    /// Returns an error if the daemon cannot accept the command.
    fn trigger_rescan(&self) -> Result<()>;

    /// Pause live filesystem monitoring and indexing.
    ///
    /// # Errors
    /// Returns an error if the daemon cannot accept the command.
    fn pause(&self) -> Result<()>;

    /// Resume live filesystem monitoring and indexing.
    ///
    /// # Errors
    /// Returns an error if the daemon cannot accept the command.
    fn resume(&self) -> Result<()>;

    /// Trigger a prune of missing indexed paths.
    ///
    /// # Errors
    /// Returns an error if the daemon cannot accept the command.
    fn trigger_prune(&self) -> Result<()>;

    /// Drain queued external path changes immediately.
    ///
    /// # Errors
    /// Returns an error if the daemon cannot accept the command.
    fn drain_pending_queue(&self) -> Result<()>;

    /// Ensure any newly committed durable database revision is published before answering a read.
    fn sync_before_read(&self) {}
}

/// Snapshot of daemon health, source mode, and queue state exposed by `/api/daemon/status` and SSE.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DaemonStatusSnapshot {
    /// Whether a live daemon is connected (in-process or over IPC).
    pub daemon_connected: bool,
    /// Active backend data source mode.
    pub source: DataSourceKind,
    /// Current daemon status fields (`Stopped` when offline).
    pub state: String,
    /// Count of indexed files.
    pub indexed_files: u64,
    /// Count of indexed directories.
    pub indexed_directories: u64,
    /// Count of indexed volumes.
    pub monitored_volumes: u32,
    /// Daemon uptime in seconds (`0` when offline).
    pub uptime_seconds: u64,
    /// Whether live indexing is currently paused.
    pub is_paused: bool,
    /// Monotonic index generation used to trigger live frontend refreshes.
    pub index_generation: u64,
    /// Number of queued external path changes awaiting drain.
    pub pending_changes: usize,
    /// On-disk size of `filefind.redb` in bytes (`0` if unavailable).
    pub database_bytes: u64,
}

/// Combined volume metadata and file/byte totals for the Overview view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumeOverviewRow {
    /// Volume ID in the index.
    pub id: i64,
    /// Mount point path (e.g. `C:\` or `/Volumes/Media`).
    pub mount_point: String,
    /// Optional volume label.
    pub label: Option<String>,
    /// Volume type slug (`ntfs`, `local`, `network`, `removable`).
    pub volume_type: String,
    /// Whether the volume was online at last scan.
    pub is_online: bool,
    /// Indexed file count on this volume.
    pub file_count: u64,
    /// Indexed directory count on this volume.
    pub directory_count: u64,
    /// Sum of indexed file bytes on this volume.
    pub total_size: u64,
    /// Share of total indexed bytes across all volumes in basis points (`10_000` = 100.00%).
    pub share_bps: u16,
}

/// Lazy generation-keyed cache for [`DirectoryRollup`] and [`IndexAnalytics`].
#[derive(Debug, Default)]
pub struct AnalyticsCache {
    /// Cached snapshots keyed by `Option<volume_id>` and invalidated whenever `generation` changes.
    entries: RwLock<HashMap<Option<i64>, CachedAnalyticsEntry>>,
}

/// In-process data source backed directly by an `Arc<RwLock<MemoryIndex>>`.
pub struct InProcessSource {
    /// Shared or standalone in-memory file index.
    memory_index: Arc<RwLock<MemoryIndex>>,
    /// Optional path to `filefind.redb` for size reporting, refresh, and file-action persistence.
    database_path: Option<PathBuf>,
    /// Optional open `Database` handle shared with the caller.
    database: Option<Arc<Database>>,
    /// Configured root and exclusion scope used when reconciling file actions.
    scope: IndexScope,
    /// Optional in-process daemon control handle (set when hosted inside `filefindd`).
    daemon_control: Option<Arc<dyn DaemonControl>>,
    /// Lazy generation-keyed analytics and rollup cache.
    cache: AnalyticsCache,
    /// Active source mode (`EmbeddedDaemon` vs `OfflineDatabase`).
    source_kind: DataSourceKind,
}

/// IPC data source communicating with a running `filefindd` over 4-byte-framed postcard IPC.
pub struct IpcSource {
    /// Configured IPC client targeting the running daemon.
    client: IpcClient,
    /// Path to `filefind.redb` for on-disk size reporting and queueing file mutations.
    database_path: PathBuf,
    /// Cached analytics snapshots keyed by `(generation, volume_id)` to avoid repeated IPC payloads.
    cache: AnalyticsCache,
}

/// One cached analytics and directory rollup pair bound to a specific index generation.
#[derive(Debug, Clone)]
struct CachedAnalyticsEntry {
    /// Index generation when `rollup` and `analytics` were computed.
    generation: u64,
    /// Optional precomputed directory rollup (populated in-process).
    rollup: Option<Arc<DirectoryRollup>>,
    /// Computed single-pass index analytics snapshot.
    analytics: Arc<IndexAnalytics>,
}

/// Daemon control actions triggered from the web UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonAction {
    /// Trigger an index rescan.
    Rescan,
    /// Pause live indexing.
    Pause,
    /// Resume live indexing.
    Resume,
    /// Prune missing indexed entries.
    Prune,
}

/// Active data source powering [`crate::state::AppState`].
pub enum WebDataSource {
    /// In-process [`MemoryIndex`] (embedded daemon or offline database).
    InProcess(InProcessSource),
    /// Remote `filefindd` queried over postcard IPC.
    Ipc(IpcSource),
}

/// Outcome of reconciling completed filesystem mutations back into the selected filefind index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// Index database and live view were updated synchronously.
    UpToDate,
    /// Changes were durably queued in the database, but immediate live daemon refresh failed.
    Pending(String),
    /// Persisting or applying index updates failed after filesystem mutations completed.
    Failed(String),
}

impl AnalyticsCache {
    /// Create an empty analytics cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Return a cached `(rollup, analytics)` pair if its generation matches `generation`.
    #[must_use]
    pub fn get_in_process(
        &self,
        volume_id: Option<i64>,
        generation: u64,
    ) -> Option<(Arc<DirectoryRollup>, Arc<IndexAnalytics>)> {
        let guard = self.entries.read().ok()?;
        let result = guard.get(&volume_id).and_then(|entry| {
            (entry.generation == generation)
                .then(|| {
                    entry
                        .rollup
                        .as_ref()
                        .map(|rollup| (Arc::clone(rollup), Arc::clone(&entry.analytics)))
                })
                .flatten()
        });
        drop(guard);
        result
    }

    /// Return cached analytics for `volume_id` if its generation matches `generation`.
    #[must_use]
    pub fn get_analytics(&self, volume_id: Option<i64>, generation: u64) -> Option<Arc<IndexAnalytics>> {
        let guard = self.entries.read().ok()?;
        let result = guard
            .get(&volume_id)
            .and_then(|entry| (entry.generation == generation).then(|| Arc::clone(&entry.analytics)));
        drop(guard);
        result
    }

    /// Store a newly computed `(rollup, analytics)` pair for `(volume_id, generation)`.
    pub fn insert_in_process(
        &self,
        volume_id: Option<i64>,
        generation: u64,
        rollup: Arc<DirectoryRollup>,
        analytics: Arc<IndexAnalytics>,
    ) {
        if let Ok(mut guard) = self.entries.write() {
            guard.insert(
                volume_id,
                CachedAnalyticsEntry {
                    generation,
                    rollup: Some(rollup),
                    analytics,
                },
            );
        }
    }

    /// Return the newest generation with a cached snapshot, or zero without one.
    #[must_use]
    pub fn newest_generation(&self) -> u64 {
        self.entries
            .read()
            .ok()
            .and_then(|entries| entries.values().map(|entry| entry.generation).max())
            .unwrap_or(0)
    }

    /// Store a newly fetched analytics snapshot without an in-process rollup.
    pub fn insert_analytics(&self, volume_id: Option<i64>, generation: u64, analytics: Arc<IndexAnalytics>) {
        if let Ok(mut guard) = self.entries.write() {
            guard.insert(
                volume_id,
                CachedAnalyticsEntry {
                    generation,
                    rollup: None,
                    analytics,
                },
            );
        }
    }
}

impl InProcessSource {
    /// Create an in-process data source embedded inside `filefindd`.
    #[must_use]
    pub fn embedded_daemon(
        memory_index: Arc<RwLock<MemoryIndex>>,
        database: Option<Arc<Database>>,
        database_path: Option<PathBuf>,
        daemon_control: Arc<dyn DaemonControl>,
    ) -> Self {
        Self {
            memory_index,
            database_path,
            database,
            scope: IndexScope::default(),
            daemon_control: Some(daemon_control),
            cache: AnalyticsCache::new(),
            source_kind: DataSourceKind::EmbeddedDaemon,
        }
    }

    /// Create a standalone in-process data source loaded from a `filefind.redb` database file.
    ///
    /// Drains any pending external path changes on `database_path` before loading the [`MemoryIndex`] snapshot.
    ///
    /// # Errors
    /// Returns an error if opening the database or loading the index fails.
    pub fn open_offline(database_path: PathBuf) -> Result<Self> {
        Self::open_offline_with_scope(database_path, IndexScope::default())
    }

    /// Create a standalone in-process data source loaded from `database_path` using an explicit [`IndexScope`].
    ///
    /// Drains any pending external path changes on the selected database before loading the [`MemoryIndex`] snapshot.
    ///
    /// # Errors
    /// Returns an error if opening the database, draining pending changes, or loading the index fails.
    pub fn open_offline_with_scope(database_path: PathBuf, scope: IndexScope) -> Result<Self> {
        let database = Arc::new(
            Database::open(&database_path)
                .with_context(|| format!("Failed to open filefind database at {}", database_path.display()))?,
        );
        let updater = IndexUpdater::from_shared_database(Arc::clone(&database), scope.clone());
        let _ = drain_pending(&updater);
        let memory_index = MemoryIndex::load_from_database(&database)?;
        Ok(Self {
            memory_index: Arc::new(RwLock::new(memory_index)),
            database_path: Some(database_path),
            database: Some(database),
            scope,
            daemon_control: None,
            cache: AnalyticsCache::new(),
            source_kind: DataSourceKind::OfflineDatabase,
        })
    }

    /// Create an offline in-process data source from an already constructed [`MemoryIndex`] (useful in tests).
    #[must_use]
    pub fn from_memory_index(
        memory_index: Arc<RwLock<MemoryIndex>>,
        database: Option<Arc<Database>>,
        database_path: Option<PathBuf>,
    ) -> Self {
        Self {
            memory_index,
            database_path,
            database,
            scope: IndexScope::default(),
            daemon_control: None,
            cache: AnalyticsCache::new(),
            source_kind: DataSourceKind::OfflineDatabase,
        }
    }

    /// Attach an explicit [`IndexScope`] used when reconciling completed file actions.
    #[must_use]
    pub fn with_scope(mut self, scope: IndexScope) -> Self {
        self.scope = scope;
        self
    }

    /// Synchronize the in-process index with any newly committed durable revision before a read.
    fn sync_before_read(&self) {
        if let Some(ref control) = self.daemon_control {
            control.sync_before_read();
        }
    }

    /// Compute or fetch the generation-cached `(DirectoryRollup, IndexAnalytics)` pair.
    fn get_or_compute_bundle(&self, volume_id: Option<i64>) -> Result<(Arc<DirectoryRollup>, Arc<IndexAnalytics>)> {
        self.sync_before_read();
        let index = self
            .memory_index
            .read()
            .map_err(|_| anyhow::anyhow!("Memory index lock poisoned"))?;
        let generation = index.generation();
        if let Some(cached) = self.cache.get_in_process(volume_id, generation) {
            return Ok(cached);
        }
        let rollup = Arc::new(index.compute_directory_rollup(volume_id));
        let analytics = Arc::new(index.compute_analytics_with_rollup(volume_id, unix_now_seconds(), &rollup));
        drop(index);
        self.cache
            .insert_in_process(volume_id, generation, Arc::clone(&rollup), Arc::clone(&analytics));
        Ok((rollup, analytics))
    }

    /// Fetch a directory listing and its rollup from the exact same locked snapshot.
    fn list_directory_consistent(&self, query: &DirectoryListQuery) -> Result<DirectoryListing> {
        self.sync_before_read();
        let index = self
            .memory_index
            .read()
            .map_err(|_| anyhow::anyhow!("Memory index lock poisoned"))?;
        let generation = index.generation();
        let rollup = if let Some((cached_rollup, _)) = self.cache.get_in_process(query.volume_id, generation) {
            cached_rollup
        } else {
            let computed_rollup = Arc::new(index.compute_directory_rollup(query.volume_id));
            let analytics =
                Arc::new(index.compute_analytics_with_rollup(query.volume_id, unix_now_seconds(), &computed_rollup));
            self.cache
                .insert_in_process(query.volume_id, generation, Arc::clone(&computed_rollup), analytics);
            computed_rollup
        };
        Ok(index.list_directory_with_rollup(query, &rollup))
    }

    /// Apply completed filesystem path changes to the selected database and in-memory index.
    fn reconcile_changes(&self, changes: &[PathChange]) -> ReconcileOutcome {
        if changes.is_empty() {
            return ReconcileOutcome::UpToDate;
        }
        if let Some(ref database) = self.database {
            let updater = IndexUpdater::from_shared_database(Arc::clone(database), self.scope.clone());
            let report = updater.apply(changes);
            if !report.errors.is_empty() {
                return ReconcileOutcome::Failed(format!(
                    "File action completed on disk, but updating the index database failed: {}",
                    report.errors.join("; ")
                ));
            }
            if let Some(ref control) = self.daemon_control {
                control.sync_before_read();
                return ReconcileOutcome::UpToDate;
            }
            return self.memory_index.write().map_or_else(
                |_| {
                    ReconcileOutcome::Failed(
                        "Index database updated, but the in-memory index lock is poisoned".to_string(),
                    )
                },
                |mut index| match index.reload_from_database(database) {
                    Ok(()) => ReconcileOutcome::UpToDate,
                    Err(error) => ReconcileOutcome::Pending(format!(
                        "Index database updated, but refreshing the in-memory view failed: {error}"
                    )),
                },
            );
        }

        let Ok(mut index) = self.memory_index.write() else {
            return ReconcileOutcome::Failed("Memory index lock poisoned".to_string());
        };
        for change in changes {
            match change {
                PathChange::Removed { path, is_directory } => {
                    let path_str = path.to_string_lossy();
                    if *is_directory {
                        let _ = index.delete_files_under_path(&path_str);
                    } else {
                        let _ = index.delete_file_by_path(&path_str);
                    }
                }
                PathChange::Moved { from, to, is_directory } => {
                    let old_path = from.to_string_lossy();
                    let new_path = to.to_string_lossy();
                    let new_name = to
                        .file_name()
                        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
                    if *is_directory {
                        let _ = index.rebase_files_under_path(&old_path, &new_path, &new_name);
                    } else {
                        if old_path != new_path {
                            let _ = index.delete_file_by_path(&new_path);
                        }
                        let _ = index.update_file_path(&old_path, &new_path, &new_name);
                    }
                }
                // The actions of the dashboard move and remove files, and never create one.
                PathChange::Created { .. } => {}
            }
        }
        drop(index);
        ReconcileOutcome::UpToDate
    }
}

impl IpcSource {
    /// Create a new IPC data source targeting a running `filefindd`.
    #[must_use]
    pub fn new(database_path: PathBuf, ipc_socket_path: Option<PathBuf>) -> Self {
        let mut client = IpcClient::with_timeout(IPC_QUERY_TIMEOUT);
        if let Some(socket_path) = ipc_socket_path {
            client = client.with_pipe_path(socket_path);
        }
        Self {
            client,
            database_path,
            cache: AnalyticsCache::new(),
        }
    }
}

impl WebDataSource {
    /// Return the active [`DataSourceKind`].
    #[must_use]
    pub const fn source_kind(&self) -> DataSourceKind {
        match self {
            Self::InProcess(source) => source.source_kind,
            Self::Ipc(_) => DataSourceKind::DaemonIpc,
        }
    }

    /// Return the path to `filefind.redb`, when known.
    #[must_use]
    pub fn database_path(&self) -> Option<&Path> {
        match self {
            Self::InProcess(source) => source.database_path.as_deref(),
            Self::Ipc(source) => Some(source.database_path.as_path()),
        }
    }

    /// Return the canonical database identity string, when a database path is known.
    #[must_use]
    pub fn database_identity(&self) -> Option<String> {
        self.database_path().map(filefind_common::database_identity)
    }

    /// Return the newest index generation this source holds, without asking the daemon or waiting for the index.
    ///
    /// Zero when the index is being written and nothing was computed from it yet,
    /// and for a daemon behind IPC that has answered no analytics query yet.
    #[must_use]
    pub fn held_generation(&self) -> u64 {
        match self {
            Self::InProcess(source) => source
                .memory_index
                .try_read()
                .map_or_else(|_| source.cache.newest_generation(), |index| index.generation()),
            Self::Ipc(source) => source.cache.newest_generation(),
        }
    }

    /// Return the on-disk size of `filefind.redb` in bytes (`0` when unavailable).
    #[must_use]
    pub fn database_file_size(&self) -> u64 {
        self.database_path()
            .and_then(|path| std::fs::metadata(path).ok())
            .map_or(0, |meta| meta.len())
    }

    /// Fetch the current daemon status, index generation, pending queue count, and DB size.
    #[must_use]
    pub fn daemon_status(&self) -> DaemonStatusSnapshot {
        let database_bytes = self.database_file_size();
        match self {
            Self::InProcess(source) => source.daemon_control.as_ref().map_or_else(
                || {
                    let (stats, generation) = source
                        .memory_index
                        .read()
                        .map_or_default(|index| (index.get_stats(), index.generation()));
                    let pending_changes = source
                        .database
                        .as_deref()
                        .and_then(|db| pending_count(db).ok())
                        .unwrap_or(0);
                    DaemonStatusSnapshot {
                        daemon_connected: false,
                        source: source.source_kind,
                        state: "offline".to_string(),
                        indexed_files: stats.total_files,
                        indexed_directories: stats.total_directories,
                        monitored_volumes: u32::try_from(stats.volume_count).unwrap_or(u32::MAX),
                        uptime_seconds: 0,
                        is_paused: false,
                        index_generation: generation,
                        pending_changes,
                        database_bytes,
                    }
                },
                |control| {
                    control.sync_before_read();
                    let status = control.get_status();
                    DaemonStatusSnapshot {
                        daemon_connected: true,
                        source: source.source_kind,
                        state: format_daemon_state(status.state).to_string(),
                        indexed_files: status.indexed_files,
                        indexed_directories: status.indexed_directories,
                        monitored_volumes: status.monitored_volumes,
                        uptime_seconds: status.uptime_seconds,
                        is_paused: status.is_paused,
                        index_generation: status.index_generation,
                        pending_changes: status.pending_changes,
                        database_bytes,
                    }
                },
            ),
            Self::Ipc(source) => source.client.get_status().map_or_else(
                |_| DaemonStatusSnapshot {
                    daemon_connected: false,
                    source: DataSourceKind::DaemonIpc,
                    state: "disconnected".to_string(),
                    indexed_files: 0,
                    indexed_directories: 0,
                    monitored_volumes: 0,
                    uptime_seconds: 0,
                    is_paused: false,
                    index_generation: 0,
                    pending_changes: 0,
                    database_bytes,
                },
                |status| DaemonStatusSnapshot {
                    daemon_connected: true,
                    source: DataSourceKind::DaemonIpc,
                    state: format_daemon_state(status.state).to_string(),
                    indexed_files: status.indexed_files,
                    indexed_directories: status.indexed_directories,
                    monitored_volumes: status.monitored_volumes,
                    uptime_seconds: status.uptime_seconds,
                    is_paused: status.is_paused,
                    index_generation: status.index_generation,
                    pending_changes: status.pending_changes,
                    database_bytes,
                },
            ),
        }
    }

    /// Return all indexed volumes paired with their file counts, directory counts, and byte totals.
    ///
    /// # Errors
    /// Returns an error if querying volumes or volume stats fails.
    pub fn volumes_with_stats(&self) -> Result<Vec<VolumeOverviewRow>> {
        let (volumes, stats_by_volume) = match self {
            Self::InProcess(source) => {
                source.sync_before_read();
                let index = source
                    .memory_index
                    .read()
                    .map_err(|_| anyhow::anyhow!("Memory index lock poisoned"))?;
                (index.get_all_volumes(), index.get_all_volume_stats())
            }
            Self::Ipc(source) => {
                let volumes = source.client.get_volumes()?;
                let entries = source.client.get_volume_stats(None)?;
                let stats: HashMap<i64, VolumeStats> = entries
                    .into_iter()
                    .map(|entry| (entry.volume_id, entry.stats))
                    .collect();
                (volumes, stats)
            }
        };

        let grand_total: u64 = stats_by_volume
            .values()
            .fold(0u64, |acc, stats| acc.saturating_add(stats.total_size));

        let mut rows: Vec<VolumeOverviewRow> = volumes
            .into_iter()
            .filter_map(|volume| {
                let id = volume.id?;
                let stats = stats_by_volume.get(&id).cloned().unwrap_or_default();
                Some(VolumeOverviewRow {
                    id,
                    mount_point: volume.mount_point,
                    label: volume.label,
                    volume_type: format!("{:?}", volume.volume_type).to_lowercase(),
                    is_online: volume.is_online,
                    file_count: stats.file_count,
                    directory_count: stats.directory_count,
                    total_size: stats.total_size,
                    share_bps: filefind_common::compute_share_bps(stats.total_size, grand_total),
                })
            })
            .collect();

        rows.sort_by(|left, right| {
            right
                .total_size
                .cmp(&left.total_size)
                .then_with(|| left.mount_point.cmp(&right.mount_point))
        });
        Ok(rows)
    }

    /// Fetch or compute cached single-pass [`IndexAnalytics`] for `volume_id`.
    ///
    /// # Errors
    /// Returns an error if querying the index or daemon fails.
    pub fn analytics(&self, volume_id: Option<i64>) -> Result<Arc<IndexAnalytics>> {
        match self {
            Self::InProcess(source) => Ok(source.get_or_compute_bundle(volume_id)?.1),
            Self::Ipc(source) => {
                let generation = source.client.get_index_generation()?;
                if let Some(cached) = source.cache.get_analytics(volume_id, generation) {
                    return Ok(cached);
                }
                let fetched = Arc::new(source.client.get_analytics(AnalyticsQuery {
                    volume_id,
                    now_unix: unix_now_seconds(),
                })?);
                source
                    .cache
                    .insert_analytics(volume_id, fetched.generation, Arc::clone(&fetched));
                Ok(fetched)
            }
        }
    }

    /// Fetch a directory drill-down listing with rolled-up recursive sizes.
    ///
    /// # Errors
    /// Returns an error if querying the index or daemon fails.
    pub fn list_directory(&self, query: &DirectoryListQuery) -> Result<DirectoryListing> {
        match self {
            Self::InProcess(source) => source.list_directory_consistent(query),
            Self::Ipc(source) => source.client.list_directory(query.clone()),
        }
    }

    /// Execute a filtered, sorted, paginated web search.
    ///
    /// # Errors
    /// Returns an error if the query regex is invalid or querying the daemon fails.
    pub fn search(&self, filter: &WebSearchFilter) -> Result<WebSearchPage> {
        match self {
            Self::InProcess(source) => {
                source.sync_before_read();
                let index = source
                    .memory_index
                    .read()
                    .map_err(|_| anyhow::anyhow!("Memory index lock poisoned"))?;
                index.search_filtered(filter)
            }
            Self::Ipc(source) => source.client.web_search(filter.clone()),
        }
    }

    /// Return whether `full_path` is currently present in the index using exact stored-path lookup.
    ///
    /// Fails closed if the daemon IPC endpoint does not support exact path lookup or fails.
    ///
    /// # Errors
    /// Returns an error if checking the index or daemon fails.
    pub fn contains_path(&self, full_path: &str) -> Result<bool> {
        match self {
            Self::InProcess(source) => {
                source.sync_before_read();
                let index = source
                    .memory_index
                    .read()
                    .map_err(|_| anyhow::anyhow!("Memory index lock poisoned"))?;
                Ok(index.contains_path(full_path))
            }
            Self::Ipc(source) => Ok(source.client.get_file_by_path(full_path)?.is_some()),
        }
    }

    /// Refresh the active index (drains pending changes or reloads the selected `filefind.redb`).
    ///
    /// Returns the resulting index generation.
    ///
    /// # Errors
    /// Returns an error if refreshing the index or communicating with the daemon fails.
    pub fn refresh(&self) -> Result<u64> {
        match self {
            Self::InProcess(source) => {
                if let Some(ref control) = source.daemon_control {
                    control.drain_pending_queue()?;
                    let index = source
                        .memory_index
                        .read()
                        .map_err(|_| anyhow::anyhow!("Memory index lock poisoned"))?;
                    return Ok(index.generation());
                }
                if let Some(ref database) = source.database {
                    let updater = IndexUpdater::from_shared_database(Arc::clone(database), source.scope.clone());
                    let drain_report = drain_pending(&updater);
                    if !drain_report.report.errors.is_empty() {
                        anyhow::bail!(
                            "Failed to drain pending index updates: {}",
                            drain_report.report.errors.join("; ")
                        );
                    }
                    let mut index = source
                        .memory_index
                        .write()
                        .map_err(|_| anyhow::anyhow!("Memory index lock poisoned"))?;
                    index.reload_from_database(database)?;
                    return Ok(index.generation());
                }
                let index = source
                    .memory_index
                    .read()
                    .map_err(|_| anyhow::anyhow!("Memory index lock poisoned"))?;
                Ok(index.generation())
            }
            Self::Ipc(source) => {
                source.client.drain_pending_queue()?;
                source.client.get_index_generation()
            }
        }
    }

    /// Dispatch a daemon control action (`rescan`, `pause`, `resume`, `prune`).
    ///
    /// # Errors
    /// Returns an error when running offline without a daemon or if the daemon rejects the action.
    pub fn daemon_action(&self, action: DaemonAction) -> Result<()> {
        match self {
            Self::InProcess(source) => {
                let Some(ref control) = source.daemon_control else {
                    anyhow::bail!("Daemon is not running (serving offline from filefind.redb)");
                };
                match action {
                    DaemonAction::Rescan => control.trigger_rescan(),
                    DaemonAction::Pause => control.pause(),
                    DaemonAction::Resume => control.resume(),
                    DaemonAction::Prune => control.trigger_prune(),
                }
            }
            Self::Ipc(source) => match action {
                DaemonAction::Rescan => source.client.rescan(),
                DaemonAction::Pause => source.client.pause(),
                DaemonAction::Resume => source.client.resume(),
                DaemonAction::Prune => source.client.prune(),
            },
        }
    }

    /// Reconcile completed filesystem moves and removals into the selected `filefind.redb` and [`MemoryIndex`].
    #[must_use]
    pub fn reconcile_path_changes(&self, changes: &[PathChange]) -> ReconcileOutcome {
        if changes.is_empty() {
            return ReconcileOutcome::UpToDate;
        }
        match self {
            Self::InProcess(source) => source.reconcile_changes(changes),
            Self::Ipc(source) => {
                let database = match Database::open(&source.database_path) {
                    Ok(database) => database,
                    Err(error) => {
                        return ReconcileOutcome::Failed(format!(
                            "File action completed on disk, but opening index database {} failed: {error}",
                            source.database_path.display()
                        ));
                    }
                };
                if let Err(error) = enqueue(&database, changes, false) {
                    return ReconcileOutcome::Failed(format!(
                        "File action completed on disk, but queueing index updates failed: {error}"
                    ));
                }
                match source.client.drain_pending_queue() {
                    Ok(()) => ReconcileOutcome::UpToDate,
                    Err(error) => ReconcileOutcome::Pending(format!(
                        "File action completed on disk and changes were queued in the index database, \
                         but immediate daemon refresh failed: {error}"
                    )),
                }
            }
        }
    }
}

/// Format a [`DaemonStateInfo`] variant into its lowercase API string.
const fn format_daemon_state(state: DaemonStateInfo) -> &'static str {
    match state {
        DaemonStateInfo::Stopped => "stopped",
        DaemonStateInfo::Starting => "starting",
        DaemonStateInfo::Running => "running",
        DaemonStateInfo::Scanning => "scanning",
        DaemonStateInfo::Stopping => "stopping",
    }
}

#[cfg(test)]
mod test_in_process_source_refresh_and_sync {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use filefind_common::ipc::DaemonStatus;

    use super::*;

    struct CountingDaemonControl {
        sync_calls: AtomicUsize,
        drain_calls: AtomicUsize,
    }

    impl DaemonControl for CountingDaemonControl {
        fn get_status(&self) -> DaemonStatus {
            DaemonStatus::default()
        }

        fn trigger_rescan(&self) -> Result<()> {
            Ok(())
        }

        fn pause(&self) -> Result<()> {
            Ok(())
        }

        fn resume(&self) -> Result<()> {
            Ok(())
        }

        fn trigger_prune(&self) -> Result<()> {
            Ok(())
        }

        fn drain_pending_queue(&self) -> Result<()> {
            self.drain_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn sync_before_read(&self) {
            self.sync_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn in_process_source_invokes_sync_before_read_and_returns_refreshed_generation() {
        let mut index = MemoryIndex::new();
        index.set_generation(42);
        let shared = Arc::new(RwLock::new(index));
        let control = Arc::new(CountingDaemonControl {
            sync_calls: AtomicUsize::new(0),
            drain_calls: AtomicUsize::new(0),
        });
        let source = WebDataSource::InProcess(InProcessSource::embedded_daemon(
            Arc::clone(&shared),
            None,
            None,
            Arc::clone(&control) as Arc<dyn DaemonControl>,
        ));

        let _ = source.contains_path("/missing").unwrap();
        assert!(control.sync_calls.load(Ordering::SeqCst) >= 1);

        let generation = source.refresh().unwrap();
        assert_eq!(generation, 42);
        assert_eq!(control.drain_calls.load(Ordering::SeqCst), 1);
    }
}

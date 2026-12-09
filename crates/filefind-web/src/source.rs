//! Data source abstraction backing `filefind-web` across embedded daemon, IPC, and offline modes.
//!
//! [`WebDataSource`] unifies three operating modes behind one interface:
//! - [`DataSourceKind::EmbeddedDaemon`]: Shares `filefindd`'s live `Arc<RwLock<MemoryIndex>>` in-process.
//! - [`DataSourceKind::DaemonIpc`]: Queries a running `filefindd` over 4-byte-framed postcard IPC.
//! - [`DataSourceKind::OfflineDatabase`]: Loads `filefind.redb` directly into a local `MemoryIndex`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cli_tools_common::PathChange;
use filefind_common::{
    AnalyticsQuery, DaemonStateInfo, DaemonStatus, Database, DirectoryListQuery, DirectoryListing, DirectoryRollup,
    IPC_QUERY_TIMEOUT, IndexAnalytics, IndexUpdater, IpcClient, MemoryIndex, VolumeStats, WebSearchFilter,
    WebSearchPage, drain_pending, enqueue, pending_count,
};
use serde::{Deserialize, Serialize};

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

/// Backend data source operating mode reported to the frontend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataSourceKind {
    /// Embedded inside `filefindd`, sharing `Arc<RwLock<MemoryIndex>>` with zero extra RAM.
    EmbeddedDaemon,
    /// Standalone web server querying a running `filefindd` over postcard IPC.
    DaemonIpc,
    /// Standalone web server reading `filefind.redb` directly while the daemon is stopped.
    OfflineDatabase,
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
            daemon_control: Some(daemon_control),
            cache: AnalyticsCache::new(),
            source_kind: DataSourceKind::EmbeddedDaemon,
        }
    }

    /// Create a standalone in-process data source loaded from a `filefind.redb` database file.
    ///
    /// Drains any pending external path changes before loading the [`MemoryIndex`] snapshot.
    ///
    /// # Errors
    /// Returns an error if opening the database or loading the index fails.
    pub fn open_offline(database_path: PathBuf) -> Result<Self> {
        if !cfg!(test)
            && let Ok(Some(updater)) = IndexUpdater::open_default()
        {
            let _ = drain_pending(&updater);
        }
        let database = Arc::new(
            Database::open(&database_path)
                .with_context(|| format!("Failed to open filefind database at {}", database_path.display()))?,
        );
        let memory_index = MemoryIndex::load_from_database(&database)?;
        Ok(Self {
            memory_index: Arc::new(RwLock::new(memory_index)),
            database_path: Some(database_path),
            database: Some(database),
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
            daemon_control: None,
            cache: AnalyticsCache::new(),
            source_kind: DataSourceKind::OfflineDatabase,
        }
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
        let analytics = Arc::new(index.compute_analytics_with_rollup(volume_id, current_unix_seconds(), &rollup));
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
            let analytics = Arc::new(index.compute_analytics_with_rollup(
                query.volume_id,
                current_unix_seconds(),
                &computed_rollup,
            ));
            self.cache
                .insert_in_process(query.volume_id, generation, Arc::clone(&computed_rollup), analytics);
            computed_rollup
        };
        Ok(index.list_directory_with_rollup(query, &rollup))
    }

    /// Apply completed filesystem path changes to the local database and in-memory index.
    fn reconcile_changes(&self, changes: &[PathChange]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        if let Some(ref database) = self.database {
            for change in changes {
                match change {
                    PathChange::Removed { path, is_directory } => {
                        let path_str = path.to_string_lossy();
                        if *is_directory {
                            let _ = database.delete_files_under_path(&path_str);
                        } else {
                            let _ = database.delete_file_by_path(&path_str);
                        }
                    }
                    PathChange::Moved { from, to, is_directory } => {
                        let old_path = from.to_string_lossy();
                        let new_path = to.to_string_lossy();
                        let new_name = to
                            .file_name()
                            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
                        if *is_directory {
                            let _ = database.reconcile_moved_directory(&old_path, &new_path, &new_name);
                        } else {
                            let _ = database.update_file_path(&old_path, &new_path, &new_name);
                        }
                    }
                }
            }
        }
        let mut index = self
            .memory_index
            .write()
            .map_err(|_| anyhow::anyhow!("Memory index lock poisoned"))?;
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
                        let _ = index.update_file_path(&old_path, &new_path, &new_name);
                    }
                }
            }
        }
        drop(index);
        Ok(())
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
                    now_unix: current_unix_seconds(),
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

    /// Return whether `full_path` is currently present in the index.
    ///
    /// # Errors
    /// Returns an error if checking the index or daemon fails.
    pub fn contains_path(&self, full_path: &str) -> Result<bool> {
        match self {
            Self::InProcess(source) => {
                let index = source
                    .memory_index
                    .read()
                    .map_err(|_| anyhow::anyhow!("Memory index lock poisoned"))?;
                Ok(index.contains_path(full_path))
            }
            Self::Ipc(source) => {
                let page = source.client.web_search(WebSearchFilter {
                    query: full_path.to_string(),
                    mode: filefind_common::SearchMode::Path,
                    case_sensitive: false,
                    match_all: true,
                    expand_dots: false,
                    page: 0,
                    page_size: 20,
                    ..WebSearchFilter::default()
                })?;
                Ok(page
                    .entries
                    .iter()
                    .any(|entry| entry.full_path.eq_ignore_ascii_case(full_path)))
            }
        }
    }

    /// Refresh the active index (drains pending changes or reloads offline `filefind.redb`).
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
                    if !cfg!(test)
                        && let Ok(Some(updater)) = IndexUpdater::open_default()
                    {
                        let _ = drain_pending(&updater);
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

    /// Reconcile completed filesystem moves and removals into `filefind.redb` and [`MemoryIndex`].
    ///
    /// # Errors
    /// Returns an error if persisting or queueing the path changes fails.
    pub fn reconcile_path_changes(&self, changes: &[PathChange]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        match self {
            Self::InProcess(source) => source.reconcile_changes(changes),
            Self::Ipc(source) => {
                let database = Database::open(&source.database_path)?;
                let _ = enqueue(&database, changes, false)?;
                // Trigger an immediate drain on the running daemon so the UI reflects changes immediately.
                let _ = source.client.drain_pending_queue();
                Ok(())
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

/// Return the current system time as Unix seconds.
fn current_unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
}

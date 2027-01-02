//! IPC server for daemon communication.
//!
//! This module provides the server-side implementation of the IPC protocol,
//! allowing clients (CLI, tray app) to control and query the daemon.
//!
//! Uses postcard binary serialization for efficient, compact messages.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use anyhow::{Context, Result};
use cli_tools_common::PathChange;
use cli_tools_common::ipc::{IpcAccess, IpcListener, IpcListenerOptions, IpcStream};
use cli_tools_common::unix_now_seconds;
use filefind_web::DaemonControl;
use filefind_web::source::AnalyticsCache;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use filefind_common::{
    AnalyticsQuery, Config, DaemonCommand, DaemonResponse, DaemonStateInfo, DaemonStatus, Database, DirectoryListQuery,
    DirectoryRollup, IndexAnalytics, IndexScope, IndexUpdater, MemoryIndex, VolumeStatsEntry, get_ipc_path,
    index_queue,
};

/// Atomic wrapper for daemon state.
pub struct AtomicDaemonState(AtomicU8);

/// Shared state that the IPC server uses to report daemon status and serve live index queries.
pub struct IpcServerState {
    /// Current daemon state.
    pub state: AtomicDaemonState,
    /// Whether indexing is paused.
    pub is_paused: AtomicBool,
    /// Number of indexed files.
    pub indexed_files: AtomicU64,
    /// Number of indexed directories.
    pub indexed_directories: AtomicU64,
    /// Number of running USN monitors and live watches, which only the daemon sets.
    pub monitored_volumes: AtomicU64,
    /// Number of queued external path changes awaiting drain.
    pub pending_changes: AtomicUsize,
    /// Daemon start time.
    pub start_time: Instant,
    /// Compact in-memory mirror of the active index queried concurrently by IPC and embedded web clients.
    pub memory_index: Arc<RwLock<MemoryIndex>>,
    /// Lazy generation-keyed analytics and directory rollup cache shared across IPC web queries.
    analytics_cache: AnalyticsCache,
    /// Strictly monotonic generation counter stamped onto every published snapshot and delta.
    published_generation: AtomicU64,
    /// Durable database revision reflected by the currently published [`MemoryIndex`].
    published_revision: AtomicU64,
    /// Optional live database context attached once the daemon opens `filefind.redb`.
    sync_context: RwLock<Option<LiveSyncContext>>,
    /// Directory moves and removals drained during read synchronization awaiting `DirectoryPathCache` updates.
    drained_directory_changes: Mutex<Vec<PathChange>>,
}

/// Bridge exposing daemon control actions to an embedded `filefind-web` server.
pub struct EmbeddedDaemonControl {
    /// Shared daemon status and live index state.
    state: Arc<IpcServerState>,
    /// Non-blocking channel delivering control commands to the daemon loop.
    command_sender: mpsc::Sender<IpcToDaemon>,
}

/// IPC server that handles client connections.
///
/// Cloning shares the state, the command channel, and the shutdown signal,
/// so each connected client can be served on its own thread.
#[derive(Clone)]
pub struct IpcServer {
    /// Shared state for reporting daemon status.
    state: Arc<IpcServerState>,
    /// Channel to send commands to the daemon.
    command_sender: mpsc::Sender<IpcToDaemon>,
    /// Shutdown signal.
    shutdown: Arc<AtomicBool>,
    /// Custom pipe/socket path. When `None`, uses the default from [`get_ipc_path`].
    pipe_path: Option<PathBuf>,
}

/// Live database handle and user configuration used by [`IpcServerState`] to drain queued changes
/// and publish newer committed database revisions before answering read queries.
#[derive(Clone)]
struct LiveSyncContext {
    /// Shared handle to the daemon's `filefind.redb` database.
    database: Arc<Database>,
    /// User configuration used when draining queued external path changes.
    config: Config,
}

/// Commands that can be sent to the daemon from the IPC server.
#[derive(Debug)]
pub enum IpcToDaemon {
    /// Request to stop the daemon.
    Stop,
    /// Request to rescan.
    Rescan,
    /// Request to pause indexing.
    Pause,
    /// Request to resume indexing.
    Resume,
    /// Request to prune missing entries from the database.
    Prune,
    /// Request to drain queued external path changes immediately.
    DrainPendingQueue,
}

impl AtomicDaemonState {
    /// Create a new atomic daemon state.
    #[must_use]
    pub const fn new(state: DaemonStateInfo) -> Self {
        Self(AtomicU8::new(Self::state_to_u8(state)))
    }

    /// Load the current state.
    #[must_use]
    pub fn load(&self) -> DaemonStateInfo {
        Self::u8_to_state(self.0.load(Ordering::Relaxed))
    }

    /// Store a new state.
    pub fn store(&self, state: DaemonStateInfo) {
        self.0.store(Self::state_to_u8(state), Ordering::Relaxed);
    }

    /// Convert daemon state to u8 for atomic storage.
    const fn state_to_u8(state: DaemonStateInfo) -> u8 {
        match state {
            DaemonStateInfo::Stopped => 0,
            DaemonStateInfo::Starting => 1,
            DaemonStateInfo::Running => 2,
            DaemonStateInfo::Scanning => 3,
            DaemonStateInfo::Stopping => 4,
        }
    }

    /// Convert u8 to daemon state.
    const fn u8_to_state(value: u8) -> DaemonStateInfo {
        match value {
            1 => DaemonStateInfo::Starting,
            2 => DaemonStateInfo::Running,
            3 => DaemonStateInfo::Scanning,
            4 => DaemonStateInfo::Stopping,
            // 0 and any other value default to Stopped
            _ => DaemonStateInfo::Stopped,
        }
    }
}

impl IpcServerState {
    /// Create a new IPC server state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: AtomicDaemonState::new(DaemonStateInfo::Stopped),
            is_paused: AtomicBool::new(false),
            indexed_files: AtomicU64::new(0),
            indexed_directories: AtomicU64::new(0),
            monitored_volumes: AtomicU64::new(0),
            pending_changes: AtomicUsize::new(0),
            start_time: Instant::now(),
            memory_index: Arc::new(RwLock::new(MemoryIndex::new())),
            analytics_cache: AnalyticsCache::new(),
            published_generation: AtomicU64::new(0),
            published_revision: AtomicU64::new(0),
            sync_context: RwLock::new(None),
            drained_directory_changes: Mutex::new(Vec::new()),
        }
    }

    /// Attach the live database handle and user configuration so read requests can verify freshness.
    pub fn attach_database(&self, database: Arc<Database>, config: Config) {
        let mut guard = self
            .sync_context
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(LiveSyncContext { database, config });
    }

    /// Take any queued directory changes drained on IPC or web reader threads so the daemon can update its path cache.
    pub fn take_drained_directory_changes(&self) -> Vec<PathChange> {
        let mut guard = self
            .drained_directory_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *guard)
    }

    /// Record drained directory changes so the daemon loop can apply them to its `DirectoryPathCache`.
    pub fn record_drained_directory_changes(&self, changes: Vec<PathChange>) {
        if changes.is_empty() {
            return;
        }
        let mut pending = self
            .drained_directory_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.extend(changes);
    }

    /// Return the durable database revision currently reflected by the published in-memory index.
    #[cfg(test)]
    #[must_use]
    pub fn published_revision(&self) -> u64 {
        self.published_revision.load(Ordering::Acquire)
    }

    /// Get the current daemon status.
    #[must_use]
    pub fn get_status(&self) -> DaemonStatus {
        let index_generation = self
            .memory_index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation();
        DaemonStatus {
            state: self.state.load(),
            indexed_files: self.indexed_files.load(Ordering::Relaxed),
            indexed_directories: self.indexed_directories.load(Ordering::Relaxed),
            monitored_volumes: self.monitored_volumes.load(Ordering::Relaxed) as u32,
            uptime_seconds: self.start_time.elapsed().as_secs(),
            is_paused: self.is_paused.load(Ordering::Relaxed),
            index_generation,
            pending_changes: self.pending_changes.load(Ordering::Relaxed),
        }
    }

    /// Update file counts from database.
    pub fn update_from_database(&self, database: &Database) {
        if let Ok(stats) = database.get_stats() {
            self.indexed_files.store(stats.total_files, Ordering::Relaxed);
            self.indexed_directories
                .store(stats.total_directories, Ordering::Relaxed);
        }
    }

    /// Update file counts from the in-memory index in constant time.
    pub fn update_from_memory_index(&self) {
        let stats = self
            .memory_index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_stats();
        self.indexed_files.store(stats.total_files, Ordering::Relaxed);
        self.indexed_directories
            .store(stats.total_directories, Ordering::Relaxed);
    }

    /// Install `fresh` as the published in-memory index unless a newer durable revision is already published.
    ///
    /// Stamps a strictly monotonic generation so derived analytics and directory rollups always invalidate
    /// when a new snapshot is published. Returns `true` when `fresh` was installed.
    pub fn publish_snapshot(&self, mut fresh: MemoryIndex) -> bool {
        let stats = {
            let mut guard = self
                .memory_index
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let fresh_revision = fresh.durable_revision();
            if fresh_revision < guard.durable_revision() {
                return false;
            }
            let next_generation = self
                .published_generation
                .fetch_add(1, Ordering::AcqRel)
                .saturating_add(1);
            fresh.set_generation(next_generation);
            let stats = fresh.get_stats();
            *guard = fresh;
            drop(guard);
            self.published_revision.store(fresh_revision, Ordering::Release);
            stats
        };
        self.indexed_files.store(stats.total_files, Ordering::Relaxed);
        self.indexed_directories
            .store(stats.total_directories, Ordering::Relaxed);
        true
    }

    /// Reload the in-memory index from `database` without blocking readers during the read pass,
    /// then publish it atomically if its durable revision is not older than the published revision.
    ///
    /// # Errors
    /// Returns an error if reading from `database` fails.
    pub fn reload_memory_index(&self, database: &Database) -> Result<bool> {
        let fresh = MemoryIndex::load_from_database(database)?;
        Ok(self.publish_snapshot(fresh))
    }

    /// Reload and publish a fresh snapshot only if `database` holds a newer durable revision.
    ///
    /// On warm steady-state reads this performs one lightweight metadata lookup with no full reload.
    ///
    /// # Errors
    /// Returns an error if checking the revision or reloading from `database` fails.
    pub fn sync_if_stale(&self, database: &Database) -> Result<bool> {
        let durable_revision = database.index_revision()?;
        if durable_revision > self.published_revision.load(Ordering::Acquire) {
            self.reload_memory_index(database)
        } else {
            Ok(false)
        }
    }

    /// Publish an in-place delta only when `committed_revision` matches the exact next revision
    /// after the currently published snapshot and no newer durable revision exists in `database`.
    /// Otherwise skip already represented deltas or reload a single consistent snapshot from `database`.
    ///
    /// # Errors
    /// Returns an error if reading the database revision or falling back to a full reload fails.
    pub fn publish_delta_or_reload(
        &self,
        database: &Database,
        committed_revision: Option<u64>,
        apply_delta: impl FnOnce(&mut MemoryIndex),
    ) -> Result<()> {
        let durable_revision = database.index_revision()?;
        let needs_reload = {
            let mut guard = self
                .memory_index
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let current_revision = guard.durable_revision();
            if let Some(target_revision) = committed_revision
                && target_revision == current_revision.saturating_add(1)
                && durable_revision == target_revision
            {
                apply_delta(&mut guard);
                let next_generation = self
                    .published_generation
                    .fetch_add(1, Ordering::AcqRel)
                    .saturating_add(1);
                guard.set_generation(next_generation);
                guard.set_durable_revision(target_revision);
                let stats = guard.get_stats();
                drop(guard);
                self.published_revision.store(target_revision, Ordering::Release);
                self.indexed_files.store(stats.total_files, Ordering::Relaxed);
                self.indexed_directories
                    .store(stats.total_directories, Ordering::Relaxed);
                false
            } else {
                drop(guard);
                durable_revision > current_revision
            }
        };

        if needs_reload {
            let _ = self.reload_memory_index(database)?;
        }
        Ok(())
    }

    /// Ensure any queued external path changes and newer committed database revisions are published
    /// before answering a read query.
    pub fn ensure_published_for_read(&self) {
        let context = self
            .sync_context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(context) = context else {
            return;
        };

        match index_queue::pending_count(&context.database) {
            Ok(0) => {
                self.pending_changes.store(0, Ordering::Relaxed);
            }
            Ok(count) => {
                self.pending_changes.store(count, Ordering::Relaxed);
                let updater = IndexUpdater::from_shared_database(
                    Arc::clone(&context.database),
                    IndexScope::from_daemon_config(&context.config.daemon),
                );
                let drain = index_queue::drain_pending(&updater);
                self.record_drained_directory_changes(drain.directory_changes);
                if drain.batches > 0 {
                    info!(
                        "Applied {} queued index change batch(es) before read: {} moved, {} removed, {} added, {} unchanged",
                        drain.batches,
                        drain.report.moved,
                        drain.report.removed,
                        drain.report.added,
                        drain.report.not_indexed
                    );
                }
                for error in &drain.report.errors {
                    warn!("Queued index change failed before read: {error}");
                }
                if let Ok(remaining) = index_queue::pending_count(&context.database) {
                    self.pending_changes.store(remaining, Ordering::Relaxed);
                }
            }
            Err(error) => {
                warn!("Failed to check queued index changes before read: {error:#}");
            }
        }

        if let Err(error) = self.sync_if_stale(&context.database) {
            warn!("Failed to synchronize published index snapshot before read: {error:#}");
        }
    }
}

impl Default for IpcServerState {
    fn default() -> Self {
        Self::new()
    }
}

impl EmbeddedDaemonControl {
    /// Create a new embedded daemon control adapter for `filefind-web`.
    #[must_use]
    pub const fn new(state: Arc<IpcServerState>, command_sender: mpsc::Sender<IpcToDaemon>) -> Self {
        Self { state, command_sender }
    }
}

impl DaemonControl for EmbeddedDaemonControl {
    fn get_status(&self) -> DaemonStatus {
        self.state.get_status()
    }

    fn trigger_rescan(&self) -> Result<()> {
        self.command_sender
            .try_send(IpcToDaemon::Rescan)
            .context("Failed to queue daemon rescan command")
    }

    fn pause(&self) -> Result<()> {
        self.command_sender
            .try_send(IpcToDaemon::Pause)
            .context("Failed to queue daemon pause command")?;
        self.state.is_paused.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn resume(&self) -> Result<()> {
        self.command_sender
            .try_send(IpcToDaemon::Resume)
            .context("Failed to queue daemon resume command")?;
        self.state.is_paused.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn trigger_prune(&self) -> Result<()> {
        self.command_sender
            .try_send(IpcToDaemon::Prune)
            .context("Failed to queue daemon prune command")
    }

    fn drain_pending_queue(&self) -> Result<()> {
        self.state.ensure_published_for_read();
        self.command_sender
            .try_send(IpcToDaemon::DrainPendingQueue)
            .context("Failed to queue pending-change drain command")
    }

    fn sync_before_read(&self) {
        self.state.ensure_published_for_read();
    }
}

impl IpcServer {
    /// Create a new IPC server.
    #[must_use]
    pub const fn new(
        state: Arc<IpcServerState>,
        command_sender: mpsc::Sender<IpcToDaemon>,
        shutdown: Arc<AtomicBool>,
    ) -> Self {
        Self {
            state,
            command_sender,
            shutdown,
            pipe_path: None,
        }
    }

    /// Set a custom pipe/socket path for this server.
    ///
    /// When set, the server listens on this path instead of the default.
    /// Primarily useful for integration testing with isolated pipe names.
    #[must_use]
    pub fn with_pipe_path(mut self, path: PathBuf) -> Self {
        self.pipe_path = Some(path);
        self
    }

    /// Start the IPC server and report startup readiness or bind failure on `ready_sender`.
    ///
    /// This runs in a dedicated thread and handles incoming client connections.
    pub fn run_blocking_with_ready(&self, ready_sender: &SyncSender<Result<()>>) {
        info!("Starting IPC server");

        let pipe_path = self.effective_pipe_path();
        let options = IpcListenerOptions {
            // The tray app and the CLI also connect when the daemon runs elevated.
            access: IpcAccess::InteractiveUsers,
            read_timeout: filefind_common::ipc::IPC_TIMEOUT,
            write_timeout: filefind_common::IPC_QUERY_TIMEOUT,
        };
        let listener = match IpcListener::bind(pipe_path, options) {
            Ok(listener) => listener,
            Err(error) => {
                let error = error.context(format!(
                    "Failed to listen on {}, another daemon may already be running",
                    pipe_path.display()
                ));
                error!("{error:#}");
                let _ = ready_sender.send(Err(error));
                return;
            }
        };

        info!("IPC server listening on: {}", pipe_path.display());
        let _ = ready_sender.send(Ok(()));

        let server = self.clone();
        listener.serve(
            &self.shutdown,
            |error| warn!("IPC server error: {error:#}"),
            move |stream| {
                debug!("Client connected to IPC server");
                if let Err(error) = server.handle_client(stream) {
                    warn!("Error handling client: {error}");
                }
            },
        );
        info!("IPC server shutting down");
    }

    /// Get the effective pipe/socket path.
    ///
    /// Returns the custom path if set, otherwise the default from [`get_ipc_path`].
    fn effective_pipe_path(&self) -> &Path {
        self.pipe_path.as_deref().unwrap_or_else(|| get_ipc_path().as_path())
    }

    /// Answer the one command of a connected client.
    fn handle_client(&self, mut stream: &IpcStream) -> Result<()> {
        let response = match DaemonCommand::read_from(&mut stream) {
            Ok(command) => {
                debug!("Received command: {:?}", command);
                self.handle_command_sync(command)
            }
            Err(error) => {
                warn!("Failed to parse command from IPC client: {error}");
                DaemonResponse::Error(format!("Invalid command: failed to read/parse IPC message: {error}"))
            }
        };
        response.write_to(&mut stream)
    }

    /// Handle a daemon command synchronously and return a response.
    fn handle_command_sync(&self, command: DaemonCommand) -> DaemonResponse {
        match command {
            DaemonCommand::Ping => DaemonResponse::Pong,
            DaemonCommand::GetStatus => {
                self.state.ensure_published_for_read();
                DaemonResponse::Status(self.state.get_status())
            }
            DaemonCommand::Stop => self.forward_control_command(IpcToDaemon::Stop, "stop"),
            DaemonCommand::Rescan => self.forward_control_command(IpcToDaemon::Rescan, "rescan"),
            DaemonCommand::Pause => {
                let response = self.forward_control_command(IpcToDaemon::Pause, "pause");
                if matches!(response, DaemonResponse::Ok) {
                    self.state.is_paused.store(true, Ordering::Relaxed);
                }
                response
            }
            DaemonCommand::Resume => {
                let response = self.forward_control_command(IpcToDaemon::Resume, "resume");
                if matches!(response, DaemonResponse::Ok) {
                    self.state.is_paused.store(false, Ordering::Relaxed);
                }
                response
            }
            DaemonCommand::Prune => self.forward_control_command(IpcToDaemon::Prune, "prune"),
            DaemonCommand::DrainPendingQueue => {
                self.state.ensure_published_for_read();
                self.forward_control_command(IpcToDaemon::DrainPendingQueue, "drain pending queue")
            }
            DaemonCommand::Search(query) => {
                debug!("Received search query: {:?}", query);
                self.state.ensure_published_for_read();
                let index = self
                    .state
                    .memory_index
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match index.execute_search(&query) {
                    Ok(results) => DaemonResponse::SearchResults(results),
                    Err(error) => DaemonResponse::Error(format!("Search failed: {error}")),
                }
            }
            DaemonCommand::FindDuplicates(query) => {
                debug!("Received duplicate search query: {:?}", query);
                self.state.ensure_published_for_read();
                let index = self
                    .state
                    .memory_index
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                DaemonResponse::DuplicateGroups(index.execute_duplicates(&query))
            }
            DaemonCommand::GetIndexStats => {
                self.state.ensure_published_for_read();
                let index = self
                    .state
                    .memory_index
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                DaemonResponse::IndexStats(index.get_stats())
            }
            DaemonCommand::GetVolumes => {
                self.state.ensure_published_for_read();
                let index = self
                    .state
                    .memory_index
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                DaemonResponse::Volumes(index.get_all_volumes())
            }
            DaemonCommand::GetVolumeStats { volume_id } => {
                self.state.ensure_published_for_read();
                self.handle_volume_stats_request(volume_id)
            }
            DaemonCommand::GetIndexGeneration => {
                self.state.ensure_published_for_read();
                let generation = self
                    .state
                    .memory_index
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .generation();
                DaemonResponse::IndexGeneration(generation)
            }
            DaemonCommand::WebSearch(filter) => {
                self.state.ensure_published_for_read();
                self.handle_web_search_request(&filter)
            }
            DaemonCommand::GetAnalytics(query) => {
                self.state.ensure_published_for_read();
                self.handle_analytics_request(&query)
            }
            DaemonCommand::ListDirectory(query) => {
                self.state.ensure_published_for_read();
                self.handle_list_directory_request(&query)
            }
            DaemonCommand::GetFileByPath(full_path) => {
                self.state.ensure_published_for_read();
                self.handle_get_file_by_path_request(&full_path)
            }
        }
    }

    /// Look up one entry by exact stored full path in the published memory index.
    fn handle_get_file_by_path_request(&self, full_path: &str) -> DaemonResponse {
        let index = self
            .state
            .memory_index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        DaemonResponse::FileEntry(index.get_file_by_path(full_path))
    }

    /// Forward an IPC control command to the daemon main loop.
    fn forward_control_command(&self, command: IpcToDaemon, label: &str) -> DaemonResponse {
        info!("Received {label} command");
        if self.command_sender.blocking_send(command).is_ok() {
            DaemonResponse::Ok
        } else {
            DaemonResponse::Error(format!("Failed to send {label} command"))
        }
    }

    /// Answer a filtered paginated `WebSearch` IPC request.
    fn handle_web_search_request(&self, filter: &filefind_common::WebSearchFilter) -> DaemonResponse {
        debug!("Received web search request");
        let index = self
            .state
            .memory_index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match index.search_filtered(filter) {
            Ok(page) => DaemonResponse::WebSearchResults(page),
            Err(error) => DaemonResponse::Error(format!("Web search failed: {error}")),
        }
    }

    /// Answer a `GetAnalytics` IPC request using the lazy generation-keyed cache.
    fn handle_analytics_request(&self, query: &AnalyticsQuery) -> DaemonResponse {
        debug!("Received analytics request: {query:?}");
        let (_, analytics) = self.cached_analytics(query.volume_id, Some(query.now_unix));
        DaemonResponse::Analytics(Box::new((*analytics).clone()))
    }

    /// Answer a `ListDirectory` IPC request using one consistent snapshot and directory rollup.
    fn handle_list_directory_request(&self, query: &DirectoryListQuery) -> DaemonResponse {
        debug!("Received list directory request: {query:?}");
        let index = self
            .state
            .memory_index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let generation = index.generation();
        let rollup = if let Some((cached_rollup, _)) =
            self.state.analytics_cache.get_in_process(query.volume_id, generation)
        {
            cached_rollup
        } else {
            let now_unix = unix_now_seconds();
            let computed_rollup = Arc::new(index.compute_directory_rollup(query.volume_id));
            let analytics = Arc::new(index.compute_analytics_with_rollup(query.volume_id, now_unix, &computed_rollup));
            self.state.analytics_cache.insert_in_process(
                query.volume_id,
                generation,
                Arc::clone(&computed_rollup),
                analytics,
            );
            computed_rollup
        };
        let listing = index.list_directory_with_rollup(query, &rollup);
        drop(index);
        DaemonResponse::DirectoryListing(listing)
    }

    /// Return or lazily compute the `(DirectoryRollup, IndexAnalytics)` pair for `volume_id`.
    fn cached_analytics(
        &self,
        volume_id: Option<i64>,
        requested_now: Option<i64>,
    ) -> (Arc<DirectoryRollup>, Arc<IndexAnalytics>) {
        let generation = self
            .state
            .memory_index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation();
        if let Some(cached) = self.state.analytics_cache.get_in_process(volume_id, generation) {
            return cached;
        }
        let now_unix = requested_now
            .filter(|timestamp| *timestamp > 0)
            .unwrap_or_else(unix_now_seconds);
        let (computed_generation, rollup, analytics) = {
            let index = self
                .state
                .memory_index
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let actual_gen = index.generation();
            let rollup = index.compute_directory_rollup(volume_id);
            let analytics = index.compute_analytics_with_rollup(volume_id, now_unix, &rollup);
            drop(index);
            (actual_gen, Arc::new(rollup), Arc::new(analytics))
        };
        self.state.analytics_cache.insert_in_process(
            volume_id,
            computed_generation,
            Arc::clone(&rollup),
            Arc::clone(&analytics),
        );
        (rollup, analytics)
    }

    /// Answer a `GetVolumeStats` IPC request from the in-memory index.
    fn handle_volume_stats_request(&self, volume_id: Option<i64>) -> DaemonResponse {
        debug!("Received volume stats request: {volume_id:?}");
        let entries = {
            let index = self
                .state
                .memory_index
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            volume_id.map_or_else(
                || {
                    let mut list: Vec<VolumeStatsEntry> = index
                        .get_all_volume_stats()
                        .into_iter()
                        .map(|(id, stats)| VolumeStatsEntry { volume_id: id, stats })
                        .collect();
                    list.sort_by_key(|entry| entry.volume_id);
                    list
                },
                |id| {
                    vec![VolumeStatsEntry {
                        volume_id: id,
                        stats: index.get_volume_stats(id),
                    }]
                },
            )
        };
        DaemonResponse::VolumeStats(entries)
    }
}

/// Spawn the IPC server as a background thread and wait until its endpoint is bound.
///
/// # Errors
/// Returns an error if the IPC endpoint cannot be acquired (for example when another daemon is already running).
#[expect(dead_code, reason = "used by callers without an embedded web server")]
pub fn spawn_ipc_server(state: Arc<IpcServerState>, shutdown: Arc<AtomicBool>) -> Result<mpsc::Receiver<IpcToDaemon>> {
    spawn_ipc_server_with_path(state, shutdown, None)
}

/// Spawn the IPC server and return both the command sender (for embedded web control) and receiver.
///
/// # Errors
/// Returns an error if the IPC endpoint cannot be bound or owned exclusively.
pub fn spawn_ipc_server_with_control(
    state: Arc<IpcServerState>,
    shutdown: Arc<AtomicBool>,
) -> Result<(mpsc::Sender<IpcToDaemon>, mpsc::Receiver<IpcToDaemon>)> {
    spawn_ipc_server_inner(state, shutdown, None)
}

/// Spawn the IPC server as a background thread with an optional custom pipe path and wait for readiness.
///
/// When `pipe_path` is `None`, the server listens on the default path.
///
/// # Errors
/// Returns an error if the IPC endpoint cannot be bound or owned exclusively.
pub fn spawn_ipc_server_with_path(
    state: Arc<IpcServerState>,
    shutdown: Arc<AtomicBool>,
    pipe_path: Option<PathBuf>,
) -> Result<mpsc::Receiver<IpcToDaemon>> {
    let (_sender, receiver) = spawn_ipc_server_inner(state, shutdown, pipe_path)?;
    Ok(receiver)
}

/// Internal helper that spawns the IPC server thread and returns both ends of the daemon command channel.
fn spawn_ipc_server_inner(
    state: Arc<IpcServerState>,
    shutdown: Arc<AtomicBool>,
    pipe_path: Option<PathBuf>,
) -> Result<(mpsc::Sender<IpcToDaemon>, mpsc::Receiver<IpcToDaemon>)> {
    let (command_sender, command_receiver) = mpsc::channel(32);
    let (ready_sender, ready_receiver) = std::sync::mpsc::sync_channel(1);

    let mut server = IpcServer::new(state, command_sender.clone(), shutdown);
    if let Some(path) = pipe_path {
        server = server.with_pipe_path(path);
    }

    std::thread::Builder::new()
        .name("ipc-server".to_string())
        .spawn(move || {
            server.run_blocking_with_ready(&ready_sender);
        })
        .context("Failed to spawn IPC server thread")?;

    ready_receiver
        .recv()
        .context("IPC server thread exited before reporting readiness")??;

    Ok((command_sender, command_receiver))
}

#[cfg(test)]
mod tests {
    use std::thread;

    use filefind_common::{FileEntry, IndexedVolume, VolumeType};

    use super::*;

    #[test]
    fn test_atomic_daemon_state() {
        let state = AtomicDaemonState::new(DaemonStateInfo::Stopped);
        assert_eq!(state.load(), DaemonStateInfo::Stopped);

        state.store(DaemonStateInfo::Running);
        assert_eq!(state.load(), DaemonStateInfo::Running);

        state.store(DaemonStateInfo::Scanning);
        assert_eq!(state.load(), DaemonStateInfo::Scanning);
    }

    #[test]
    fn test_atomic_daemon_state_all_states() {
        let state = AtomicDaemonState::new(DaemonStateInfo::Stopped);

        // Test all state transitions
        for daemon_state in [
            DaemonStateInfo::Stopped,
            DaemonStateInfo::Starting,
            DaemonStateInfo::Running,
            DaemonStateInfo::Scanning,
            DaemonStateInfo::Stopping,
        ] {
            state.store(daemon_state);
            assert_eq!(state.load(), daemon_state);
        }
    }

    #[test]
    fn test_daemon_state_info_conversion() {
        let states = [
            DaemonStateInfo::Stopped,
            DaemonStateInfo::Starting,
            DaemonStateInfo::Running,
            DaemonStateInfo::Scanning,
            DaemonStateInfo::Stopping,
        ];

        for state in states {
            let value: u8 = AtomicDaemonState::state_to_u8(state);
            let converted: DaemonStateInfo = AtomicDaemonState::u8_to_state(value);
            assert_eq!(state, converted);
        }
    }

    #[test]
    fn test_state_to_u8_values() {
        assert_eq!(AtomicDaemonState::state_to_u8(DaemonStateInfo::Stopped), 0);
        assert_eq!(AtomicDaemonState::state_to_u8(DaemonStateInfo::Starting), 1);
        assert_eq!(AtomicDaemonState::state_to_u8(DaemonStateInfo::Running), 2);
        assert_eq!(AtomicDaemonState::state_to_u8(DaemonStateInfo::Scanning), 3);
        assert_eq!(AtomicDaemonState::state_to_u8(DaemonStateInfo::Stopping), 4);
    }

    #[test]
    fn test_u8_to_state_values() {
        assert_eq!(AtomicDaemonState::u8_to_state(0), DaemonStateInfo::Stopped);
        assert_eq!(AtomicDaemonState::u8_to_state(1), DaemonStateInfo::Starting);
        assert_eq!(AtomicDaemonState::u8_to_state(2), DaemonStateInfo::Running);
        assert_eq!(AtomicDaemonState::u8_to_state(3), DaemonStateInfo::Scanning);
        assert_eq!(AtomicDaemonState::u8_to_state(4), DaemonStateInfo::Stopping);
    }

    #[test]
    fn test_u8_to_state_invalid_values() {
        // Invalid values should default to Stopped
        assert_eq!(AtomicDaemonState::u8_to_state(5), DaemonStateInfo::Stopped);
        assert_eq!(AtomicDaemonState::u8_to_state(100), DaemonStateInfo::Stopped);
        assert_eq!(AtomicDaemonState::u8_to_state(255), DaemonStateInfo::Stopped);
    }

    #[test]
    fn test_ipc_server_state_default() {
        let state = IpcServerState::default();
        assert_eq!(state.state.load(), DaemonStateInfo::Stopped);
        assert!(!state.is_paused.load(Ordering::Relaxed));
        assert_eq!(state.indexed_files.load(Ordering::Relaxed), 0);
        assert_eq!(state.indexed_directories.load(Ordering::Relaxed), 0);
        assert_eq!(state.monitored_volumes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_ipc_server_state_new() {
        let state = IpcServerState::new();

        assert_eq!(state.state.load(), DaemonStateInfo::Stopped);
        assert!(!state.is_paused.load(Ordering::Relaxed));
        assert_eq!(state.indexed_files.load(Ordering::Relaxed), 0);
        assert_eq!(state.indexed_directories.load(Ordering::Relaxed), 0);
        assert_eq!(state.monitored_volumes.load(Ordering::Relaxed), 0);
        // start_time should be initialized to now (roughly)
        assert!(state.start_time.elapsed().as_secs() < 1);
    }

    #[test]
    fn test_ipc_server_state_get_status() {
        let state = IpcServerState::new();
        state.state.store(DaemonStateInfo::Running);
        state.indexed_files.store(1000, Ordering::Relaxed);
        state.indexed_directories.store(100, Ordering::Relaxed);
        state.monitored_volumes.store(2, Ordering::Relaxed);

        let status = state.get_status();
        assert_eq!(status.state, DaemonStateInfo::Running);
        assert_eq!(status.indexed_files, 1000);
        assert_eq!(status.indexed_directories, 100);
        assert_eq!(status.monitored_volumes, 2);
        assert!(!status.is_paused);
    }

    #[test]
    fn test_ipc_server_state_get_status_paused() {
        let state = IpcServerState::new();
        state.state.store(DaemonStateInfo::Running);
        state.is_paused.store(true, Ordering::Relaxed);

        let status = state.get_status();
        assert!(status.is_paused);
    }

    #[test]
    fn test_ipc_server_state_get_status_uptime() {
        let state = IpcServerState::new();

        // Wait a tiny bit to ensure uptime is > 0
        std::thread::sleep(std::time::Duration::from_millis(10));

        let status = state.get_status();
        // Uptime should be at least 0 (could be 0 if very fast)
        assert!(status.uptime_seconds < 10); // Should definitely be less than 10 seconds
    }

    #[test]
    fn test_ipc_server_state_large_values() {
        let state = IpcServerState::new();

        state.indexed_files.store(u64::MAX, Ordering::Relaxed);
        state.indexed_directories.store(u64::MAX, Ordering::Relaxed);
        state.monitored_volumes.store(u64::MAX, Ordering::Relaxed);

        let status = state.get_status();
        assert_eq!(status.indexed_files, u64::MAX);
        assert_eq!(status.indexed_directories, u64::MAX);
        // monitored_volumes is cast to u32
        assert_eq!(status.monitored_volumes, u32::MAX);
    }

    #[test]
    fn test_ipc_server_state_concurrent_updates() {
        let state = Arc::new(IpcServerState::new());

        let handles: Vec<_> = (0..4)
            .map(|index| {
                let state_clone = Arc::clone(&state);
                thread::spawn(move || {
                    for _ in 0..100 {
                        state_clone.indexed_files.fetch_add(1, Ordering::Relaxed);
                        state_clone.indexed_directories.fetch_add(1, Ordering::Relaxed);

                        // Toggle state
                        if index % 2 == 0 {
                            state_clone.state.store(DaemonStateInfo::Running);
                        } else {
                            state_clone.state.store(DaemonStateInfo::Scanning);
                        }
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("Thread panicked");
        }

        // Each of 4 threads added 100, so total should be 400
        assert_eq!(state.indexed_files.load(Ordering::Relaxed), 400);
        assert_eq!(state.indexed_directories.load(Ordering::Relaxed), 400);
    }

    #[test]
    fn test_ipc_server_state_update_is_paused() {
        let state = IpcServerState::new();

        assert!(!state.is_paused.load(Ordering::Relaxed));

        state.is_paused.store(true, Ordering::Relaxed);
        assert!(state.is_paused.load(Ordering::Relaxed));

        let status = state.get_status();
        assert!(status.is_paused);

        state.is_paused.store(false, Ordering::Relaxed);
        assert!(!state.is_paused.load(Ordering::Relaxed));
    }

    #[test]
    fn test_ipc_server_state_state_transitions() {
        let state = IpcServerState::new();

        // Simulate typical lifecycle
        assert_eq!(state.state.load(), DaemonStateInfo::Stopped);

        state.state.store(DaemonStateInfo::Starting);
        assert_eq!(state.state.load(), DaemonStateInfo::Starting);

        state.state.store(DaemonStateInfo::Scanning);
        assert_eq!(state.state.load(), DaemonStateInfo::Scanning);

        state.state.store(DaemonStateInfo::Running);
        assert_eq!(state.state.load(), DaemonStateInfo::Running);

        state.state.store(DaemonStateInfo::Stopping);
        assert_eq!(state.state.load(), DaemonStateInfo::Stopping);

        state.state.store(DaemonStateInfo::Stopped);
        assert_eq!(state.state.load(), DaemonStateInfo::Stopped);
    }

    #[test]
    fn test_atomic_daemon_state_default_is_stopped() {
        let state = AtomicDaemonState::new(DaemonStateInfo::Stopped);
        assert_eq!(state.load(), DaemonStateInfo::Stopped);
    }

    #[test]
    fn test_ipc_server_state_monitored_volumes_increment() {
        let state = IpcServerState::new();

        state.monitored_volumes.store(0, Ordering::Relaxed);
        assert_eq!(state.monitored_volumes.load(Ordering::Relaxed), 0);

        state.monitored_volumes.fetch_add(1, Ordering::Relaxed);
        assert_eq!(state.monitored_volumes.load(Ordering::Relaxed), 1);

        state.monitored_volumes.fetch_add(5, Ordering::Relaxed);
        assert_eq!(state.monitored_volumes.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn test_daemon_state_info_debug() {
        let state = DaemonStateInfo::Running;
        let debug_str = format!("{state:?}");
        assert!(debug_str.contains("Running"));
    }

    #[test]
    fn test_ipc_to_daemon_debug() {
        let command = IpcToDaemon::Stop;
        let debug_str = format!("{command:?}");
        assert!(debug_str.contains("Stop"));
    }

    #[test]
    fn test_ipc_server_state_zero_uptime_immediately() {
        let state = IpcServerState::new();
        let status = state.get_status();

        // Uptime should be 0 or very close to 0 immediately after creation
        assert!(status.uptime_seconds < 2);
    }

    #[test]
    fn test_ipc_server_new() {
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, _receiver) = mpsc::channel(32);

        let _server = IpcServer::new(Arc::clone(&state), sender, Arc::clone(&shutdown));

        // Server should be constructable without panic
        assert!(!shutdown.load(Ordering::Relaxed));
        assert_eq!(state.state.load(), DaemonStateInfo::Stopped);
    }

    #[test]
    fn test_ipc_server_with_pipe_path() {
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, _receiver) = mpsc::channel(32);

        let custom_path = PathBuf::from(r"\\.\pipe\filefind-test-custom");
        let server =
            IpcServer::new(Arc::clone(&state), sender, Arc::clone(&shutdown)).with_pipe_path(custom_path.clone());

        assert_eq!(server.effective_pipe_path(), &custom_path);
    }

    #[test]
    fn test_ipc_server_effective_pipe_path_default() {
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, _receiver) = mpsc::channel(32);

        let server = IpcServer::new(state, sender, shutdown);
        assert_eq!(server.effective_pipe_path(), filefind_common::get_ipc_path());
    }

    #[test]
    fn test_handle_command_sync_ping() {
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, _receiver) = mpsc::channel(32);
        let server = IpcServer::new(state, sender, shutdown);

        let response = server.handle_command_sync(DaemonCommand::Ping);
        assert!(matches!(response, DaemonResponse::Pong));
    }

    #[test]
    fn test_handle_command_sync_get_status() {
        let state = Arc::new(IpcServerState::new());
        state.state.store(DaemonStateInfo::Running);
        state.indexed_files.store(42, Ordering::Relaxed);
        state.indexed_directories.store(7, Ordering::Relaxed);
        state.monitored_volumes.store(2, Ordering::Relaxed);

        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, _receiver) = mpsc::channel(32);
        let server = IpcServer::new(Arc::clone(&state), sender, shutdown);

        let response = server.handle_command_sync(DaemonCommand::GetStatus);
        match response {
            DaemonResponse::Status(status) => {
                assert_eq!(status.state, DaemonStateInfo::Running);
                assert_eq!(status.indexed_files, 42);
                assert_eq!(status.indexed_directories, 7);
                assert_eq!(status.monitored_volumes, 2);
                assert!(!status.is_paused);
            }
            other => panic!("Expected Status response, got {other:?}"),
        }
    }

    #[test]
    fn test_handle_command_sync_get_status_paused() {
        let state = Arc::new(IpcServerState::new());
        state.state.store(DaemonStateInfo::Running);
        state.is_paused.store(true, Ordering::Relaxed);

        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, _receiver) = mpsc::channel(32);
        let server = IpcServer::new(Arc::clone(&state), sender, shutdown);

        let response = server.handle_command_sync(DaemonCommand::GetStatus);
        match response {
            DaemonResponse::Status(status) => {
                assert!(status.is_paused);
            }
            other => panic!("Expected Status response, got {other:?}"),
        }
    }

    #[test]
    fn test_handle_command_sync_stop() {
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, mut receiver) = mpsc::channel(32);
        let server = IpcServer::new(state, sender, shutdown);

        let response = server.handle_command_sync(DaemonCommand::Stop);
        assert!(matches!(response, DaemonResponse::Ok));

        // Verify the command was sent through the channel
        let command = receiver.try_recv().expect("Should have received a command");
        assert!(matches!(command, IpcToDaemon::Stop));
    }

    #[test]
    fn test_handle_command_sync_rescan() {
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, mut receiver) = mpsc::channel(32);
        let server = IpcServer::new(state, sender, shutdown);

        let response = server.handle_command_sync(DaemonCommand::Rescan);
        assert!(matches!(response, DaemonResponse::Ok));

        let command = receiver.try_recv().expect("Should have received a command");
        assert!(matches!(command, IpcToDaemon::Rescan));
    }

    #[test]
    fn test_handle_command_sync_pause() {
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, mut receiver) = mpsc::channel(32);
        let server = IpcServer::new(Arc::clone(&state), sender, shutdown);

        // Initially not paused
        assert!(!state.is_paused.load(Ordering::Relaxed));

        let response = server.handle_command_sync(DaemonCommand::Pause);
        assert!(matches!(response, DaemonResponse::Ok));

        // State should reflect paused
        assert!(state.is_paused.load(Ordering::Relaxed));

        let command = receiver.try_recv().expect("Should have received a command");
        assert!(matches!(command, IpcToDaemon::Pause));
    }

    #[test]
    fn test_handle_command_sync_resume() {
        let state = Arc::new(IpcServerState::new());
        state.is_paused.store(true, Ordering::Relaxed);

        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, mut receiver) = mpsc::channel(32);
        let server = IpcServer::new(Arc::clone(&state), sender, shutdown);

        let response = server.handle_command_sync(DaemonCommand::Resume);
        assert!(matches!(response, DaemonResponse::Ok));

        // State should reflect resumed
        assert!(!state.is_paused.load(Ordering::Relaxed));

        let command = receiver.try_recv().expect("Should have received a command");
        assert!(matches!(command, IpcToDaemon::Resume));
    }

    #[test]
    fn test_handle_command_sync_prune() {
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, mut receiver) = mpsc::channel(32);
        let server = IpcServer::new(state, sender, shutdown);

        let response = server.handle_command_sync(DaemonCommand::Prune);
        assert!(matches!(response, DaemonResponse::Ok));

        let command = receiver.try_recv().expect("Should have received a command");
        assert!(matches!(command, IpcToDaemon::Prune));
    }

    #[test]
    fn test_handle_command_sync_stop_with_dropped_receiver() {
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel(32);

        // Drop the receiver so the sender will fail
        drop(receiver);

        let server = IpcServer::new(state, sender, shutdown);

        let response = server.handle_command_sync(DaemonCommand::Stop);
        match response {
            DaemonResponse::Error(message) => {
                assert!(message.contains("Failed to send stop command"), "Got: {message}");
            }
            other => panic!("Expected Error response, got {other:?}"),
        }
    }

    #[test]
    fn test_handle_command_sync_rescan_with_dropped_receiver() {
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel(32);
        drop(receiver);

        let server = IpcServer::new(state, sender, shutdown);

        let response = server.handle_command_sync(DaemonCommand::Rescan);
        match response {
            DaemonResponse::Error(message) => {
                assert!(message.contains("Failed to send rescan command"), "Got: {message}");
            }
            other => panic!("Expected Error response, got {other:?}"),
        }
    }

    #[test]
    fn test_handle_command_sync_pause_with_dropped_receiver() {
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel(32);
        drop(receiver);

        let server = IpcServer::new(Arc::clone(&state), sender, shutdown);

        let response = server.handle_command_sync(DaemonCommand::Pause);
        match response {
            DaemonResponse::Error(message) => {
                assert!(message.contains("Failed to send pause command"), "Got: {message}");
            }
            other => panic!("Expected Error response, got {other:?}"),
        }

        // is_paused should NOT have been set because the send failed
        assert!(!state.is_paused.load(Ordering::Relaxed));
    }

    #[test]
    fn test_handle_command_sync_resume_with_dropped_receiver() {
        let state = Arc::new(IpcServerState::new());
        state.is_paused.store(true, Ordering::Relaxed);

        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel(32);
        drop(receiver);

        let server = IpcServer::new(Arc::clone(&state), sender, shutdown);

        let response = server.handle_command_sync(DaemonCommand::Resume);
        match response {
            DaemonResponse::Error(message) => {
                assert!(message.contains("Failed to send resume command"), "Got: {message}");
            }
            other => panic!("Expected Error response, got {other:?}"),
        }

        // is_paused should still be true because the send failed
        assert!(state.is_paused.load(Ordering::Relaxed));
    }

    #[test]
    fn test_handle_command_sync_prune_with_dropped_receiver() {
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel(32);
        drop(receiver);

        let server = IpcServer::new(state, sender, shutdown);

        let response = server.handle_command_sync(DaemonCommand::Prune);
        match response {
            DaemonResponse::Error(message) => {
                assert!(message.contains("Failed to send prune command"), "Got: {message}");
            }
            other => panic!("Expected Error response, got {other:?}"),
        }
    }

    #[test]
    fn test_handle_command_sync_multiple_commands_sequentially() {
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, mut receiver) = mpsc::channel(32);
        let server = IpcServer::new(Arc::clone(&state), sender, shutdown);

        // Send a sequence of commands
        assert!(matches!(
            server.handle_command_sync(DaemonCommand::Ping),
            DaemonResponse::Pong
        ));
        assert!(matches!(
            server.handle_command_sync(DaemonCommand::Pause),
            DaemonResponse::Ok
        ));
        assert!(matches!(
            server.handle_command_sync(DaemonCommand::GetStatus),
            DaemonResponse::Status(_)
        ));
        assert!(matches!(
            server.handle_command_sync(DaemonCommand::Resume),
            DaemonResponse::Ok
        ));
        assert!(matches!(
            server.handle_command_sync(DaemonCommand::Stop),
            DaemonResponse::Ok
        ));

        // Verify commands arrived in order (Ping and GetStatus don't send to channel)
        let cmd1 = receiver.try_recv().expect("Should have Pause");
        assert!(matches!(cmd1, IpcToDaemon::Pause));

        let cmd2 = receiver.try_recv().expect("Should have Resume");
        assert!(matches!(cmd2, IpcToDaemon::Resume));

        let cmd3 = receiver.try_recv().expect("Should have Stop");
        assert!(matches!(cmd3, IpcToDaemon::Stop));

        // No more commands
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn test_update_from_database() {
        let state = IpcServerState::new();
        let database = Database::open_in_memory().expect("Failed to create in-memory database");

        // Initially zero
        assert_eq!(state.indexed_files.load(Ordering::Relaxed), 0);
        assert_eq!(state.indexed_directories.load(Ordering::Relaxed), 0);
        assert_eq!(state.monitored_volumes.load(Ordering::Relaxed), 0);

        // Update from empty database
        state.update_from_database(&database);

        // Should remain zero for an empty database
        assert_eq!(state.indexed_files.load(Ordering::Relaxed), 0);
        assert_eq!(state.indexed_directories.load(Ordering::Relaxed), 0);
        assert_eq!(state.monitored_volumes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_update_from_database_with_data() {
        let state = IpcServerState::new();
        let database = Database::open_in_memory().expect("Failed to create in-memory database");

        // Insert a volume
        let volume = IndexedVolume {
            id: None,
            serial_number: "TEST-1234".to_string(),
            label: Some("TestVol".to_string()),
            mount_point: "C:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        // Insert a file entry
        let file_entry = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "test.txt".to_string(),
            full_path: "C:\\test.txt".to_string(),
            size: 100,
            is_directory: false,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database.insert_file(&file_entry).expect("Failed to insert file");

        // Insert a directory entry
        let dir_entry = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "docs".to_string(),
            full_path: "C:\\docs".to_string(),
            size: 0,
            is_directory: true,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database.insert_file(&dir_entry).expect("Failed to insert directory");

        state.update_from_database(&database);

        assert_eq!(state.indexed_files.load(Ordering::Relaxed), 1);
        assert_eq!(state.indexed_directories.load(Ordering::Relaxed), 1);
        assert_eq!(
            state.monitored_volumes.load(Ordering::Relaxed),
            0,
            "an indexed volume is not a monitored one"
        );
    }

    #[test]
    fn test_ipc_to_daemon_all_variants_debug() {
        // Ensure all variants have distinct debug representations
        let variants = [
            IpcToDaemon::Stop,
            IpcToDaemon::Rescan,
            IpcToDaemon::Pause,
            IpcToDaemon::Resume,
            IpcToDaemon::Prune,
        ];

        let debug_strings: Vec<String> = variants.iter().map(|variant| format!("{variant:?}")).collect();

        assert!(debug_strings[0].contains("Stop"));
        assert!(debug_strings[1].contains("Rescan"));
        assert!(debug_strings[2].contains("Pause"));
        assert!(debug_strings[3].contains("Resume"));
        assert!(debug_strings[4].contains("Prune"));

        // All should be unique
        for (index, debug_str) in debug_strings.iter().enumerate() {
            for (other_index, other) in debug_strings.iter().enumerate() {
                if index != other_index {
                    assert_ne!(debug_str, other, "IpcToDaemon debug strings should be unique");
                }
            }
        }
    }

    #[test]
    fn test_ipc_server_state_get_status_reflects_updates() {
        let state = IpcServerState::new();

        // Set various values
        state.state.store(DaemonStateInfo::Scanning);
        state.indexed_files.store(5000, Ordering::Relaxed);
        state.indexed_directories.store(300, Ordering::Relaxed);
        state.monitored_volumes.store(3, Ordering::Relaxed);
        state.is_paused.store(true, Ordering::Relaxed);

        let status = state.get_status();
        assert_eq!(status.state, DaemonStateInfo::Scanning);
        assert_eq!(status.indexed_files, 5000);
        assert_eq!(status.indexed_directories, 300);
        assert_eq!(status.monitored_volumes, 3);
        assert!(status.is_paused);

        // Update values and verify status changes
        state.state.store(DaemonStateInfo::Running);
        state.is_paused.store(false, Ordering::Relaxed);

        let status2 = state.get_status();
        assert_eq!(status2.state, DaemonStateInfo::Running);
        assert!(!status2.is_paused);
    }

    #[test]
    fn test_handle_command_sync_status_during_scanning() {
        let state = Arc::new(IpcServerState::new());
        state.state.store(DaemonStateInfo::Scanning);
        state.indexed_files.store(10_000, Ordering::Relaxed);

        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, _receiver) = mpsc::channel(32);
        let server = IpcServer::new(Arc::clone(&state), sender, shutdown);

        let response = server.handle_command_sync(DaemonCommand::GetStatus);
        match response {
            DaemonResponse::Status(status) => {
                assert_eq!(status.state, DaemonStateInfo::Scanning);
                assert_eq!(status.indexed_files, 10_000);
            }
            other => panic!("Expected Status response, got {other:?}"),
        }
    }

    #[test]
    fn test_handle_command_sync_pause_then_resume() {
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, mut receiver) = mpsc::channel(32);
        let server = IpcServer::new(Arc::clone(&state), sender, shutdown);

        // Pause
        let response = server.handle_command_sync(DaemonCommand::Pause);
        assert!(matches!(response, DaemonResponse::Ok));
        assert!(state.is_paused.load(Ordering::Relaxed));

        // Verify status reflects paused
        let status_response = server.handle_command_sync(DaemonCommand::GetStatus);
        match status_response {
            DaemonResponse::Status(status) => assert!(status.is_paused),
            other => panic!("Expected Status response, got {other:?}"),
        }

        // Resume
        let response = server.handle_command_sync(DaemonCommand::Resume);
        assert!(matches!(response, DaemonResponse::Ok));
        assert!(!state.is_paused.load(Ordering::Relaxed));

        // Verify status reflects resumed
        let status_response = server.handle_command_sync(DaemonCommand::GetStatus);
        match status_response {
            DaemonResponse::Status(status) => assert!(!status.is_paused),
            other => panic!("Expected Status response, got {other:?}"),
        }

        // Drain channel
        let cmd1 = receiver.try_recv().expect("Should have Pause");
        assert!(matches!(cmd1, IpcToDaemon::Pause));
        let cmd2 = receiver.try_recv().expect("Should have Resume");
        assert!(matches!(cmd2, IpcToDaemon::Resume));
    }

    /// Generate a batch of test [`FileEntry`] values for a given volume and index range.
    fn make_test_file_entries(volume_id: i64, range: std::ops::Range<usize>) -> Vec<FileEntry> {
        range
            .map(|index| FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: format!("file{index}.txt"),
                full_path: format!("D:\\file{index}.txt"),
                size: 50,
                is_directory: false,
                created_time: None,
                modified_time: None,
                mft_reference: None,
            })
            .collect()
    }

    #[test]
    fn test_ipc_server_state_update_from_database_multiple_times() {
        let state = IpcServerState::new();
        let mut database = Database::open_in_memory().expect("Failed to create in-memory database");

        let volume = IndexedVolume {
            id: None,
            serial_number: "SN-5678".to_string(),
            label: None,
            mount_point: "D:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        // Insert files in batch
        let entries = make_test_file_entries(volume_id, 0..10);
        database.insert_files_batch(&entries).expect("Failed to insert batch");

        state.update_from_database(&database);
        assert_eq!(state.indexed_files.load(Ordering::Relaxed), 10);

        // Insert more files and update again
        let more_entries = make_test_file_entries(volume_id, 10..15);
        database
            .insert_files_batch(&more_entries)
            .expect("Failed to insert more files");

        state.update_from_database(&database);
        assert_eq!(state.indexed_files.load(Ordering::Relaxed), 15);
    }

    // Integration tests.
    // These tests start a real IPC server and connect real clients through named pipes
    // (Windows) or Unix domain sockets (other platforms).

    /// Generate a unique pipe/socket path for an integration test.
    ///
    /// Each test gets its own path to avoid conflicts when tests run in parallel.
    fn unique_pipe_path(test_name: &str) -> PathBuf {
        #[cfg(windows)]
        {
            PathBuf::from(format!(r"\\.\pipe\filefind-test-{}-{}", test_name, std::process::id()))
        }
        #[cfg(not(windows))]
        {
            std::env::temp_dir().join(format!("filefind-test-{}-{}.sock", test_name, std::process::id()))
        }
    }

    /// Helper: start an IPC server on a unique pipe and return the pieces needed to interact with it from the test.
    ///
    /// Returns `(pipe_path, server_state, shutdown_flag, command_receiver)`.
    fn start_test_server(
        test_name: &str,
    ) -> (
        PathBuf,
        Arc<IpcServerState>,
        Arc<AtomicBool>,
        mpsc::Receiver<IpcToDaemon>,
    ) {
        let pipe_path = unique_pipe_path(test_name);
        let state = Arc::new(IpcServerState::new());
        let shutdown = Arc::new(AtomicBool::new(false));

        let receiver = spawn_ipc_server_with_path(Arc::clone(&state), Arc::clone(&shutdown), Some(pipe_path.clone()))
            .expect("IPC server should bind");

        (pipe_path, state, shutdown, receiver)
    }

    /// Helper: create an `IpcClient` pointed at a test pipe.
    fn test_client(pipe_path: &Path) -> filefind_common::IpcClient {
        filefind_common::IpcClient::new().with_pipe_path(pipe_path.to_path_buf())
    }

    /// Send a command with retries to handle the brief window between named pipe instances
    /// where no pipe exists on Windows.
    ///
    /// The server destroys the old pipe and creates a new one after each client,
    /// so a client connecting during that gap gets "file not found".
    /// This helper retries with short back-off to tolerate that race.
    fn send_command_retry(
        client: &filefind_common::IpcClient,
        command: &DaemonCommand,
        max_attempts: u32,
    ) -> anyhow::Result<DaemonResponse> {
        let mut last_error = None;
        for attempt in 0..max_attempts {
            match client.send_command(command.clone()) {
                Ok(response) => return Ok(response),
                Err(error) => {
                    last_error = Some(error);
                    // Exponential back-off: 50ms, 100ms, 200ms, …
                    std::thread::sleep(std::time::Duration::from_millis(50 << attempt));
                }
            }
        }
        Err(last_error.expect("at least one attempt"))
    }

    /// Helper: shut down a test server and wait briefly for the thread to exit.
    fn stop_test_server(shutdown: &Arc<AtomicBool>, pipe_path: &Path) {
        shutdown.store(true, Ordering::Relaxed);
        // On Windows the server thread may be blocked in ConnectNamedPipe.
        // Opening a throwaway connection unblocks it so the thread can see the shutdown flag and exit.
        #[cfg(windows)]
        {
            let _ = std::fs::OpenOptions::new().read(true).write(true).open(pipe_path);
        }
        // On Unix the non-blocking accept loop notices the flag on its own.
        #[cfg(not(windows))]
        let _ = pipe_path;
        std::thread::sleep(std::time::Duration::from_millis(300));
    }

    // --- Ping / Pong ---

    #[test]
    #[cfg(windows)]
    fn test_integration_a_silent_client_does_not_block_the_next_one() {
        let (pipe_path, _state, shutdown, _receiver) = start_test_server("silent_client");
        let silent = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe_path)
            .expect("the silent client should connect");

        let (sender, receiver) = std::sync::mpsc::channel();
        let ping_path = pipe_path.clone();
        std::thread::spawn(move || {
            let _ = sender.send(send_command_retry(&test_client(&ping_path), &DaemonCommand::Ping, 3));
        });
        let response = receiver.recv_timeout(std::time::Duration::from_secs(5));

        drop(silent);
        assert!(
            matches!(response, Ok(Ok(DaemonResponse::Pong))),
            "a client that never writes blocked the server: {response:?}"
        );
        stop_test_server(&shutdown, &pipe_path);
    }

    #[test]
    fn test_integration_server_ping_pong() {
        let (pipe_path, _state, shutdown, _receiver) = start_test_server("ping_pong");

        let client = test_client(&pipe_path);
        let response = client.send_command(DaemonCommand::Ping).expect("Ping should succeed");

        assert!(
            matches!(response, DaemonResponse::Pong),
            "Expected Pong, got {response:?}"
        );

        stop_test_server(&shutdown, &pipe_path);
    }

    // --- is_daemon_running ---

    #[test]
    fn test_integration_is_daemon_running() {
        let (pipe_path, _state, shutdown, _receiver) = start_test_server("is_running");

        let client = test_client(&pipe_path);
        assert!(client.is_daemon_running(), "Daemon should appear running");

        stop_test_server(&shutdown, &pipe_path);
    }

    #[cfg(windows)]
    #[test]
    fn test_integration_second_server_on_same_pipe_is_rejected() {
        let (pipe_path, _state, shutdown, _receiver) = start_test_server("duplicate_pipe");

        let duplicate = spawn_ipc_server_with_path(
            Arc::new(IpcServerState::new()),
            Arc::new(AtomicBool::new(false)),
            Some(pipe_path.clone()),
        );
        assert!(duplicate.is_err(), "A second server must not share the pipe");

        let client = test_client(&pipe_path);
        for _ in 0..5 {
            assert!(
                client.is_daemon_running(),
                "Back-to-back clients should always find the pipe"
            );
        }

        stop_test_server(&shutdown, &pipe_path);
    }

    // --- GetStatus ---

    #[test]
    fn test_integration_get_status() {
        let (pipe_path, state, shutdown, _receiver) = start_test_server("get_status");

        // Configure some state before querying.
        state.state.store(DaemonStateInfo::Running);
        state.indexed_files.store(42_000, Ordering::Relaxed);
        state.indexed_directories.store(1_234, Ordering::Relaxed);
        state.monitored_volumes.store(3, Ordering::Relaxed);

        let client = test_client(&pipe_path);
        let status = client.get_status().expect("get_status should succeed");

        assert_eq!(status.state, DaemonStateInfo::Running);
        assert_eq!(status.indexed_files, 42_000);
        assert_eq!(status.indexed_directories, 1_234);
        assert_eq!(status.monitored_volumes, 3);
        assert!(!status.is_paused);
        // Uptime should be tiny (server just started).
        assert!(status.uptime_seconds < 10);

        stop_test_server(&shutdown, &pipe_path);
    }

    // --- Stop command ---

    #[test]
    fn test_integration_stop_command() {
        let (pipe_path, _state, shutdown, mut receiver) = start_test_server("stop_cmd");

        let client = test_client(&pipe_path);
        client.stop_daemon().expect("stop_daemon should succeed");

        // The server should have forwarded the command through the channel.
        let command = receiver.try_recv().expect("Should have received Stop");
        assert!(matches!(command, IpcToDaemon::Stop));

        stop_test_server(&shutdown, &pipe_path);
    }

    // --- Rescan command ---

    #[test]
    fn test_integration_rescan_command() {
        let (pipe_path, _state, shutdown, mut receiver) = start_test_server("rescan_cmd");

        let client = test_client(&pipe_path);
        client.rescan().expect("rescan should succeed");

        let command = receiver.try_recv().expect("Should have received Rescan");
        assert!(matches!(command, IpcToDaemon::Rescan));

        stop_test_server(&shutdown, &pipe_path);
    }

    // --- Pause / Resume ---

    #[test]
    fn test_integration_pause_and_resume() {
        let (pipe_path, state, shutdown, mut receiver) = start_test_server("pause_resume");

        let client = test_client(&pipe_path);

        // Initially not paused.
        assert!(!state.is_paused.load(Ordering::Relaxed));

        // Pause
        client.pause().expect("pause should succeed");
        assert!(state.is_paused.load(Ordering::Relaxed));

        let command = receiver.try_recv().expect("Should have received Pause");
        assert!(matches!(command, IpcToDaemon::Pause));

        // Confirm status reflects paused (retry to handle pipe recreation gap).
        let response = send_command_retry(&client, &DaemonCommand::GetStatus, 5).expect("get_status after pause");
        match response {
            DaemonResponse::Status(status) => assert!(status.is_paused),
            other => panic!("Expected Status, got {other:?}"),
        }

        // Resume (retry to handle pipe recreation gap).
        let response = send_command_retry(&client, &DaemonCommand::Resume, 5).expect("resume should succeed");
        assert!(matches!(response, DaemonResponse::Ok));
        assert!(!state.is_paused.load(Ordering::Relaxed));

        let command = receiver.try_recv().expect("Should have received Resume");
        assert!(matches!(command, IpcToDaemon::Resume));

        let response = send_command_retry(&client, &DaemonCommand::GetStatus, 5).expect("get_status after resume");
        match response {
            DaemonResponse::Status(status) => assert!(!status.is_paused),
            other => panic!("Expected Status, got {other:?}"),
        }

        stop_test_server(&shutdown, &pipe_path);
    }

    // --- Prune command ---

    #[test]
    fn test_integration_prune_command() {
        let (pipe_path, _state, shutdown, mut receiver) = start_test_server("prune_cmd");

        let client = test_client(&pipe_path);
        client.prune().expect("prune should succeed");

        let command = receiver.try_recv().expect("Should have received Prune");
        assert!(matches!(command, IpcToDaemon::Prune));

        stop_test_server(&shutdown, &pipe_path);
    }

    // --- Multiple sequential commands ---

    #[test]
    fn test_integration_all_commands_sequence() {
        let (pipe_path, state, shutdown, mut receiver) = start_test_server("all_cmds");

        state.state.store(DaemonStateInfo::Running);
        state.indexed_files.store(100, Ordering::Relaxed);

        let client = test_client(&pipe_path);

        // Ping
        let response = client.send_command(DaemonCommand::Ping).expect("Ping");
        assert!(matches!(response, DaemonResponse::Pong));

        // GetStatus (retry for pipe gap)
        let response = send_command_retry(&client, &DaemonCommand::GetStatus, 5).expect("GetStatus");
        match response {
            DaemonResponse::Status(status) => assert_eq!(status.indexed_files, 100),
            other => panic!("Expected Status, got {other:?}"),
        }

        // Pause (retry for pipe gap)
        let response = send_command_retry(&client, &DaemonCommand::Pause, 5).expect("Pause");
        assert!(matches!(response, DaemonResponse::Ok));
        let cmd = receiver.try_recv().expect("channel Pause");
        assert!(matches!(cmd, IpcToDaemon::Pause));

        // Resume (retry for pipe gap)
        let response = send_command_retry(&client, &DaemonCommand::Resume, 5).expect("Resume");
        assert!(matches!(response, DaemonResponse::Ok));
        let cmd = receiver.try_recv().expect("channel Resume");
        assert!(matches!(cmd, IpcToDaemon::Resume));

        // Rescan (retry for pipe gap)
        let response = send_command_retry(&client, &DaemonCommand::Rescan, 5).expect("Rescan");
        assert!(matches!(response, DaemonResponse::Ok));
        let cmd = receiver.try_recv().expect("channel Rescan");
        assert!(matches!(cmd, IpcToDaemon::Rescan));

        // Prune (retry for pipe gap)
        let response = send_command_retry(&client, &DaemonCommand::Prune, 5).expect("Prune");
        assert!(matches!(response, DaemonResponse::Ok));
        let cmd = receiver.try_recv().expect("channel Prune");
        assert!(matches!(cmd, IpcToDaemon::Prune));

        // Stop (retry for pipe gap, last since a real daemon would exit)
        let response = send_command_retry(&client, &DaemonCommand::Stop, 5).expect("Stop");
        assert!(matches!(response, DaemonResponse::Ok));
        let cmd = receiver.try_recv().expect("channel Stop");
        assert!(matches!(cmd, IpcToDaemon::Stop));

        stop_test_server(&shutdown, &pipe_path);
    }

    // --- Multiple clients connecting sequentially ---

    #[test]
    fn test_integration_multiple_clients_sequential() {
        let (pipe_path, _state, shutdown, _receiver) = start_test_server("multi_client");

        // Five separate clients, each doing a full connect-send-receive cycle.
        // Use retry to handle the gap between pipe instances.
        for index in 0..5 {
            let client = test_client(&pipe_path);
            let response = send_command_retry(&client, &DaemonCommand::Ping, 5)
                .unwrap_or_else(|error| panic!("Ping from client {index}: {error}"));
            assert!(
                matches!(response, DaemonResponse::Pong),
                "Client {index}: expected Pong, got {response:?}"
            );
        }

        stop_test_server(&shutdown, &pipe_path);
    }

    // --- Status reflects live state mutations ---

    #[test]
    fn test_integration_status_reflects_state_changes() {
        let (pipe_path, state, shutdown, _receiver) = start_test_server("state_changes");

        let client = test_client(&pipe_path);

        // Stopped → Starting → Running → Scanning → Stopping → Stopped
        let transitions = [
            DaemonStateInfo::Stopped,
            DaemonStateInfo::Starting,
            DaemonStateInfo::Running,
            DaemonStateInfo::Scanning,
            DaemonStateInfo::Stopping,
            DaemonStateInfo::Stopped,
        ];

        for expected_state in transitions {
            state.state.store(expected_state);
            let response = send_command_retry(&client, &DaemonCommand::GetStatus, 5).expect("get_status");
            match response {
                DaemonResponse::Status(status) => assert_eq!(
                    status.state, expected_state,
                    "Expected {expected_state}, got {}",
                    status.state
                ),
                other => panic!("Expected Status, got {other:?}"),
            }
        }

        stop_test_server(&shutdown, &pipe_path);
    }

    // --- File/directory counts update between queries ---

    #[test]
    fn test_integration_status_counts_update_live() {
        let (pipe_path, state, shutdown, _receiver) = start_test_server("counts_update");

        let client = test_client(&pipe_path);

        // Start with zeroes.
        let status = client.get_status().expect("initial status");
        assert_eq!(status.indexed_files, 0);
        assert_eq!(status.indexed_directories, 0);

        // Simulate indexing progress.
        state.indexed_files.store(10_000, Ordering::Relaxed);
        state.indexed_directories.store(500, Ordering::Relaxed);

        let response = send_command_retry(&client, &DaemonCommand::GetStatus, 5).expect("mid-scan status");
        match response {
            DaemonResponse::Status(status) => {
                assert_eq!(status.indexed_files, 10_000);
                assert_eq!(status.indexed_directories, 500);
            }
            other => panic!("Expected Status, got {other:?}"),
        }

        // More progress.
        state.indexed_files.store(1_000_000, Ordering::Relaxed);
        state.indexed_directories.store(50_000, Ordering::Relaxed);
        state.monitored_volumes.store(4, Ordering::Relaxed);

        let response = send_command_retry(&client, &DaemonCommand::GetStatus, 5).expect("final status");
        match response {
            DaemonResponse::Status(status) => {
                assert_eq!(status.indexed_files, 1_000_000);
                assert_eq!(status.indexed_directories, 50_000);
                assert_eq!(status.monitored_volumes, 4);
            }
            other => panic!("Expected Status, got {other:?}"),
        }

        stop_test_server(&shutdown, &pipe_path);
    }

    // --- Client to non-existent server returns error ---

    #[test]
    fn test_integration_client_no_server() {
        let pipe_path = unique_pipe_path("no_server");
        let client = test_client(&pipe_path);

        // No server is listening, so this should fail.
        assert!(!client.is_daemon_running());
        assert!(client.get_status().is_err());
        assert!(client.stop_daemon().is_err());
    }

    // --- Server shutdown stops accepting ---

    #[test]
    fn test_integration_server_shutdown() {
        let (pipe_path, _state, shutdown, _receiver) = start_test_server("shutdown");

        // Server is alive.
        let client = test_client(&pipe_path);
        assert!(client.is_daemon_running());

        // Signal shutdown and wake the server thread.
        shutdown.store(true, Ordering::Relaxed);

        // On Windows, open a throwaway connection to unblock ConnectNamedPipe.
        #[cfg(windows)]
        {
            let _ = std::fs::OpenOptions::new().read(true).write(true).open(&pipe_path);
        }

        // Give the server thread time to exit.
        std::thread::sleep(std::time::Duration::from_millis(500));

        // Now the server should no longer be reachable.
        // Retry a few times since the server thread may still be mid-teardown.
        let client_after = test_client(&pipe_path);
        let mut stopped = false;
        for _ in 0..5 {
            if !client_after.is_daemon_running() {
                stopped = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        assert!(stopped, "Server should be unreachable after shutdown");
    }

    // --- Concurrent clients from multiple threads ---

    #[test]
    fn test_integration_concurrent_clients() {
        let (pipe_path, _state, shutdown, _receiver) = start_test_server("concurrent");

        let mut handles = Vec::new();

        for thread_index in 0..4 {
            let path = pipe_path.clone();
            let handle = std::thread::spawn(move || {
                for iteration in 0..3 {
                    let client = test_client(&path);
                    let response = send_command_retry(&client, &DaemonCommand::Ping, 8)
                        .unwrap_or_else(|error| panic!("Thread {thread_index} iteration {iteration} failed: {error}"));
                    assert!(
                        matches!(response, DaemonResponse::Pong),
                        "Thread {thread_index} iteration {iteration}: expected Pong"
                    );
                }
            });
            handles.push(handle);
        }

        for handle in handles {
            handle.join().expect("Thread should not panic");
        }

        stop_test_server(&shutdown, &pipe_path);
    }

    // --- GetStatus with large counter values ---

    #[test]
    fn test_integration_status_large_values() {
        let (pipe_path, state, shutdown, _receiver) = start_test_server("large_values");

        state.state.store(DaemonStateInfo::Running);
        state.indexed_files.store(10_000_000_000, Ordering::Relaxed);
        state.indexed_directories.store(1_000_000_000, Ordering::Relaxed);
        state.monitored_volumes.store(26, Ordering::Relaxed);

        let client = test_client(&pipe_path);
        let status = client.get_status().expect("get_status with large values");

        assert_eq!(status.indexed_files, 10_000_000_000);
        assert_eq!(status.indexed_directories, 1_000_000_000);
        assert_eq!(status.monitored_volumes, 26);

        stop_test_server(&shutdown, &pipe_path);
    }
}

#[cfg(test)]
#[cfg(not(windows))]
mod test_unix_socket_ownership {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::{Duration, Instant};

    use filefind_common::IpcClient;
    use tempfile::tempdir;

    use super::*;

    fn wait_for_socket_removed(socket_path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while socket_path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn duplicate_start_cannot_displace_live_daemon_and_permissions_are_private() {
        let temp = tempdir().unwrap();
        let private_dir = temp.path().join("private");
        let socket_path = private_dir.join("daemon.sock");

        let state_first = Arc::new(IpcServerState::new());
        state_first.state.store(DaemonStateInfo::Running);
        state_first.indexed_files.store(42, Ordering::Relaxed);
        let shutdown_first = Arc::new(AtomicBool::new(false));
        let _receiver_first = spawn_ipc_server_with_path(
            Arc::clone(&state_first),
            Arc::clone(&shutdown_first),
            Some(socket_path.clone()),
        )
        .unwrap();

        let dir_mode = fs::metadata(&private_dir).unwrap().permissions().mode() & 0o777;
        let sock_mode = fs::symlink_metadata(&socket_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(sock_mode, 0o600);

        // Second start must fail immediately and leave the first daemon reachable.
        let state_second = Arc::new(IpcServerState::new());
        let shutdown_second = Arc::new(AtomicBool::new(false));
        let duplicate = spawn_ipc_server_with_path(
            Arc::clone(&state_second),
            Arc::clone(&shutdown_second),
            Some(socket_path.clone()),
        );
        assert!(duplicate.is_err());

        let client = IpcClient::new().with_pipe_path(socket_path.clone());
        let status = client.get_status().unwrap();
        assert_eq!(status.indexed_files, 42);

        // Clean stop removes the owned socket and allows a clean restart.
        shutdown_first.store(true, Ordering::Relaxed);
        wait_for_socket_removed(&socket_path);
        assert!(fs::symlink_metadata(&socket_path).is_err());

        let state_third = Arc::new(IpcServerState::new());
        state_third.state.store(DaemonStateInfo::Running);
        state_third.indexed_files.store(99, Ordering::Relaxed);
        let shutdown_third = Arc::new(AtomicBool::new(false));
        let _receiver_third = spawn_ipc_server_with_path(
            Arc::clone(&state_third),
            Arc::clone(&shutdown_third),
            Some(socket_path.clone()),
        )
        .unwrap();
        assert_eq!(client.get_status().unwrap().indexed_files, 99);

        shutdown_third.store(true, Ordering::Relaxed);
        wait_for_socket_removed(&socket_path);
    }

    #[test]
    fn recovers_stale_socket_and_preserves_regular_file_sentinel() {
        let temp = tempdir().unwrap();

        // Regular-file sentinel must never be unlinked.
        let sentinel_path = temp.path().join("sentinel.sock");
        fs::write(&sentinel_path, "do not delete").unwrap();
        let sentinel_result = spawn_ipc_server_with_path(
            Arc::new(IpcServerState::new()),
            Arc::new(AtomicBool::new(false)),
            Some(sentinel_path.clone()),
        );
        assert!(sentinel_result.is_err());
        assert_eq!(fs::read_to_string(&sentinel_path).unwrap(), "do not delete");

        // Stale socket left behind by a dead listener is recovered cleanly.
        let stale_path = temp.path().join("stale.sock");
        let stale_listener = UnixListener::bind(&stale_path).unwrap();
        drop(stale_listener);
        assert!(fs::symlink_metadata(&stale_path).is_ok());

        let shutdown = Arc::new(AtomicBool::new(false));
        let _receiver = spawn_ipc_server_with_path(
            Arc::new(IpcServerState::new()),
            Arc::clone(&shutdown),
            Some(stale_path.clone()),
        )
        .unwrap();
        let client = IpcClient::new().with_pipe_path(stale_path.clone());
        assert!(client.is_daemon_running());

        shutdown.store(true, Ordering::Relaxed);
        wait_for_socket_removed(&stale_path);
    }

    #[test]
    fn stalled_incomplete_client_does_not_block_subsequent_requests() {
        let temp = tempdir().unwrap();
        let socket_path = temp.path().join("bounded.sock");
        let shutdown = Arc::new(AtomicBool::new(false));
        let _receiver = spawn_ipc_server_with_path(
            Arc::new(IpcServerState::new()),
            Arc::clone(&shutdown),
            Some(socket_path.clone()),
        )
        .unwrap();

        // Connect and send only 1 byte of the 2-byte length prefix without closing.
        let mut stalled = UnixStream::connect(&socket_path).unwrap();
        stalled.write_all(&[0x01]).unwrap();

        // A subsequent real client succeeds once the server's bounded read timeout expires.
        let client = IpcClient::with_timeout(Duration::from_secs(5)).with_pipe_path(socket_path.clone());
        assert!(client.is_daemon_running());

        drop(stalled);
        shutdown.store(true, Ordering::Relaxed);
        wait_for_socket_removed(&socket_path);
    }
}

#[cfg(test)]
mod test_ipc_queries {
    use std::collections::HashMap;

    use filefind_common::{
        DuplicateOptions, DuplicatesQuery, FileEntry, IndexedVolume, IpcClient, SearchMode, SearchQuery, VolumeType,
    };

    use super::*;

    fn unique_query_pipe_path(name: &str) -> PathBuf {
        #[cfg(windows)]
        {
            PathBuf::from(format!(r"\\.\pipe\filefind-query-{name}-{}", std::process::id()))
        }
        #[cfg(not(windows))]
        {
            std::env::temp_dir().join(format!("filefind-query-{name}-{}.sock", std::process::id()))
        }
    }

    fn seed_state(state: &IpcServerState) -> (i64, i64) {
        let database = Database::open_in_memory().unwrap();
        let vol_c = database
            .upsert_volume(&IndexedVolume::new("SN-C".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();
        let vol_d = database
            .upsert_volume(&IndexedVolume::new("SN-D".into(), "D:".into(), VolumeType::Local))
            .unwrap();

        let entries = [
            FileEntry {
                size: 1_000,
                ..FileEntry::new(vol_c, "report.pdf".into(), r"C:\docs\report.pdf".into(), false)
            },
            FileEntry {
                size: 2_000,
                ..FileEntry::new(vol_d, "report.docx".into(), r"D:\archive\report.docx".into(), false)
            },
            FileEntry {
                size: 500,
                ..FileEntry::new(vol_c, "notes.txt".into(), r"C:\docs\notes.txt".into(), false)
            },
            FileEntry::new(vol_c, "docs".into(), r"C:\docs".into(), true),
        ];
        for entry in &entries {
            database.insert_file(entry).unwrap();
        }
        state.reload_memory_index(&database).unwrap();
        (vol_c, vol_d)
    }

    #[test]
    fn search_duplicates_and_stats_over_ipc() {
        let pipe_path = unique_query_pipe_path("roundtrip");
        let state = Arc::new(IpcServerState::new());
        let (vol_c, vol_d) = seed_state(&state);
        let shutdown = Arc::new(AtomicBool::new(false));
        let _receiver =
            spawn_ipc_server_with_path(Arc::clone(&state), Arc::clone(&shutdown), Some(pipe_path.clone())).unwrap();

        #[cfg(windows)]
        let wake_pipe_path = pipe_path.clone();
        let client = IpcClient::new().with_pipe_path(pipe_path);

        let search_results = client
            .search(SearchQuery {
                patterns: vec!["report".into()],
                mode: SearchMode::Auto,
                case_sensitive: false,
                match_all: false,
                limit: 100,
            })
            .unwrap();
        assert_eq!(search_results.len(), 2);

        let glob_results = client
            .search(SearchQuery {
                patterns: vec!["*.txt".into()],
                mode: SearchMode::Auto,
                case_sensitive: false,
                match_all: false,
                limit: 100,
            })
            .unwrap();
        assert_eq!(glob_results.len(), 1);
        assert_eq!(glob_results[0].name, "notes.txt");

        let duplicates = client
            .find_duplicates(DuplicatesQuery {
                drives: Vec::new(),
                limit: None,
                options: DuplicateOptions::default(),
                path_mappings: HashMap::new(),
            })
            .unwrap();
        assert_eq!(duplicates.len(), 1);
        assert_eq!(duplicates[0].stem, "report");
        assert_eq!(duplicates[0].files.len(), 2);

        let index_stats = client.get_index_stats().unwrap();
        assert_eq!(index_stats.total_files, 3);
        assert_eq!(index_stats.total_directories, 1);
        assert_eq!(index_stats.total_size, 3_500);
        assert_eq!(index_stats.volume_count, 2);

        let volumes = client.get_volumes().unwrap();
        assert_eq!(volumes.len(), 2);

        let vol_c_stats = client.get_volume_stats(Some(vol_c)).unwrap();
        assert_eq!(vol_c_stats.len(), 1);
        assert_eq!(vol_c_stats[0].volume_id, vol_c);
        assert_eq!(vol_c_stats[0].stats.file_count, 2);
        assert_eq!(vol_c_stats[0].stats.directory_count, 1);

        let all_vol_stats = client.get_volume_stats(None).unwrap();
        assert_eq!(all_vol_stats.len(), 2);
        assert!(
            all_vol_stats
                .iter()
                .any(|entry| entry.volume_id == vol_d && entry.stats.file_count == 1)
        );

        shutdown.store(true, Ordering::Relaxed);
        #[cfg(windows)]
        {
            let _ = std::fs::OpenOptions::new().read(true).write(true).open(&wake_pipe_path);
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }

    #[test]
    fn web_analytics_search_explorer_and_drain_over_ipc() {
        let pipe_path = unique_query_pipe_path("web_queries");
        let state = Arc::new(IpcServerState::new());
        let (vol_c, _vol_d) = seed_state(&state);
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut receiver =
            spawn_ipc_server_with_path(Arc::clone(&state), Arc::clone(&shutdown), Some(pipe_path.clone())).unwrap();

        #[cfg(windows)]
        let wake_pipe_path = pipe_path.clone();
        let client = IpcClient::new().with_pipe_path(pipe_path);

        let generation = client.get_index_generation().unwrap();
        assert!(generation > 0);

        let web_page = client
            .web_search(filefind_common::WebSearchFilter {
                query: "report".to_string(),
                volume_id: Some(vol_c),
                ..filefind_common::WebSearchFilter::default()
            })
            .unwrap();
        assert_eq!(web_page.total_matches, 1);
        assert_eq!(web_page.entries[0].name, "report.pdf");

        let analytics = client
            .get_analytics(AnalyticsQuery {
                volume_id: None,
                now_unix: 1_750_000_000,
            })
            .unwrap();
        assert_eq!(analytics.total_files, 3);
        assert_eq!(analytics.total_size, 3_500);

        let listing = client
            .list_directory(DirectoryListQuery {
                volume_id: Some(vol_c),
                path: None,
                ..DirectoryListQuery::default()
            })
            .unwrap();
        assert!(
            listing
                .children
                .iter()
                .any(|node| node.name.contains("Docs") || node.is_directory)
        );

        client.drain_pending_queue().unwrap();
        assert!(matches!(receiver.try_recv(), Ok(IpcToDaemon::DrainPendingQueue)));

        shutdown.store(true, Ordering::Relaxed);
        #[cfg(windows)]
        {
            let _ = std::fs::OpenOptions::new().read(true).write(true).open(&wake_pipe_path);
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
}

#[cfg(test)]
mod test_published_revisions {
    use cli_tools_common::PathChange;
    use filefind_common::{FileEntry, IndexedVolume, SearchMode, SearchQuery, VolumeType};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn ipc_reads_immediately_publish_queued_changes_external_drains_and_paused_explorer_growth() {
        let temp_dir = TempDir::new().unwrap();
        let root_dir = temp_dir.path().join("root");
        std::fs::create_dir_all(&root_dir).unwrap();
        let db_path = temp_dir.path().join("filefind.redb");

        let mut config = Config::default();
        config.daemon.database_path = Some(db_path.clone());
        config.daemon.paths = vec![root_dir.to_string_lossy().to_string()];

        let database = Arc::new(Database::open(&db_path).unwrap());
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "PUB-VOL".into(),
                root_dir.to_string_lossy().to_string(),
                VolumeType::Local,
            ))
            .unwrap();
        let old_file = root_dir.join("clip_1.txt");
        let new_file = root_dir.join("clip.txt");
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "clip_1.txt".into(),
                old_file.to_string_lossy().to_string(),
                false,
            ))
            .unwrap();

        let state = Arc::new(IpcServerState::new());
        state.attach_database(Arc::clone(&database), config);
        assert!(state.reload_memory_index(&database).unwrap());

        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, _receiver) = mpsc::channel(32);
        let server = IpcServer::new(Arc::clone(&state), sender, shutdown);

        // Prime analytics and explorer caches while monitoring is paused (1 file).
        state.is_paused.store(true, Ordering::Relaxed);
        let initial_analytics = match server.handle_command_sync(DaemonCommand::GetAnalytics(AnalyticsQuery {
            volume_id: None,
            now_unix: 1_750_000_000,
        })) {
            DaemonResponse::Analytics(analytics) => analytics,
            other => panic!("expected Analytics response, got {other:?}"),
        };
        assert_eq!(initial_analytics.total_files, 1);

        let initial_listing = match server.handle_command_sync(DaemonCommand::ListDirectory(DirectoryListQuery {
            volume_id: Some(volume_id),
            path: Some(root_dir.to_string_lossy().to_string()),
            ..DirectoryListQuery::default()
        })) {
            DaemonResponse::DirectoryListing(listing) => listing,
            other => panic!("expected DirectoryListing response, got {other:?}"),
        };
        assert_eq!(initial_listing.total_files, 1);

        // 1) Simulate rxrename queueing a rename, then immediately run an IPC search (no daemon tick!).
        index_queue::enqueue(&database, &[PathChange::moved_file(&old_file, &new_file)], false).unwrap();
        let search_response = server.handle_command_sync(DaemonCommand::Search(SearchQuery {
            patterns: vec!["clip.txt".into()],
            mode: SearchMode::ExactName,
            case_sensitive: false,
            match_all: true,
            limit: 10,
        }));
        match search_response {
            DaemonResponse::SearchResults(results) => {
                assert_eq!(results.len(), 1);
                assert_eq!(results[0].name, "clip.txt");
            }
            other => panic!("expected SearchResults response, got {other:?}"),
        }

        // 2) External reader/writer commits a second file while monitoring is still paused.
        let second_file = root_dir.join("second.txt");
        let external_handle = Database::open(&db_path).unwrap();
        external_handle
            .insert_file(&FileEntry::new(
                volume_id,
                "second.txt".into(),
                second_file.to_string_lossy().to_string(),
                false,
            ))
            .unwrap();

        // Primed explorer and analytics must immediately reflect 2 files even while paused.
        let grown_analytics = match server.handle_command_sync(DaemonCommand::GetAnalytics(AnalyticsQuery {
            volume_id: None,
            now_unix: 1_750_000_000,
        })) {
            DaemonResponse::Analytics(analytics) => analytics,
            other => panic!("expected Analytics response, got {other:?}"),
        };
        assert_eq!(grown_analytics.total_files, 2);
        assert!(grown_analytics.generation > initial_analytics.generation);

        let grown_listing = match server.handle_command_sync(DaemonCommand::ListDirectory(DirectoryListQuery {
            volume_id: Some(volume_id),
            path: Some(root_dir.to_string_lossy().to_string()),
            ..DirectoryListQuery::default()
        })) {
            DaemonResponse::DirectoryListing(listing) => listing,
            other => panic!("expected DirectoryListing response, got {other:?}"),
        };
        assert_eq!(grown_listing.total_files, 2);
    }

    #[test]
    fn competing_stale_snapshot_is_rejected_and_revision_gap_reloads_instead_of_applying_delta() {
        let temp_dir = TempDir::new().unwrap();
        let root_dir = temp_dir.path().join("root");
        std::fs::create_dir_all(&root_dir).unwrap();
        let db_path = temp_dir.path().join("filefind.redb");

        let mut config = Config::default();
        config.daemon.database_path = Some(db_path.clone());
        config.daemon.paths = vec![root_dir.to_string_lossy().to_string()];

        let database = Arc::new(Database::open(&db_path).unwrap());
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "GAP-VOL".into(),
                root_dir.to_string_lossy().to_string(),
                VolumeType::Local,
            ))
            .unwrap();
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "first.txt".into(),
                root_dir.join("first.txt").to_string_lossy().to_string(),
                false,
            ))
            .unwrap();

        let state = Arc::new(IpcServerState::new());
        state.attach_database(Arc::clone(&database), config);
        assert!(state.reload_memory_index(&database).unwrap());

        let external_handle = Database::open(&db_path).unwrap();
        external_handle
            .insert_file(&FileEntry::new(
                volume_id,
                "second.txt".into(),
                root_dir.join("second.txt").to_string_lossy().to_string(),
                false,
            ))
            .unwrap();
        assert!(state.reload_memory_index(&database).unwrap());

        // Competing stale reload must NEVER overwrite a newer published revision.
        let mut stale_snapshot = MemoryIndex::new();
        stale_snapshot.set_durable_revision(1);
        assert!(!state.publish_snapshot(stale_snapshot));
        assert_eq!(state.published_revision(), external_handle.index_revision().unwrap());

        // Predecessor-checked delta: external gap > 1 reloads snapshot instead of applying delta.
        external_handle
            .insert_file(&FileEntry::new(
                volume_id,
                "third.txt".into(),
                root_dir.join("third.txt").to_string_lossy().to_string(),
                false,
            ))
            .unwrap();
        external_handle
            .insert_file(&FileEntry::new(
                volume_id,
                "fourth.txt".into(),
                root_dir.join("fourth.txt").to_string_lossy().to_string(),
                false,
            ))
            .unwrap();
        let mut delta_ran = false;
        let fourth_revision = database.index_revision().unwrap();
        state
            .publish_delta_or_reload(&database, Some(fourth_revision), |_| {
                delta_ran = true;
            })
            .unwrap();
        assert!(
            !delta_ran,
            "gap > 1 must reload snapshot instead of applying delta to stale predecessor"
        );
        assert_eq!(
            state
                .memory_index
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            4
        );
    }

    #[test]
    fn exact_predecessor_applies_in_place_and_noop_write_skips_reload() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root_dir = temp_dir.path().join("indexed");
        std::fs::create_dir_all(&root_dir).unwrap();
        let db_path = temp_dir.path().join("filefind.redb");
        let database = Arc::new(Database::open(&db_path).unwrap());
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "SER-EXACT".into(),
                root_dir.to_string_lossy().to_string(),
                VolumeType::Local,
            ))
            .unwrap();
        let mut config = filefind_common::Config::default();
        config.daemon.paths = vec![root_dir.to_string_lossy().to_string()];
        let state = Arc::new(IpcServerState::new());
        state.attach_database(Arc::clone(&database), config);
        assert!(state.reload_memory_index(&database).unwrap());

        let next_entry = FileEntry::new(
            volume_id,
            "next.txt".into(),
            root_dir.join("next.txt").to_string_lossy().to_string(),
            false,
        );
        let (_, next_rev) = database
            .with_committed_revision(|| database.insert_file(&next_entry))
            .unwrap();
        let mut exact_delta_ran = false;
        state
            .publish_delta_or_reload(&database, next_rev, |index| {
                exact_delta_ran = true;
                index.upsert_file(&next_entry);
            })
            .unwrap();
        assert!(exact_delta_ran, "exact predecessor must apply delta in place");
        assert_eq!(state.published_revision(), next_rev.unwrap());

        let generation_before_noop = state.published_generation.load(Ordering::Acquire);
        let (_, noop_rev) = database
            .with_committed_revision(|| database.delete_file_by_path("/does/not/exist"))
            .unwrap();
        assert_eq!(noop_rev, None);
        let mut noop_delta_ran = false;
        state
            .publish_delta_or_reload(&database, noop_rev, |_| {
                noop_delta_ran = true;
            })
            .unwrap();
        assert!(!noop_delta_ran);
        assert_eq!(
            state.published_generation.load(Ordering::Acquire),
            generation_before_noop
        );
    }

    #[test]
    fn delayed_delta_cannot_claim_newer_external_revision_as_applied() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root_dir = temp_dir.path().join("indexed");
        std::fs::create_dir_all(&root_dir).unwrap();
        let db_path = temp_dir.path().join("filefind.redb");
        let database = Arc::new(Database::open(&db_path).unwrap());
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "SER-INTERLEAVE".into(),
                root_dir.to_string_lossy().to_string(),
                VolumeType::Local,
            ))
            .unwrap();
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "first.txt".into(),
                root_dir.join("first.txt").to_string_lossy().to_string(),
                false,
            ))
            .unwrap();

        let mut config = filefind_common::Config::default();
        config.daemon.paths = vec![root_dir.to_string_lossy().to_string()];
        let state = Arc::new(IpcServerState::new());
        state.attach_database(Arc::clone(&database), config);
        assert!(state.reload_memory_index(&database).unwrap());

        // Daemon commits watcher.txt at R+1.
        let watcher_entry = FileEntry::new(
            volume_id,
            "watcher.txt".into(),
            root_dir.join("watcher.txt").to_string_lossy().to_string(),
            false,
        );
        let (_, watcher_revision) = database
            .with_committed_revision(|| database.insert_file(&watcher_entry))
            .unwrap();
        assert!(watcher_revision.is_some());

        // Before the watcher delta publishes, an IPC read reloads snapshot R+1.
        assert!(state.reload_memory_index(&database).unwrap());

        // An external writer commits external.txt at R+2.
        let external_handle = Database::open(&db_path).unwrap();
        let external_path = root_dir.join("external.txt").to_string_lossy().to_string();
        external_handle
            .insert_file(&FileEntry::new(
                volume_id,
                "external.txt".into(),
                external_path.clone(),
                false,
            ))
            .unwrap();

        // Delayed R+1 delta arrives when DB is at R+2 and memory is at R+1.
        let mut stale_delta_ran = false;
        state
            .publish_delta_or_reload(&database, watcher_revision, |index| {
                stale_delta_ran = true;
                index.upsert_file(&watcher_entry);
            })
            .unwrap();

        assert!(!stale_delta_ran, "delayed R+1 delta must not be applied as R+2");
        let external_visible = state
            .memory_index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_file_by_path(&external_path)
            .is_some();
        assert!(external_visible, "external R+2 row must be visible in memory_index");
    }
}

#[cfg(test)]
mod test_exact_path_ipc_lookup {
    use super::*;
    use filefind_common::{FileEntry, IndexedVolume, VolumeType};

    #[test]
    fn get_file_by_path_finds_directory_despite_many_earlier_sorting_children() {
        let state = Arc::new(IpcServerState::new());
        let mut index = MemoryIndex::new();
        index.upsert_volume(IndexedVolume {
            id: Some(1),
            serial_number: "S1".to_string(),
            label: None,
            mount_point: "/root".to_string(),
            volume_type: VolumeType::Local,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        });
        let mut entries = vec![FileEntry::new(
            1,
            "Reports".to_string(),
            "/root/Reports".to_string(),
            true,
        )];
        for idx in 1..=25u32 {
            entries.push(FileEntry::new(
                1,
                format!("a_{idx:02}.txt"),
                format!("/root/Reports/a_{idx:02}.txt"),
                false,
            ));
        }
        index.upsert_files(&entries);
        state.publish_snapshot(index);

        let (sender, _receiver) = mpsc::channel(8);
        let server = IpcServer::new(state, sender, Arc::new(AtomicBool::new(false)));

        match server.handle_command_sync(DaemonCommand::GetFileByPath("/root/Reports".to_string())) {
            DaemonResponse::FileEntry(Some(entry)) => assert_eq!(entry.full_path, "/root/Reports"),
            other => panic!("expected exact FileEntry match, got {other:?}"),
        }
        match server.handle_command_sync(DaemonCommand::GetFileByPath("/root/Reports/missing.txt".to_string())) {
            DaemonResponse::FileEntry(None) => {}
            other => panic!("expected FileEntry(None), got {other:?}"),
        }
    }
}

#[cfg(test)]
mod test_monitored_volume_count {
    use filefind_common::{IndexedVolume, VolumeType};

    use super::*;

    #[test]
    fn publishing_the_index_keeps_the_count_of_the_daemon() {
        let state = IpcServerState::new();
        let database = Database::open_in_memory().unwrap();
        for serial in ["FIRST", "SECOND", "THIRD"] {
            let volume = IndexedVolume::new(serial.into(), format!("{serial}:"), VolumeType::Ntfs);
            database.upsert_volume(&volume).unwrap();
        }
        state.monitored_volumes.store(7, Ordering::Relaxed);
        let count = || state.monitored_volumes.load(Ordering::Relaxed);

        state.publish_snapshot(MemoryIndex::load_from_database(&database).unwrap());
        assert_eq!(count(), 7, "snapshot");

        state.reload_memory_index(&database).unwrap();
        state.update_from_memory_index();
        state.update_from_database(&database);
        assert_eq!(count(), 7, "reload");

        database
            .upsert_volume(&IndexedVolume::new("FOURTH".into(), "FOURTH:".into(), VolumeType::Ntfs))
            .unwrap();
        let revision = database.index_revision().unwrap();
        state
            .publish_delta_or_reload(&database, Some(revision), |_| {})
            .unwrap();
        assert_eq!(count(), 7, "delta");
    }
}

//! Core daemon lifecycle and monitoring logic.
//!
//! This module provides the main daemon struct that manages:
//! - Daemon lifecycle (start, stop, status)
//! - Background monitoring of file changes via USN Journal (NTFS) and file watcher
//! - Coordinating updates to the database based on file changes

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cli_tools_common::{PathChange, file_reference, mount_root_is_available, print_cyan, print_green, print_yellow};
use filefind_common::scope::find_most_specific_volume;
use filefind_common::{
    Config, DaemonStateInfo, Database, FileChangeEvent, FileEntry, IndexScope, IndexUpdater, IndexedVolume, LogLevel,
    VolumeMount, VolumeType, database_identity, extract_drive_letter_from_str, index_queue, normalize_drive_root,
};
use tokio::sync::mpsc;
use tracing::{debug, error, info, trace, warn};

use crate::change_batch::{ChangeBatch, ChangeBatchLimits};
use crate::ipc_server::{EmbeddedDaemonControl, IpcServerState, IpcToDaemon, spawn_ipc_server_with_control};
use crate::mft::{detect_ntfs_volumes, has_ntfs_volume, read_volume_info};
use crate::path_cache::{DirectoryCacheKey, DirectoryPathCache};
use crate::pruner::prune_missing_entries;
use crate::scan_schedule::{ScanConditions, ScanReason, ScanSchedule};
use crate::scanner::{
    is_linked_directory, is_path_accessible, resolve_directory, run_configured_scan, run_scan_of_roots,
};
use crate::usn::{UsnChange, UsnMonitor};
use crate::watcher::FileWatcher;

#[cfg(test)]
#[cfg(windows)]
mod test_media_move_replay;
#[cfg(test)]
#[cfg(windows)]
mod test_teracopy_replay;

/// Default USN Journal poll interval in milliseconds.
const DEFAULT_USN_POLL_INTERVAL_MS: u64 = 1000;

/// Default file watcher debounce interval in milliseconds.
const DEFAULT_WATCHER_DEBOUNCE_MS: u64 = 2000;

/// The main daemon struct that manages file indexing.
pub struct Daemon {
    /// Current daemon state.
    state: DaemonState,

    /// Configuration.
    config: Config,

    /// Index scope built once from the daemon section of `config`.
    scope: IndexScope,

    /// Daemon options.
    options: DaemonOptions,

    /// Database connection.
    database: Option<Arc<Database>>,

    /// Shutdown signal.
    shutdown: Arc<AtomicBool>,

    /// Active volume monitors (keyed by drive letter).
    volume_monitors: HashMap<char, VolumeMonitor>,

    /// File watcher for non-NTFS paths.
    file_watcher: Option<FileWatcher>,

    /// Receiver for file watcher events.
    watcher_receiver: Option<mpsc::Receiver<FileChangeEvent>>,

    /// Cache of MFT file reference to full path (for path resolution).
    path_cache: DirectoryPathCache,

    /// Cached volume mounts for component-aware volume lookup.
    volume_mounts: Vec<VolumeMount>,

    /// Shared state for IPC server.
    ipc_state: Arc<IpcServerState>,

    /// Receiver for IPC commands.
    ipc_receiver: Option<mpsc::Receiver<IpcToDaemon>>,

    /// Optional embedded `filefind-web` HTTP/SSE server sharing `ipc_state.memory_index`.
    web_server: Option<filefind_web::RunningWebServer>,

    /// Reported status of the optional embedded web dashboard.
    web_dashboard_state: WebDashboardState,

    /// Whether indexing is currently paused.
    is_paused: bool,

    /// A failed reconciliation scan or watcher apply must be retried.
    recovery_pending: bool,

    /// NTFS drives whose USN read or apply failed and must be reconciled before advancing again.
    failed_usn_drives: HashSet<char>,

    /// Where the journals of the failed drives ended before the scan that recovered them.
    ///
    /// The scan covers every record before that position,
    /// also when it covers only some roots of a drive and leaves the stored bookmark as it was.
    /// The next monitor of the drive starts there, so a record that failed or expired is not met again.
    recovered_usns: HashMap<char, i64>,

    /// NTFS drives whose monitor was dropped because their volume is not mounted.
    absent_drives: BTreeSet<char>,

    /// Bounds on one write transaction of the journal and watcher changes.
    batch_limits: ChangeBatchLimits,

    /// When the next scan starts.
    schedule: ScanSchedule,
}

/// Configuration for the daemon.
#[derive(Debug, Clone)]
pub struct DaemonOptions {
    /// Run in foreground instead of daemonizing.
    pub foreground: bool,

    /// Force a full rescan on startup.
    pub rescan: bool,

    /// Host the embedded local web dashboard in-process.
    pub web: bool,

    /// Log level given on the command line, which a background daemon is started with.
    pub log_level: Option<LogLevel>,

    /// Whether verbose output was asked for on the command line, which a background daemon is started with.
    pub verbose: bool,

    /// USN Journal poll interval in milliseconds.
    /// Controls how often the daemon checks for NTFS file system changes.
    pub usn_poll_interval_ms: u64,

    /// File watcher debounce interval in milliseconds.
    pub watcher_debounce_ms: u64,
}

/// Batch of raw USN journal changes read from one NTFS drive.
struct DriveUsnBatch {
    /// Uppercase Windows drive letter.
    drive_letter: char,
    /// Raw USN changes collected during the poll.
    changes: Vec<UsnChange>,
    /// Next USN cursor to persist after processing `changes`.
    next_usn: i64,
}

/// Volume monitor that tracks a single volume.
struct VolumeMonitor {
    /// USN monitor for NTFS volumes (None for non-NTFS).
    usn_monitor: Option<UsnMonitor>,

    /// Index volume of the disk that is mounted.
    ///
    /// Another disk can have been indexed at the same drive letter,
    /// so the bookmark and the entries of the journal records are read and written through this volume.
    volume_id: i64,

    /// Last processed USN for this volume.
    last_usn: i64,
}

/// The file that a journal record is about.
#[derive(Debug, Clone, Copy)]
struct JournalFile {
    /// MFT file reference of the file.
    file_reference: u64,
    /// Index volume of the drive whose journal holds the record, or `None` to find the volume by path.
    volume_id: Option<i64>,
}

/// Represents the running state of the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonState {
    /// Daemon is not running.
    Stopped,
    /// Daemon is starting up (scanning, initializing monitors).
    Starting,
    /// Daemon is running and monitoring for changes.
    Running,
    /// Daemon is shutting down.
    Stopping,
}

/// Reported status of the optional embedded web dashboard hosted by `filefindd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebDashboardState {
    /// Embedded web dashboard was not requested.
    Disabled,
    /// Embedded web dashboard bound and is serving live requests at `url`.
    Running {
        /// Bound HTTP URL of the embedded dashboard.
        url: String,
    },
    /// Port was occupied by a compatible live standalone `filefind-web` dashboard.
    ExternalCompatible {
        /// URL of the existing compatible standalone dashboard.
        url: String,
    },
    /// Port was occupied by an incompatible `filefind-web` dashboard (offline, wrong DB, or mismatched policy).
    ExternalIncompatible {
        /// URL where the incompatible dashboard responded.
        url: String,
        /// Human-readable reason explaining the incompatibility.
        reason: String,
    },
    /// Port was occupied by an unrelated listener.
    PortOccupied {
        /// URL where the unrelated listener is bound.
        url: String,
    },
}

impl Daemon {
    /// Create a new daemon instance.
    #[must_use]
    pub fn new(config: Config, options: DaemonOptions) -> Self {
        let scope = IndexScope::from_daemon_config(&config.daemon);
        let schedule = ScanSchedule::new(config.daemon.scan_interval_seconds, Instant::now());
        Self {
            state: DaemonState::Stopped,
            config,
            scope,
            options,
            database: None,
            shutdown: Arc::new(AtomicBool::new(false)),
            volume_monitors: HashMap::new(),
            file_watcher: None,
            watcher_receiver: None,
            path_cache: DirectoryPathCache::default(),
            volume_mounts: Vec::new(),
            ipc_state: Arc::new(IpcServerState::new()),
            ipc_receiver: None,
            web_server: None,
            web_dashboard_state: WebDashboardState::Disabled,
            is_paused: false,
            recovery_pending: false,
            failed_usn_drives: HashSet::new(),
            recovered_usns: HashMap::new(),
            absent_drives: BTreeSet::new(),
            batch_limits: ChangeBatchLimits::default(),
            schedule,
        }
    }

    /// Get the current daemon state.
    #[must_use]
    #[cfg_attr(not(test), expect(dead_code, reason = "only the tests read the daemon state"))]
    pub const fn state(&self) -> DaemonState {
        self.state
    }

    /// Return the reported state of the embedded web dashboard.
    #[must_use]
    #[expect(dead_code, reason = "inspected by daemon startup diagnostics")]
    pub const fn web_dashboard_state(&self) -> &WebDashboardState {
        &self.web_dashboard_state
    }

    /// Check if verbose output is enabled.
    #[must_use]
    pub const fn verbose(&self) -> bool {
        self.config.daemon.verbose
    }

    /// Check if the daemon is running.
    #[must_use]
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only the tests check whether the daemon is running")
    )]
    pub const fn is_running(&self) -> bool {
        matches!(self.state, DaemonState::Running)
    }

    /// Get the shutdown signal handle.
    #[must_use]
    pub fn shutdown_handle(&self) -> Arc<AtomicBool> {
        self.shutdown.clone()
    }

    /// Start the daemon.
    ///
    /// This initializes the database, performs an initial scan if needed,
    /// and starts monitoring for file changes.
    ///
    /// # Errors
    /// Returns an error if the IPC server cannot bind, the database cannot be opened, or initial scanning fails.
    pub async fn start(&mut self) -> Result<()> {
        info!("Starting filefind daemon");
        if self.state != DaemonState::Stopped {
            warn!("Daemon is already {}", self.state);
            return Ok(());
        }

        self.state = DaemonState::Starting;
        self.ipc_state.state.store(DaemonStateInfo::Starting);
        self.shutdown.store(false, Ordering::Relaxed);

        // Start IPC server and fail immediately if another instance owns the control endpoint.
        let (ipc_sender, ipc_receiver) =
            spawn_ipc_server_with_control(Arc::clone(&self.ipc_state), Arc::clone(&self.shutdown))?;
        self.ipc_receiver = Some(ipc_receiver);

        // Initialize database
        let database_path = self.config.database_path();
        if let Some(parent) = database_path.parent() {
            std::fs::create_dir_all(parent).context("Failed to create database directory")?;
        }

        debug!("Opening database: {}", database_path.display());
        let database = Arc::new(Database::open(&database_path).context("Failed to open database")?);
        self.ipc_state
            .attach_database(Arc::clone(&database), self.config.clone());

        self.database = Some(database);

        // Load the persisted index into RAM right away so IPC and embedded web queries work during startup scans.
        self.reload_memory_index()?;

        // Optionally start the embedded local web dashboard sharing the live MemoryIndex.
        // Port contention is non-fatal so indexing, monitoring, and IPC stay healthy.
        if self.options.web || self.config.web.enabled {
            self.start_embedded_web_server(&database_path, ipc_sender).await?;
        }

        // Arm the file watcher before walking so changes during startup scans are buffered and replayed.
        // Drives that get a USN monitor after the scan are left to their journal.
        let detected_ntfs = detect_ntfs_volumes();
        let watched_paths = self.startup_watched_paths(&detected_ntfs);
        let has_walked_roots = !watched_paths.is_empty();
        if has_walked_roots && let Err(error) = self.start_file_watcher(watched_paths) {
            warn!("Failed to start file watcher before initial scan: {error:#}");
        }

        // Perform initial scan if requested, if the database is empty, or to reconcile walked roots on restart.
        // Entries that were walked on a drive that has a journal belong to another volume than its records,
        // so they are scanned into the volume of the drive first.
        let scans_at_startup = self.options.rescan
            || self.should_perform_initial_scan()?
            || has_walked_roots
            || self.has_walk_volume_on_journal_drive(&detected_ntfs)?;
        if scans_at_startup {
            info!("Performing scan");
            self.ipc_state.state.store(DaemonStateInfo::Scanning);

            match run_configured_scan(&self.config).await {
                Ok(outcome) => {
                    self.recovery_pending = outcome.has_task_failures();
                    self.schedule
                        .set_unavailable_roots(outcome.inaccessible_paths.iter().cloned());
                    if outcome.has_failures() {
                        warn!(
                            "Initial scan partial: {} inaccessible root(s), {} failed task(s); healthy roots stay live",
                            outcome.inaccessible_paths.len(),
                            outcome.failed_tasks
                        );
                    }
                }
                Err(error) => {
                    error!("Initial scan incomplete, retrying while running: {error:#}");
                    self.recovery_pending = true;
                }
            }
        }

        // Apply the changes tools queued while the daemon was not running, so the cache sees their paths.
        self.apply_queued_path_changes();

        // Refresh the in-memory index after startup scan and queued updates.
        self.reload_memory_index()?;

        // Build path cache for USN and volume path resolution
        self.build_path_cache()?;

        // Start USN monitors (and retry file watcher if it failed above)
        self.start_monitors();

        // A drive whose USN monitor did not start, as without administrator rights, has no journal to catch up from.
        // Its paths are walked here, so the changes made while the daemon was not running reach the index.
        if !scans_at_startup && !self.get_non_ntfs_paths().is_empty() {
            info!("Scanning the paths of drives without a USN monitor");
            self.ipc_state.state.store(DaemonStateInfo::Scanning);
            if let Err(error) = self.rescan_and_restart_usn().await {
                warn!("Startup scan incomplete, retrying while running: {error:#}");
                self.recovery_pending = true;
            }
        }
        self.schedule.record_scan(Instant::now());

        // Update monitored volumes count (USN volume monitors plus active watched roots).
        self.update_monitored_volumes_count();

        self.state = DaemonState::Running;
        self.ipc_state.state.store(DaemonStateInfo::Running);
        if self.verbose() {
            print_green!("Daemon started successfully");
        }

        Ok(())
    }

    /// Stop the daemon.
    pub fn stop(&mut self) {
        info!("Stopping daemon");
        if self.state == DaemonState::Stopped {
            warn!("Daemon is already stopped");
            return;
        }

        self.state = DaemonState::Stopping;
        self.ipc_state.state.store(DaemonStateInfo::Stopping);
        self.shutdown.store(true, Ordering::Relaxed);

        // Shut down the embedded web dashboard if running.
        if self.web_server.take().is_some() {
            info!("Stopping embedded filefind-web dashboard");
        }

        // Stop all USN monitors
        for (drive_letter, monitor) in &self.volume_monitors {
            if let Some(ref usn) = monitor.usn_monitor {
                info!("Stopping USN monitor for {}:\\", drive_letter);
                usn.stop();
            }
        }
        self.volume_monitors.clear();

        // Stop file watcher
        if let Some(ref watcher) = self.file_watcher {
            info!("Stopping file watcher for {} paths", watcher.watched_paths().len());
            for path in watcher.watched_paths() {
                info!("Stopping file watcher for {}", path.display());
            }
            watcher.stop();
        }

        self.state = DaemonState::Stopped;
        self.ipc_state.state.store(DaemonStateInfo::Stopped);
        if self.config.daemon.verbose {
            print_green!("Daemon stopped");
        }
    }

    /// Run the daemon's main loop.
    ///
    /// This runs until shutdown is signaled.
    ///
    /// # Errors
    /// Returns an error if starting the daemon fails.
    pub async fn run(&mut self) -> Result<()> {
        if self.state != DaemonState::Running {
            self.start().await?;
        }

        if self.verbose() {
            print_cyan!("Daemon running. Press Ctrl+C to stop.");
        }

        // Main loop - wait for shutdown signal
        while !self.shutdown.load(Ordering::Relaxed) {
            // Process IPC commands
            self.process_ipc_commands().await?;

            // Keep healthy watchers and healthy USN monitors live even while another root is unavailable or recovering.
            let watcher_failed = !self.is_paused && self.process_changes();
            if !self.is_paused {
                self.apply_queued_path_changes();
            }
            // Observe any external database commits (for example CLI queue drains or direct writes) even while paused.
            self.sync_memory_index_if_stale();
            if self.schedule.take_root_check(Instant::now()) {
                self.restore_absent_drives(has_ntfs_volume, Self::start_usn_monitor);
                let returned_roots = self.take_returned_roots();
                if !returned_roots.is_empty() {
                    self.scan_returned_roots(&returned_roots).await;
                }
            }
            let now = Instant::now();
            if let Some(reason) = self.schedule.next_scan(self.scan_conditions(watcher_failed, now), now) {
                self.run_scheduled_scan(reason).await;
            }

            // Sleep for the configured poll interval
            tokio::time::sleep(Duration::from_millis(self.options.usn_poll_interval_ms)).await;
        }

        self.stop();

        Ok(())
    }

    /// Process incoming IPC commands.
    async fn process_ipc_commands(&mut self) -> Result<()> {
        // Capture verbose flag before borrowing receiver to avoid borrow conflicts
        let verbose = self.verbose();

        // Process all available commands without blocking
        while let Some(command) = self.ipc_receiver.as_mut().and_then(|receiver| receiver.try_recv().ok()) {
            match command {
                IpcToDaemon::Stop => {
                    info!("Received stop command via IPC");
                    self.shutdown.store(true, Ordering::Relaxed);
                }
                IpcToDaemon::Rescan => {
                    info!("Received rescan command via IPC");
                    self.ipc_state.state.store(DaemonStateInfo::Scanning);
                    self.revive_watches();
                    if let Err(error) = self.rescan_and_restart_usn().await {
                        warn!("Requested rescan incomplete, will retry: {error:#}");
                        self.recovery_pending = true;
                    }
                    self.ipc_state.state.store(DaemonStateInfo::Running);
                }
                IpcToDaemon::Pause => {
                    info!("Received pause command via IPC");
                    self.is_paused = true;
                    self.ipc_state.is_paused.store(true, Ordering::Relaxed);
                }
                IpcToDaemon::Resume => {
                    info!("Received resume command via IPC");
                    self.is_paused = false;
                    self.ipc_state.is_paused.store(false, Ordering::Relaxed);
                }
                IpcToDaemon::Prune => {
                    info!("Received prune command via IPC");
                    self.ipc_state.state.store(DaemonStateInfo::Scanning);
                    if let Some(ref database) = self.database {
                        match prune_missing_entries(database, verbose) {
                            Ok(stats) => {
                                info!(
                                    "Prune completed: removed {} files and {} directories",
                                    stats.files_removed, stats.directories_removed
                                );
                                if !stats.removed_paths.is_empty() {
                                    self.publish_delta(database, stats.committed_revision, |index| {
                                        index.delete_files_by_paths(&stats.removed_paths);
                                    });
                                }
                            }
                            Err(error) => {
                                error!("Prune failed: {}", error);
                            }
                        }
                        self.sync_memory_index_if_stale();
                    }
                    self.ipc_state.state.store(DaemonStateInfo::Running);
                }
                IpcToDaemon::DrainPendingQueue => {
                    info!("Received drain-pending-queue command via IPC");
                    self.apply_queued_path_changes();
                    self.sync_memory_index_if_stale();
                }
            }
        }

        Ok(())
    }

    /// Watch the paths whose watch has died again, before a scan that finds what changed in the meantime.
    fn revive_watches(&self) {
        if let Some(watcher) = &self.file_watcher {
            watcher.revive_watches();
        }
    }

    /// What the schedule needs to know to choose the next scan.
    fn scan_conditions(&self, watcher_failed: bool, now: Instant) -> ScanConditions {
        let watcher = self.file_watcher.as_ref();
        ScanConditions {
            live_failure: watcher_failed
                || self
                    .failed_usn_drives
                    .iter()
                    .any(|&drive| self.schedule.is_drive_due(drive, now)),
            needs_recovery: self.recovery_pending,
            is_paused: self.is_paused,
            has_watcher: watcher.is_some(),
            watcher_requests_scan: watcher.is_some_and(FileWatcher::is_rescan_requested),
        }
    }

    /// Run the scan that the schedule chose.
    async fn run_scheduled_scan(&mut self, reason: ScanReason) {
        self.schedule.record_scan(Instant::now());
        self.ipc_state.state.store(DaemonStateInfo::Scanning);
        if reason == ScanReason::Periodic {
            self.revive_watches();
        }
        if matches!(reason, ScanReason::WatcherRequest | ScanReason::Periodic)
            && let Some(watcher) = &self.file_watcher
        {
            watcher.take_rescan_request();
        }
        if let Err(error) = self.rescan_and_restart_usn().await {
            warn!("{reason:?} scan incomplete, will retry: {error:#}");
            self.recovery_pending = true;
        }
        self.ipc_state.state.store(DaemonStateInfo::Running);
    }

    /// Rescan configured paths, rebuild the directory path cache, and restart USN monitors.
    ///
    /// The scan is incremental unless the config asks for a clean one or the index is empty.
    /// An incremental scan replaces the entries of a volume whose journal no longer covers the gap.
    async fn rescan_and_restart_usn(&mut self) -> Result<()> {
        let journal_ends = self.failed_journal_ends();
        let scan_result = run_configured_scan(&self.config).await;
        self.recovered_usns = match &scan_result {
            Ok(outcome) if !outcome.has_task_failures() => journal_ends,
            _ => HashMap::new(),
        };
        let cache_result = if scan_result.is_ok() {
            self.build_path_cache()
        } else {
            Ok(())
        };
        self.restart_usn_monitors(has_ntfs_volume, Self::start_usn_monitor);
        let watcher_result = self.follow_scanned_roots();
        let outcome = scan_result?;
        cache_result?;
        let has_task_failures = outcome.has_task_failures();
        self.schedule.set_unavailable_roots(outcome.inaccessible_paths);
        // A drive whose monitor did not start is tried again on its own schedule.
        self.recovery_pending = has_task_failures;
        watcher_result.context("File watcher could not start")?;
        Ok(())
    }

    /// The roots to scan because they can be accessed or watched again.
    ///
    /// A root that exists and has no watch yet counts too, also when its last scan could read it.
    fn take_returned_roots(&mut self) -> Vec<String> {
        let mut returned = self
            .schedule
            .take_returned_roots(|root| is_path_accessible(Path::new(root)));
        let unwatched = self
            .file_watcher
            .as_ref()
            .map_or_else(Vec::new, FileWatcher::unregistered_paths);
        if !unwatched.is_empty() {
            for path in self.get_non_ntfs_paths() {
                if unwatched.contains(&normalize_drive_root(&path))
                    && path.exists()
                    && let Ok(root) = path.into_os_string().into_string()
                    && !returned.contains(&root)
                {
                    returned.push(root);
                }
            }
        }
        returned
    }

    /// Scan only the roots that are back, and follow their changes again.
    ///
    /// A root that fails is tried again at the next check.
    async fn scan_returned_roots(&mut self, roots: &[String]) {
        info!("Scanning the roots that are back: {}", roots.join(", "));
        self.ipc_state.state.store(DaemonStateInfo::Scanning);
        // A watch that died with its root is armed before the scan, so no change falls between the two.
        if let Some(watcher) = &self.file_watcher {
            watcher.revive_watches_of(roots);
        }
        match run_scan_of_roots(&self.config, roots).await {
            Ok(outcome) if outcome.has_task_failures() => {
                self.schedule.add_unavailable_roots(roots.iter().cloned());
            }
            Ok(outcome) => self.schedule.add_unavailable_roots(outcome.inaccessible_paths),
            Err(error) => {
                warn!("Could not scan the roots that are back, will retry: {error:#}");
                self.schedule.add_unavailable_roots(roots.iter().cloned());
            }
        }
        if let Err(error) = self.build_path_cache() {
            warn!("Could not rebuild the directory path cache: {error:#}");
            self.recovery_pending = true;
        }
        if let Err(error) = self.follow_scanned_roots() {
            warn!("File watcher could not start, will retry: {error:#}");
            self.recovery_pending = true;
        }
        self.ipc_state.state.store(DaemonStateInfo::Running);
    }

    /// Start the missing monitors and watches after a scan, and publish what the scan stored.
    fn follow_scanned_roots(&mut self) -> Result<()> {
        // The scan may have indexed a drive that had no volume before.
        let ntfs_drives = detect_ntfs_volumes();
        self.start_missing_usn_monitors(&ntfs_drives, Self::start_usn_monitor);
        let watcher_result = self.arrange_file_watcher(self.non_ntfs_paths_for(&ntfs_drives));
        if let Err(error) = self.reload_memory_index() {
            warn!("Failed to reload in-memory index after scan: {error:#}");
            if let Some(ref database) = self.database {
                self.ipc_state.update_from_database(database);
            }
        }
        self.update_monitored_volumes_count();
        watcher_result
    }

    /// Where the journal of each failed drive ends now.
    fn failed_journal_ends(&self) -> HashMap<char, i64> {
        self.failed_usn_drives
            .iter()
            .filter_map(|drive| {
                let journal = self.volume_monitors.get(drive)?.usn_monitor.as_ref()?;
                Some((*drive, journal.query_journal().ok()?.next_usn))
            })
            .collect()
    }

    /// Start the monitor of every followed drive again after a scan.
    ///
    /// The previous monitor of a mounted drive stays when the new one does not start.
    /// A drive that is not mounted loses its monitor, see [`Self::drop_absent_drives`].
    fn restart_usn_monitors(
        &mut self,
        is_mounted: impl Fn(char) -> bool,
        start_monitor: impl Fn(&mut Self, char) -> Result<bool>,
    ) {
        let drives: BTreeSet<char> = self
            .volume_monitors
            .keys()
            .chain(&self.failed_usn_drives)
            .copied()
            .collect();
        for drive in drives {
            let previous = self.volume_monitors.remove(&drive);
            match start_monitor(self, drive) {
                Ok(is_followed) => {
                    if !is_followed {
                        warn!("The disk at {drive}: is not indexed, so its changes are not followed");
                    }
                    self.failed_usn_drives.remove(&drive);
                }
                Err(error) => {
                    warn!("Could not restart USN monitor for {drive}: {error:#}");
                    self.fail_drive(drive);
                    if let Some(monitor) = previous {
                        self.volume_monitors.insert(drive, monitor);
                    }
                }
            }
        }
        self.drop_absent_drives(is_mounted);
    }

    /// Record a failure of a drive, which needs a scan before its journal is followed again.
    fn fail_drive(&mut self, drive: char) {
        self.failed_usn_drives.insert(drive);
        self.schedule.record_drive_failure(drive, Instant::now());
    }

    /// Stop following the failed drives that are not mounted, since no scan can recover them.
    ///
    /// Their stored bookmark stays, so the journal covers the gap once the drive is back.
    fn drop_absent_drives(&mut self, is_mounted: impl Fn(char) -> bool) {
        let absent: Vec<char> = self
            .failed_usn_drives
            .iter()
            .copied()
            .filter(|&drive| !is_mounted(drive))
            .collect();
        for drive in absent {
            warn!("{drive}: is not mounted, its changes are followed again once it is back");
            self.failed_usn_drives.remove(&drive);
            self.schedule.record_drive_success(drive);
            self.volume_monitors.remove(&drive);
            self.absent_drives.insert(drive);
        }
    }

    /// Start the monitors of the absent drives that are mounted again, from their stored bookmarks.
    ///
    /// A drive whose monitor does not start is mounted and failed, so it gets a recovery scan,
    /// and so does a drive that is back with a disk that is not indexed.
    fn restore_absent_drives(
        &mut self,
        is_mounted: impl Fn(char) -> bool,
        start_monitor: impl Fn(&mut Self, char) -> Result<bool>,
    ) {
        if self.absent_drives.is_empty() {
            return;
        }
        let returned: Vec<char> = self
            .absent_drives
            .iter()
            .copied()
            .filter(|&drive| is_mounted(drive))
            .collect();
        for drive in returned {
            info!("{drive}: is back");
            self.absent_drives.remove(&drive);
            match start_monitor(self, drive) {
                Ok(true) => {}
                Ok(false) => {
                    info!("The disk at {drive}: is not indexed yet");
                    self.fail_drive(drive);
                }
                Err(error) => {
                    warn!("Could not start USN monitor for {drive}: {error:#}");
                    self.fail_drive(drive);
                }
            }
        }
        self.update_monitored_volumes_count();
    }

    /// Check if an initial scan should be performed.
    fn should_perform_initial_scan(&self) -> Result<bool> {
        let Some(ref database) = self.database else {
            return Ok(true);
        };

        let stats = database.get_stats()?;
        Ok(stats.total_files == 0 && stats.total_directories == 0)
    }

    /// Whether a configured drive among the `detected_ntfs` local NTFS volumes still has a volume
    /// that a directory walk stored.
    fn has_walk_volume_on_journal_drive(&self, detected_ntfs: &[char]) -> Result<bool> {
        let Some(ref database) = self.database else {
            return Ok(false);
        };
        let drives = configured_drives_for_paths(&self.config.daemon.paths, detected_ntfs);
        Ok(database.get_all_volumes()?.iter().any(|volume| {
            volume.is_walked()
                && volume.volume_type != VolumeType::Network
                && extract_drive_letter_from_str(&volume.mount_point)
                    .is_some_and(|drive| drives.contains(&drive) && detected_ntfs.contains(&drive))
        }))
    }

    /// Start all monitors (USN Journal and file watcher).
    fn start_monitors(&mut self) {
        let ntfs_drives = detect_ntfs_volumes();
        self.start_missing_usn_monitors(&ntfs_drives, Self::start_usn_monitor);

        if let Err(error) = self.arrange_file_watcher(self.non_ntfs_paths_for(&ntfs_drives)) {
            warn!("File watcher could not start, will retry: {error:#}");
            self.recovery_pending = true;
        }
    }

    /// Start the USN monitors of the configured or auto-detected drives among `ntfs_drives` that have none.
    ///
    /// A drive whose monitor does not start is left to the file watcher.
    fn start_missing_usn_monitors(
        &mut self,
        ntfs_drives: &[char],
        start_monitor: impl Fn(&mut Self, char) -> Result<bool>,
    ) {
        let configured_drives = configured_drives_for_paths(&self.config.daemon.paths, ntfs_drives);
        for &drive_letter in ntfs_drives {
            if !configured_drives.contains(&drive_letter) {
                debug!("Skipping USN monitor for {drive_letter}:\\ (not in configured paths)");
                continue;
            }
            if self.volume_monitors.contains_key(&drive_letter) || self.failed_usn_drives.contains(&drive_letter) {
                continue;
            }
            match start_monitor(self, drive_letter) {
                Ok(true) => {
                    self.absent_drives.remove(&drive_letter);
                }
                Ok(false) => debug!("Skipping USN monitor for {drive_letter}:\\ (not indexed)"),
                Err(error) if self.state == DaemonState::Starting => {
                    warn!("Failed to start USN monitor for {drive_letter}:\\ - {error}");
                }
                Err(error) => debug!("USN monitor for {drive_letter}:\\ still does not start: {error:#}"),
            }
        }
    }

    /// Watch exactly `paths`, the paths that no USN monitor covers.
    ///
    /// A watcher that already does so stays alive, so the events queued during a scan are kept,
    /// and registers the paths that have become available.
    /// The events that a replaced watcher held are lost, so the new one asks for a scan.
    fn arrange_file_watcher(&mut self, paths: Vec<PathBuf>) -> Result<()> {
        let is_replacement = self.file_watcher.is_some();
        if let Some(ref watcher) = self.file_watcher {
            if watcher.watches_exactly(&paths) {
                watcher.ensure_watches();
                return Ok(());
            }
            info!("Replacing the file watcher, since other paths are without a USN monitor");
            watcher.stop();
            self.file_watcher = None;
            self.watcher_receiver = None;
        }
        if paths.is_empty() {
            return Ok(());
        }
        self.start_file_watcher(paths)?;
        if is_replacement && let Some(watcher) = &self.file_watcher {
            watcher.request_rescan();
        }
        Ok(())
    }

    /// Start the USN journal monitor of a drive, and return whether it follows the drive now.
    ///
    /// A drive that is not indexed is not followed, since its records have no entries to change.
    fn start_usn_monitor(&mut self, drive_letter: char) -> Result<bool> {
        let serial_number = read_volume_info(drive_letter)?.serial_number;
        self.start_usn_monitor_with(drive_letter, &serial_number, |last_usn| {
            UsnMonitor::new(drive_letter, last_usn).map(Some)
        })
    }

    /// Start the monitor of a drive whose mounted disk has `serial_number`,
    /// reading the journal through what `open_journal` returns for the position to start from.
    ///
    /// That is the stored bookmark, or the position up to which a scan recovered the drive.
    fn start_usn_monitor_with(
        &mut self,
        drive_letter: char,
        serial_number: &str,
        open_journal: impl FnOnce(i64) -> Result<Option<UsnMonitor>>,
    ) -> Result<bool> {
        let Some(volume) = self.mounted_volume(serial_number)? else {
            return Ok(false);
        };
        let Some(volume_id) = volume.id else {
            return Ok(false);
        };
        let last_usn = self
            .recovered_usns
            .remove(&drive_letter)
            .or(volume.last_usn)
            .unwrap_or(0);

        info!("Starting USN monitor for {drive_letter}:");
        let monitor = VolumeMonitor {
            usn_monitor: open_journal(last_usn)?,
            volume_id,
            last_usn,
        };
        self.volume_monitors.insert(drive_letter, monitor);
        Ok(true)
    }

    /// Find the indexed volume of the mounted disk with this serial number.
    ///
    /// A disk that is back at a drive letter another disk had in the meantime takes it over again,
    /// which also replaces the cached directories of the other disk.
    fn mounted_volume(&mut self, serial_number: &str) -> Result<Option<IndexedVolume>> {
        let Some(ref database) = self.database else {
            return Ok(None);
        };
        let Some(mut volume) = database.get_volume_by_serial(serial_number)? else {
            return Ok(None);
        };
        if !volume.is_online {
            volume.is_online = true;
            database.upsert_volume(&volume)?;
            self.build_path_cache()?;
        }
        Ok(Some(volume))
    }

    /// Start file watcher for non-NTFS paths.
    fn start_file_watcher(&mut self, paths: Vec<PathBuf>) -> Result<()> {
        let watcher = FileWatcher::with_scope(paths, self.scope.clone(), self.options.watcher_debounce_ms, true);
        let watched_paths = watcher.watched_paths();

        info!("Starting file watcher for {} paths", watched_paths.len());
        for path in watched_paths {
            info!("Watching {}", path.display());
        }

        // Start the watcher and get the event receiver
        let (receiver, _shutdown) = watcher.start()?;

        self.watcher_receiver = Some(receiver);
        self.file_watcher = Some(watcher);

        Ok(())
    }

    /// Update the IPC status gauge with the total number of active USN monitors and OS watches.
    fn update_monitored_volumes_count(&self) {
        let watched = self
            .file_watcher
            .as_ref()
            .map_or(0, FileWatcher::registered_watch_count);
        let total = self.volume_monitors.len() + watched;
        self.ipc_state.monitored_volumes.store(total as u64, Ordering::Relaxed);
    }

    /// Extract drive letters from configured paths, falling back to detected local NTFS drives when empty.
    #[cfg(test)]
    fn get_configured_drives(&self) -> Vec<char> {
        configured_drives_for_paths(&self.config.daemon.paths, &detect_ntfs_volumes())
    }

    /// The configured paths to watch when the daemon starts, before any USN monitor runs.
    ///
    /// Configured or auto-detected drives among the `detected_ntfs` local NTFS volumes get a USN monitor,
    /// so only the other paths need the file watcher.
    fn startup_watched_paths(&self, detected_ntfs: &[char]) -> Vec<PathBuf> {
        let journal_drives: Vec<char> = configured_drives_for_paths(&self.config.daemon.paths, detected_ntfs)
            .into_iter()
            .filter(|drive| detected_ntfs.contains(drive))
            .collect();
        paths_without_journal_for(
            &self.config.daemon.paths,
            detected_ntfs,
            &journal_drives,
            resolve_directory,
        )
    }

    /// The configured or auto-detected paths that no running USN monitor covers.
    fn get_non_ntfs_paths(&self) -> Vec<PathBuf> {
        self.non_ntfs_paths_for(&detect_ntfs_volumes())
    }

    /// The configured or auto-detected paths that no USN monitor covers, now or once its drive has recovered,
    /// using `detected_ntfs` as the fallback drive list when no paths are configured.
    fn non_ntfs_paths_for(&self, detected_ntfs: &[char]) -> Vec<PathBuf> {
        let monitored_drives: Vec<char> = self
            .volume_monitors
            .keys()
            .chain(&self.absent_drives)
            .chain(&self.failed_usn_drives)
            .copied()
            .collect();
        paths_without_journal_for(
            &self.config.daemon.paths,
            detected_ntfs,
            &monitored_drives,
            resolve_directory,
        )
    }

    /// Process any pending file changes from healthy monitors, and return whether watcher changes were lost.
    ///
    /// A drive whose journal records could not be read or applied is recorded with [`Self::fail_drive`].
    fn process_changes(&mut self) -> bool {
        self.apply_drained_directory_changes();
        let mut read_drives: Vec<char> = Vec::new();

        // Collect raw USN changes first to avoid borrow issues, skipping drives already awaiting recovery.
        let mut raw_changes: Vec<DriveUsnBatch> = Vec::new();
        let mut read_failed_drives: Vec<char> = Vec::new();

        for (&drive_letter, monitor) in &mut self.volume_monitors {
            if self.failed_usn_drives.contains(&drive_letter) {
                continue;
            }
            if let Some(ref mut usn) = monitor.usn_monitor {
                let drive_letter = usn.get_drive_letter();
                match usn.read_changes() {
                    Ok((changes, next_usn)) => {
                        read_drives.push(drive_letter);
                        if !changes.is_empty() {
                            debug!("Processing {} USN changes", changes.len());
                            raw_changes.push(DriveUsnBatch {
                                drive_letter,
                                changes,
                                next_usn,
                            });
                        }
                    }
                    Err(error) => {
                        error!("Error reading USN changes for {drive_letter}:: {error}");
                        read_failed_drives.push(drive_letter);
                    }
                }
            }
        }

        for drive in read_failed_drives {
            self.fail_drive(drive);
        }

        // Now process the collected changes independently per drive (no longer borrowing volume_monitors).
        self.apply_usn_batches(raw_changes, false);
        self.drop_absent_drives(has_ntfs_volume);
        for drive in read_drives {
            if !self.failed_usn_drives.contains(&drive) {
                self.schedule.record_drive_success(drive);
            }
        }
        let watcher_failed = self.process_watcher_events();
        if watcher_failed {
            self.recovery_pending = true;
        }
        watcher_failed
    }

    /// Apply the USN changes read from each volume to the index and the directory path cache.
    ///
    /// The changes of a drive are written in bounded transactions instead of one per change,
    /// and the USN bookmark of the drive is committed with the last of them.
    /// Each drive's batch is applied and checkpointed independently
    /// so a failure on one volume never blocks healthy volumes from advancing their persisted USN bookmark.
    /// Returns whether any drive failed and needs recovery.
    fn apply_usn_batches(&mut self, batches: Vec<DriveUsnBatch>, read_failed: bool) -> bool {
        let mut any_failed = read_failed;
        let mut writes = self.begin_changes();

        for batch in batches {
            let drive_letter = batch.drive_letter;
            let mut drive_failed = false;

            for change in &batch.changes {
                drive_failed |= !self.apply_usn_change(&mut writes, drive_letter, change);
                writes.end_change();
            }
            drive_failed |= writes.take_commit_failure();

            let mut bookmark_written = false;
            if !drive_failed && !read_failed && writes.has_database() {
                let written = self.drive_volume_id(drive_letter).map_or(Ok(false), |volume_id| {
                    writes.update_volume_usn(volume_id, batch.next_usn)
                });
                match written {
                    Ok(_) => bookmark_written = true,
                    Err(error) => {
                        error!("Failed to update USN for drive {drive_letter}: {error}");
                        drive_failed = true;
                    }
                }
            }
            // The commit ends the drive, so the next drive starts in a transaction of its own.
            writes.flush();
            drive_failed |= writes.take_commit_failure();

            if bookmark_written
                && !drive_failed
                && let Some(monitor) = self.volume_monitors.get_mut(&drive_letter)
            {
                monitor.last_usn = batch.next_usn;
            }

            if drive_failed {
                self.fail_drive(drive_letter);
                any_failed = true;
            }
        }

        self.ipc_state.update_from_memory_index();

        any_failed
    }

    /// Apply one USN journal record of `drive_letter` to the index and the directory path cache.
    ///
    /// Returns false when a change to the index failed.
    fn apply_usn_change(&mut self, writes: &mut ChangeBatch, drive_letter: char, change: &UsnChange) -> bool {
        // Handle deletions specially - use MFT reference directly since path may not be resolvable
        if change.is_delete() {
            let applied = if change.is_directory {
                let key = DirectoryCacheKey {
                    drive_letter,
                    mft_reference: change.file_reference,
                };
                let path = self.path_cache.get(&key).map(str::to_string).or_else(|| {
                    let volume_id = self.drive_volume_id(drive_letter)?;
                    writes
                        .get_path_by_mft_reference(volume_id, change.file_reference)
                        .ok()?
                });
                // A deleted directory that is neither cached nor indexed was outside the index.
                path.is_none_or(|path| self.update_directory_index(writes, drive_letter, change, &path))
            } else {
                // NTFS reuses the MFT record of a deleted file right away, often within the same batch
                // when a copy program moves files, so the delete applies before the records that follow.
                self.delete_by_reference(writes, drive_letter, change.file_reference)
            };
            debug!("File deleted: {} (MFT ref {})", change.name, change.file_reference);
            return applied;
        }

        if change.is_rename_old() {
            return true;
        }

        // For non-delete events, try to resolve the path from parent reference and name
        let Some(path) = self.resolve_usn_path_inner(writes, drive_letter, change.parent_reference, &change.name)
        else {
            if change.is_rename_new() {
                // Every indexed directory resolves through the path cache or the index,
                // so an unresolvable parent is outside the index,
                // such as an unindexed folder or `$Extend\$Deleted` during a POSIX delete.
                return self.remove_moved_out_of_index(writes, drive_letter, change);
            }
            if change.is_create() {
                trace!("Ignoring {} created outside the index", change.name);
            }
            return true;
        };

        if !self.should_index_path(&path) {
            return self.handle_out_of_scope_change(writes, drive_letter, change, path);
        }
        let mut applied = true;
        if change.is_directory {
            applied &= self.update_directory_index(writes, drive_letter, change, &path);
        } else if change.is_rename_new() {
            applied &= self.update_renamed_file(writes, drive_letter, change, &path);
        }
        // Convert to event
        if let Some(event) = Self::usn_change_to_event(change, &path) {
            let journal_file = JournalFile {
                file_reference: change.file_reference,
                volume_id: self.drive_volume_id(drive_letter),
            };
            applied &= self.handle_change_event_from(writes, event, Some(journal_file));
        }
        applied
    }

    /// Remove an entry renamed into a directory outside the index, and its subtree for a directory.
    ///
    /// Returns false when removing the indexed entries failed.
    fn remove_moved_out_of_index(&mut self, writes: &mut ChangeBatch, drive_letter: char, change: &UsnChange) -> bool {
        let Some(volume_id) = self.drive_volume_id(drive_letter) else {
            return true;
        };
        if !writes.has_database() {
            return false;
        }
        if change.is_directory {
            let key = DirectoryCacheKey {
                drive_letter,
                mft_reference: change.file_reference,
            };
            let old_path = self.path_cache.get(&key).map(str::to_string).or_else(|| {
                writes
                    .get_path_by_mft_reference(volume_id, change.file_reference)
                    .ok()
                    .flatten()
            });
            if let Some(old_path) = old_path {
                if let Err(error) = writes.delete_files_under_path(&old_path) {
                    warn!("Could not remove directory moved out of the index: {error:#}");
                    return false;
                }
                debug!("Directory moved out of the index: {old_path}");
                self.path_cache.remove_subtree(drive_letter, &old_path);
            }
        } else if let Err(error) = writes.delete_file_by_mft_reference(volume_id, change.file_reference) {
            warn!("Could not remove file moved out of the index: {error:#}");
            return false;
        }
        true
    }

    /// Handle a USN event whose resolved path falls outside the configured index scope.
    fn handle_out_of_scope_change(
        &mut self,
        writes: &mut ChangeBatch,
        drive_letter: char,
        change: &UsnChange,
        path: String,
    ) -> bool {
        if change.is_directory {
            let key = DirectoryCacheKey {
                drive_letter,
                mft_reference: change.file_reference,
            };
            // The cache holds the directories of MFT scans and journal records,
            // so a directory that a walk indexed is found through its stored file reference.
            let old_path = if change.is_rename_new() {
                self.path_cache.get(&key).map(str::to_string).or_else(|| {
                    let volume_id = self.journal_volume_id(drive_letter, &path)?;
                    writes
                        .get_path_by_mft_reference(volume_id, change.file_reference)
                        .ok()?
                })
            } else {
                None
            };
            if let Some(old_path) = old_path {
                if writes.has_database()
                    && let Err(error) = writes.delete_files_under_path(&old_path)
                {
                    warn!("Could not remove directory moved out of scope: {error:#}");
                    return false;
                }
                self.path_cache.rebase_subtree(drive_letter, &old_path, &path);
            }
            self.path_cache.insert(key, path);
        } else if change.is_rename_new()
            && let Some(volume_id) = self.journal_volume_id(drive_letter, &path)
            && writes.has_database()
            && let Err(error) = writes.delete_file_by_mft_reference(volume_id, change.file_reference)
        {
            warn!("Could not remove file moved out of scope: {error:#}");
            return false;
        }
        true
    }

    /// Reconcile an indexed file moved or renamed to `path` using its MFT file reference.
    fn update_renamed_file(
        &self,
        writes: &mut ChangeBatch,
        drive_letter: char,
        change: &UsnChange,
        path: &str,
    ) -> bool {
        let Some(volume_id) = self.journal_volume_id(drive_letter, path) else {
            return false;
        };
        if !writes.has_database() {
            return false;
        }
        match writes.get_path_by_mft_reference(volume_id, change.file_reference) {
            Ok(Some(old_path)) if old_path != path => {
                // A rename over an existing file replaces it,
                // so the destination row is replaced in the same transaction.
                if let Err(error) =
                    writes.reconcile_moved_file(&old_path, path, &change.name, Some(change.file_reference))
                {
                    error!("Failed to move indexed path {}: {}", old_path, error);
                    return false;
                }
            }
            Err(error) => {
                error!("Failed to find old path for renamed file {}: {}", path, error);
                return false;
            }
            _ => {}
        }
        true
    }

    /// Drain queued filesystem watcher events and apply them to the database and memory index.
    ///
    /// The events of one drain are written in bounded transactions instead of one per event.
    fn process_watcher_events(&mut self) -> bool {
        let mut watcher_events: Vec<FileChangeEvent> = Vec::new();
        if let Some(ref mut receiver) = self.watcher_receiver {
            while let Ok(event) = receiver.try_recv() {
                watcher_events.push(event);
            }
        }

        if watcher_events.is_empty() {
            return false;
        }

        let mut needs_rescan = false;
        let mut writes = self.begin_changes();
        for event in watcher_events {
            needs_rescan |= !self.handle_change_event_from(&mut writes, event, None);
            writes.end_change();
        }
        needs_rescan |= !writes.finish();

        self.ipc_state.update_from_memory_index();

        needs_rescan
    }

    /// Remove the entry indexed under the MFT `reference` of the volume of `drive_letter`.
    ///
    /// Returns false when the volume is not indexed or the delete fails.
    fn delete_by_reference(&self, writes: &mut ChangeBatch, drive_letter: char, reference: u64) -> bool {
        if !writes.has_database() {
            return false;
        }
        let Some(volume_id) = self.drive_volume_id(drive_letter) else {
            error!("No indexed volume for USN deletions on {}:", drive_letter);
            return false;
        };
        match writes.delete_file_by_mft_reference(volume_id, reference) {
            Ok(deleted) => {
                if deleted > 0 {
                    debug!("Deleted the entry of MFT reference {reference} from {drive_letter}:");
                }
                true
            }
            Err(error) => {
                error!("Failed to delete files by MFT reference: {}", error);
                false
            }
        }
    }

    /// Resolve a full path from USN change data (inner version that borrows `path_cache`).
    ///
    /// A parent that is not cached is looked up through `writes`,
    /// which also finds the directories indexed earlier in the same batch.
    fn resolve_usn_path_inner(
        &self,
        writes: &ChangeBatch,
        drive_letter: char,
        parent_reference: u64,
        name: &str,
    ) -> Option<String> {
        let key = DirectoryCacheKey {
            drive_letter,
            mft_reference: parent_reference,
        };
        // Try to get parent path from cache
        if let Some(parent_path) = self.path_cache.get(&key) {
            return Some(format!("{parent_path}\\{name}"));
        }

        // If parent is root (reference 5), construct path directly
        if parent_reference == 5 {
            return Some(format!("{drive_letter}:\\{name}"));
        }

        if let Some(volume_id) = self.drive_volume_id(drive_letter)
            && let Ok(Some(parent_path)) = writes.get_path_by_mft_reference(volume_id, parent_reference)
        {
            return Some(format!("{parent_path}\\{name}"));
        }

        trace!(
            "Could not resolve path for file '{}' with parent ref {}",
            name, parent_reference
        );
        None
    }

    /// Update the database and directory path cache for a USN directory create, rename, or delete.
    fn update_directory_index(
        &mut self,
        writes: &mut ChangeBatch,
        drive_letter: char,
        change: &UsnChange,
        path: &str,
    ) -> bool {
        let key = DirectoryCacheKey {
            drive_letter,
            mft_reference: change.file_reference,
        };
        if change.is_delete() {
            if writes.has_database()
                && let Err(error) = writes.delete_files_under_path(path)
            {
                error!("Failed to remove deleted directory subtree {}: {}", path, error);
                return false;
            }
            self.path_cache.remove_subtree(drive_letter, path);
        } else if change.is_rename_new() {
            let old_path = self.path_cache.get(&key).map(str::to_string).or_else(|| {
                let volume_id = self.journal_volume_id(drive_letter, path)?;
                writes
                    .get_path_by_mft_reference(volume_id, change.file_reference)
                    .ok()?
            });
            if let Some(old_path) = old_path
                && old_path != path
            {
                let mut pruned_directories = Vec::new();
                if writes.has_database() {
                    match writes.reconcile_moved_directory_in_scope(&old_path, path, &change.name, &self.scope) {
                        Ok(outcome) => pruned_directories = outcome.pruned_directories,
                        Err(error) => {
                            error!("Failed to rebase renamed directory {}: {}", old_path, error);
                            return false;
                        }
                    }
                }
                // A directory moved in from outside the index has no indexed entries to rebase,
                // and the created event that follows the rename walks and indexes its contents.
                self.path_cache.rebase_subtree(drive_letter, &old_path, path);
                for pruned in pruned_directories {
                    self.path_cache.remove_subtree(drive_letter, &pruned);
                }
            }
            self.path_cache.insert(key, path.to_string());
        } else if change.is_create() {
            self.path_cache.insert(key, path.to_string());
        }
        true
    }

    /// Return whether `path` is included by the daemon's configured scope and volume roots.
    fn should_index_path(&self, path: &str) -> bool {
        let volume_mount =
            find_most_specific_volume(path, &self.volume_mounts).map(|volume| volume.mount_point.as_str());
        self.scope.is_included(path, volume_mount)
    }

    /// Handle a file change event by updating the database.
    #[cfg(test)]
    fn handle_change_event(&self, event: FileChangeEvent) {
        let _ = self.apply_change_event(event, None);
    }

    /// Apply one filesystem change event in a transaction of its own and publish it to the memory index.
    #[cfg(test)]
    fn apply_change_event(&self, event: FileChangeEvent, file_reference: Option<u64>) -> bool {
        let mut writes = self.begin_changes();
        let journal_file = file_reference.map(|file_reference| JournalFile {
            file_reference,
            volume_id: None,
        });
        let applied = self.handle_change_event_from(&mut writes, event, journal_file);
        writes.finish() && applied
    }

    /// Resolve a full path from USN change data against the committed index.
    #[cfg(test)]
    fn resolve_usn_path(&self, drive_letter: char, parent_reference: u64, name: &str) -> Option<String> {
        self.resolve_usn_path_inner(&self.begin_changes(), drive_letter, parent_reference, name)
    }

    /// Start a batch for the index writes of one poll, with no write transaction open yet.
    fn begin_changes(&self) -> ChangeBatch {
        ChangeBatch::new(self.database.clone(), Arc::clone(&self.ipc_state), self.batch_limits)
    }

    /// Apply a filesystem change event to the index through `writes`.
    ///
    /// An event that comes from a journal record also carries the file the record is about.
    fn handle_change_event_from(
        &self,
        writes: &mut ChangeBatch,
        event: FileChangeEvent,
        journal_file: Option<JournalFile>,
    ) -> bool {
        if !writes.has_database() {
            return false;
        }

        match event {
            FileChangeEvent::Created(path) => self.handle_created_event(writes, &path, journal_file),
            FileChangeEvent::Modified(path) => self.handle_modified_event(writes, &path, journal_file),
            FileChangeEvent::Deleted(path) => self.handle_deleted_event(writes, &path),
            FileChangeEvent::Renamed { from, to } => self.handle_renamed_event(writes, &from, &to, journal_file),
        }
    }

    /// Index a newly created file or populated directory tree.
    fn handle_created_event(&self, writes: &mut ChangeBatch, path: &Path, journal_file: Option<JournalFile>) -> bool {
        debug!("File created: {}", path.display());
        let Some(path_str) = path.to_str() else {
            warn!("Skipping non-UTF-8 created path: {}", path.display());
            return true;
        };
        if !self.should_index_path(path_str) {
            return true;
        }

        let Some(volume_id) = self.event_volume_id(journal_file, path) else {
            trace!("No volume found for path: {}", path.display());
            return false;
        };

        let Ok(metadata) = std::fs::metadata(path) else {
            return true;
        };
        let mut entry = FileEntry::from_metadata(volume_id, path, &metadata);
        entry.mft_reference = journal_file.map(|file| file.file_reference);

        if let Err(error) = writes.insert_file(&entry) {
            error!("Failed to insert file {}: {}", path.display(), error);
            return false;
        }

        !metadata.is_dir() || self.index_directory_descendants(writes, volume_id, path)
    }

    /// Refresh metadata for a modified entry, or delete it if it is already gone.
    fn handle_modified_event(&self, writes: &mut ChangeBatch, path: &Path, journal_file: Option<JournalFile>) -> bool {
        debug!("File modified: {}", path.display());
        let Some(path_str) = path.to_str() else {
            warn!("Skipping non-UTF-8 modified path: {}", path.display());
            return true;
        };
        match std::fs::metadata(path) {
            Ok(metadata) => {
                if !self.should_index_path(path_str) {
                    return true;
                }
                let Some(volume_id) = self.event_volume_id(journal_file, path) else {
                    trace!("No volume found for modified path: {}", path.display());
                    return false;
                };
                let mut entry = FileEntry::from_metadata(volume_id, path, &metadata);
                entry.mft_reference = journal_file.map(|file| file.file_reference);
                if let Err(error) = writes.insert_file(&entry) {
                    error!("Failed to update modified file {}: {}", path.display(), error);
                    return false;
                }
                true
            }
            // The record of a drive that went away is read again once the drive is back.
            Err(_) if journal_file.is_some() && !mount_root_is_available(path) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.keeps_unavailable_entries(path) || self.handle_deleted_event(writes, path)
            }
            Err(_) => true,
        }
    }

    /// Update the index for a renamed file or directory, walking incoming directories if needed.
    fn handle_renamed_event(
        &self,
        writes: &mut ChangeBatch,
        from: &Path,
        to: &Path,
        journal_file: Option<JournalFile>,
    ) -> bool {
        debug!("File renamed: {} -> {}", from.display(), to.display());

        let from_str = from.to_string_lossy();
        let previous = match writes.get_file_by_path(&from_str) {
            Ok(previous) => previous,
            Err(error) => {
                error!("Failed to look up renamed path {}: {}", from.display(), error);
                return false;
            }
        };
        let to_str = to.to_string_lossy();
        if !self.should_index_path(&to_str) {
            return Self::remove_indexed_path(writes, &from_str, previous.is_some_and(|entry| entry.is_directory));
        }

        let to_metadata = std::fs::metadata(to).ok();
        if to_metadata.is_none() && self.keeps_unavailable_entries(to) {
            return true;
        }

        if previous.is_some_and(|entry| entry.is_directory) {
            // Do not rebase an indexed directory subtree under a destination that exists on disk as a regular file.
            if to_metadata.as_ref().is_none_or(std::fs::Metadata::is_dir) {
                return self.rename_indexed_directory(writes, from, to);
            }
            if !from.exists()
                && let Err(error) = writes.delete_files_under_path(&from_str)
            {
                error!("Failed to delete old directory path {}: {}", from.display(), error);
                return false;
            }
        } else if let Err(error) = writes.delete_file_by_path(&from_str) {
            error!("Failed to delete old path {}: {}", from.display(), error);
            return false;
        }

        let Some(volume_id) = self.event_volume_id(journal_file, to) else {
            trace!("No volume found for renamed path: {}", to.display());
            return false;
        };

        if let Some(metadata) = to_metadata {
            let mut entry = FileEntry::from_metadata(volume_id, to, &metadata);
            entry.mft_reference = journal_file.map(|file| file.file_reference);

            if let Err(error) = writes.insert_file(&entry) {
                error!("Failed to insert renamed file {}: {}", to.display(), error);
                return false;
            }
            if metadata.is_dir() && !self.index_directory_descendants(writes, volume_id, to) {
                return false;
            }
        }
        true
    }

    /// Walk and index all in-scope descendants of a newly arrived or renamed directory.
    ///
    /// The walk can take long, so the open write transaction is committed once it reaches its time limit,
    /// and the entries found are written after the walk.
    fn index_directory_descendants(&self, writes: &mut ChangeBatch, volume_id: i64, root_dir: &Path) -> bool {
        self.index_directory_descendants_with(writes, volume_id, root_dir, |directory| std::fs::read_dir(directory))
    }

    /// Walk and index the descendants of an incoming directory, listing each directory with `read_directory`.
    ///
    /// A directory or an entry that cannot be read is skipped with a warning, as a scan does,
    /// since a scan could not read it either.
    /// Temporary directories often disappear between their listing and their own read.
    fn index_directory_descendants_with(
        &self,
        writes: &mut ChangeBatch,
        volume_id: i64,
        root_dir: &Path,
        read_directory: impl Fn(&Path) -> std::io::Result<std::fs::ReadDir>,
    ) -> bool {
        let mut stack = vec![root_dir.to_path_buf()];
        let mut batch = Vec::new();
        // Walked entries on NTFS store their file references,
        // so journal records of changes inside walked folders resolve their parent through the index.
        let reads_references = self
            .database
            .as_ref()
            .is_some_and(|database| database.is_ntfs_volume(volume_id).unwrap_or(false));

        while let Some(current_dir) = stack.pop() {
            writes.flush_if_due();
            let entries = match read_directory(&current_dir) {
                Ok(entries) => entries,
                Err(error) => {
                    warn!("Could not walk incoming directory {}: {}", current_dir.display(), error);
                    continue;
                }
            };

            for entry_result in entries {
                let dir_entry = match entry_result {
                    Ok(dir_entry) => dir_entry,
                    Err(error) => {
                        warn!("Could not read an entry of {}: {}", current_dir.display(), error);
                        continue;
                    }
                };
                let child_path = dir_entry.path();
                let Some(child_str) = child_path.to_str() else {
                    warn!(
                        "Skipping non-UTF-8 path in incoming directory: {}",
                        child_path.display()
                    );
                    continue;
                };
                if !self.should_index_path(child_str) {
                    continue;
                }
                let Ok(metadata) = dir_entry.metadata() else {
                    continue;
                };
                let is_dir = metadata.is_dir();
                let mut entry = FileEntry::from_metadata(volume_id, &child_path, &metadata);
                if reads_references {
                    entry.mft_reference = file_reference(&child_path);
                }
                batch.push(entry);
                if is_dir {
                    stack.push(child_path);
                }
            }
        }

        if batch.is_empty() {
            return true;
        }
        // The entries inserted before a failed one stay in the index, in the database and in memory.
        if let Err(failure) = writes.insert_files_until_error(&batch) {
            if let Some(failed_path) = failure.failed_path {
                error!(
                    "Failed to index descendant {} of incoming directory {}: {}",
                    failed_path,
                    root_dir.display(),
                    failure.error
                );
            } else {
                error!(
                    "Failed to index descendants of incoming directory {}: {:#}",
                    root_dir.display(),
                    failure.error
                );
            }
            return false;
        }
        true
    }

    /// The index volume that the journal records of `drive_letter` are about.
    fn drive_volume_id(&self, drive_letter: char) -> Option<i64> {
        self.volume_monitors
            .get(&drive_letter)
            .map(|monitor| monitor.volume_id)
            .or_else(|| self.get_volume_id_for_path(Path::new(&format!("{drive_letter}:"))))
    }

    /// The index volume of a journal record of `drive_letter` that resolved to `path`.
    fn journal_volume_id(&self, drive_letter: char, path: &str) -> Option<i64> {
        self.drive_volume_id(drive_letter)
            .or_else(|| self.get_volume_id_for_path(Path::new(path)))
    }

    /// The index volume that a change of `path` is written to.
    fn event_volume_id(&self, journal_file: Option<JournalFile>, path: &Path) -> Option<i64> {
        journal_file
            .and_then(|file| file.volume_id)
            .or_else(|| self.get_volume_id_for_path(path))
    }

    /// Get the most specific indexed volume ID for `path` using component-aware mount matching.
    fn get_volume_id_for_path(&self, path: &std::path::Path) -> Option<i64> {
        let path_str = path.to_string_lossy();
        if let Some(volume) = find_most_specific_volume(&path_str, &self.volume_mounts) {
            return Some(volume.volume_id);
        }

        let db = self.database.as_ref()?;
        db.get_volume_id_for_path(&path_str).ok().flatten()
    }

    /// Start the embedded `filefind-web` server, handling bind contention without stopping the daemon.
    async fn start_embedded_web_server(
        &mut self,
        database_path: &Path,
        ipc_sender: mpsc::Sender<IpcToDaemon>,
    ) -> Result<()> {
        let control = Arc::new(EmbeddedDaemonControl::new(Arc::clone(&self.ipc_state), ipc_sender));
        let source = filefind_web::InProcessSource::embedded_daemon(
            Arc::clone(&self.ipc_state.memory_index),
            self.database.clone(),
            Some(database_path.to_path_buf()),
            control,
        )
        .with_scope(self.scope.clone());
        let web_options =
            filefind_web::WebServerOptions::from_config(&self.config.web, self.config.daemon.path_mappings.clone());

        match filefind_web::start_web_server(
            Arc::new(filefind_web::WebDataSource::InProcess(source)),
            web_options.clone(),
        )
        .await
        {
            Ok(server) => {
                let url = server.url();
                info!("Embedded filefind-web dashboard listening at {url}");
                if self.verbose() {
                    print_green!("Web dashboard listening at {url}");
                }
                self.web_dashboard_state = WebDashboardState::Running { url };
                self.web_server = Some(server);
                Ok(())
            }
            Err(error) if filefind_web::is_addr_in_use(&error) => {
                let url = filefind_web::format_host_port_url(&web_options.host, web_options.port);
                let probe_host = web_options.host.clone();
                let probe_port = web_options.port;
                let probe =
                    tokio::task::spawn_blocking(move || filefind_web::probe_existing_server(&probe_host, probe_port))
                        .await
                        .unwrap_or(filefind_web::ServerProbe::OtherListener);
                let expected_database_id = database_identity(database_path);
                let dashboard_state =
                    classify_embedded_bind_contention(probe, &expected_database_id, web_options.allow_mutations, &url);
                match &dashboard_state {
                    WebDashboardState::ExternalCompatible { url } => {
                        info!(
                            "Embedded filefind-web dashboard skipped because a compatible live standalone dashboard \
                             is already listening at {url}"
                        );
                        if self.verbose() {
                            print_yellow!(
                                "Embedded web dashboard skipped: compatible live dashboard already listening at {url}"
                            );
                        }
                    }
                    WebDashboardState::ExternalIncompatible { url, reason } => {
                        warn!(
                            "Embedded filefind-web dashboard could not bind at {url}: {reason}. \
                             Daemon indexing and IPC continue without an embedded web server."
                        );
                        if self.verbose() {
                            print_yellow!("Embedded web dashboard disabled ({url}): {reason}");
                        }
                    }
                    WebDashboardState::PortOccupied { url } => {
                        warn!(
                            "Embedded filefind-web dashboard could not bind at {url}: port is occupied by an \
                             unrelated listener. Daemon indexing and IPC continue without an embedded web server."
                        );
                        if self.verbose() {
                            print_yellow!("Embedded web dashboard disabled: unrelated listener already bound at {url}");
                        }
                    }
                    WebDashboardState::Disabled | WebDashboardState::Running { .. } => {}
                }
                self.web_dashboard_state = dashboard_state;
                Ok(())
            }
            Err(error) => Err(error).context("Failed to start embedded filefind-web dashboard"),
        }
    }

    /// Reload the in-memory index from the database, if open.
    fn reload_memory_index(&self) -> Result<()> {
        if let Some(ref database) = self.database {
            let _ = self.ipc_state.reload_memory_index(database)?;
        }
        Ok(())
    }

    /// Publish a fresh snapshot whenever `database` holds a newer durable revision than the live memory index.
    fn sync_memory_index_if_stale(&self) {
        if let Some(ref database) = self.database
            && let Err(error) = self.ipc_state.sync_if_stale(database)
        {
            warn!("Failed to synchronize in-memory index with database revision: {error:#}");
        }
    }

    /// Publish an in-place delta after a durable write, falling back to a full snapshot reload on any revision gap.
    fn publish_delta(
        &self,
        db: &Database,
        committed_revision: Option<u64>,
        apply_delta: impl FnOnce(&mut filefind_common::MemoryIndex),
    ) {
        if let Err(error) = self
            .ipc_state
            .publish_delta_or_reload(db, committed_revision, apply_delta)
        {
            warn!("Failed to publish in-memory index delta: {error:#}");
        }
    }

    /// Build the path cache from the database for faster path resolution.
    fn build_path_cache(&mut self) -> Result<()> {
        let Some(ref db) = self.database else {
            return Ok(());
        };

        let volumes = db.get_all_volumes()?;
        self.volume_mounts = volumes.iter().filter_map(VolumeMount::from_volume).collect();

        // Query all directories with MFT references
        self.path_cache.clear();
        for directory in db.get_directory_mft_paths()? {
            if let Some(drive_letter) = directory
                .mount_point
                .chars()
                .next()
                .map(|drive| drive.to_ascii_uppercase())
            {
                self.path_cache.insert(
                    DirectoryCacheKey {
                        drive_letter,
                        mft_reference: directory.mft_reference,
                    },
                    directory.full_path,
                );
            }
        }

        info!("Built path cache with {} directory entries", self.path_cache.len());
        let _ = self.ipc_state.take_drained_directory_changes();

        Ok(())
    }

    /// Apply any queued directory changes that IPC or web reader threads drained into `path_cache`.
    fn apply_drained_directory_changes(&mut self) {
        for change in self.ipc_state.take_drained_directory_changes() {
            self.update_path_cache_for_queued_change(&change);
        }
    }

    /// Apply the path changes other tools queued, and move or drop the cached directories they changed.
    ///
    /// Checking for queued changes is one cheap query, so this runs on every loop tick.
    fn apply_queued_path_changes(&mut self) {
        self.apply_drained_directory_changes();

        let Some(ref database) = self.database else {
            return;
        };
        match index_queue::pending_count(database) {
            Ok(0) => {
                self.ipc_state.pending_changes.store(0, Ordering::Relaxed);
                return;
            }
            Ok(count) => {
                self.ipc_state.pending_changes.store(count, Ordering::Relaxed);
            }
            Err(error) => {
                warn!("Failed to check queued index changes: {error:#}");
                return;
            }
        }
        let updater = match IndexUpdater::open_with_config(&self.config) {
            Ok(Some(updater)) => updater,
            Ok(None) => return,
            Err(error) => {
                warn!("Failed to open the index for queued changes: {error:#}");
                return;
            }
        };

        let drain = index_queue::drain_pending(&updater);
        for change in &drain.directory_changes {
            self.update_path_cache_for_queued_change(change);
        }
        info!(
            "Applied {} queued index change batch(es): {} moved, {} removed, {} added, {} unchanged",
            drain.batches, drain.report.moved, drain.report.removed, drain.report.added, drain.report.not_indexed
        );
        for error in &drain.report.errors {
            warn!("Queued index change failed: {error}");
        }
        if drain.batches > 0
            && let Err(error) = self.reload_memory_index()
        {
            warn!("Failed to reload in-memory index after queued updates: {error:#}");
            if let Some(ref database) = self.database {
                self.ipc_state.update_from_database(database);
            }
        }
        if let Some(ref database) = self.database
            && let Ok(remaining) = index_queue::pending_count(database)
        {
            self.ipc_state.pending_changes.store(remaining, Ordering::Relaxed);
        }
    }

    /// Follow a queued directory move or removal in the directory path cache.
    ///
    /// A rename on the same drive keeps the MFT references, so the cached subtree moves with it.
    /// A move to another drive gives the copies new references, which the journal of that drive reports.
    fn update_path_cache_for_queued_change(&mut self, change: &PathChange) {
        match change {
            PathChange::Moved { from, to, .. } => {
                let from = from.to_string_lossy();
                let to = to.to_string_lossy();
                let Some(from_drive) = extract_drive_letter_from_str(&from).map(|drive| drive.to_ascii_uppercase())
                else {
                    return;
                };
                let to_drive = extract_drive_letter_from_str(&to).map(|drive| drive.to_ascii_uppercase());
                if to_drive == Some(from_drive) {
                    self.path_cache.rebase_subtree(from_drive, &from, &to);
                } else {
                    self.path_cache.remove_subtree(from_drive, &from);
                }
            }
            PathChange::Removed { path, .. } => {
                let path = path.to_string_lossy();
                if let Some(drive) = extract_drive_letter_from_str(&path) {
                    self.path_cache.remove_subtree(drive.to_ascii_uppercase(), &path);
                }
            }
            // The cache is only used for drives with a journal, which reports each new directory with its reference.
            PathChange::Created { .. } => {}
        }
    }

    /// Move an indexed directory and every entry under it to the renamed path in one transaction,
    /// pruning any descendants that become excluded at their new paths.
    fn rename_indexed_directory(&self, writes: &mut ChangeBatch, from: &Path, to: &Path) -> bool {
        let from_str = from.to_string_lossy();
        let to_str = to.to_string_lossy();
        let new_name = filefind_common::scope::extract_entry_name(&to_str);

        match writes.reconcile_moved_directory_in_scope(&from_str, &to_str, new_name, &self.scope) {
            Ok(outcome) => {
                debug!(
                    "Moved {} indexed entries (pruned {}) from {} to {}",
                    outcome.moved,
                    outcome.pruned,
                    from.display(),
                    to.display()
                );
                true
            }
            Err(error) => {
                error!(
                    "Failed to move indexed directory {} -> {}: {}",
                    from.display(),
                    to.display(),
                    error
                );
                false
            }
        }
    }

    /// Remove a deleted file or directory subtree from the index.
    ///
    /// The root of a watch is reported as deleted when its share goes away, so its entries stay.
    /// The scan requested instead lets the pruner decide what is missing.
    fn handle_deleted_event(&self, writes: &mut ChangeBatch, path: &Path) -> bool {
        if let Some(watcher) = &self.file_watcher
            && watcher.watched_paths().iter().any(|root| root == path)
        {
            warn!("Watched path is gone, keeping its entries: {}", path.display());
            watcher.request_rescan();
            return true;
        }
        debug!("File deleted: {}", path.display());
        let path_str = path.to_string_lossy();
        let is_directory = match writes.get_file_by_path(&path_str) {
            Ok(entry) => entry.is_some_and(|entry| entry.is_directory),
            Err(error) => {
                error!("Failed to look up deleted path {}: {}", path.display(), error);
                return false;
            }
        };
        Self::remove_indexed_path(writes, &path_str, is_directory)
    }

    /// Whether the missing `path` went away with its watched root or its volume, which requests a scan.
    ///
    /// Its entries then stay, as those of a disconnected drive do.
    fn keeps_unavailable_entries(&self, path: &Path) -> bool {
        let Some(watcher) = &self.file_watcher else {
            return false;
        };
        if !watcher.is_root_gone(path) {
            return false;
        }
        warn!(
            "The root of a missing path is gone too, keeping its entries: {}",
            path.display()
        );
        watcher.request_rescan();
        true
    }

    /// Delete one indexed file or directory subtree from the index through `writes`.
    fn remove_indexed_path(writes: &mut ChangeBatch, path_str: &str, is_directory: bool) -> bool {
        let result = if is_directory {
            writes.delete_files_under_path(path_str).map(|_| ())
        } else {
            writes.delete_file_by_path(path_str).map(|_| ())
        };
        if let Err(error) = result {
            error!("Failed to delete {path_str}: {error}");
            return false;
        }
        true
    }

    /// Convert a USN change to a file change event.
    fn usn_change_to_event(change: &UsnChange, full_path: &str) -> Option<FileChangeEvent> {
        let path = PathBuf::from(full_path);

        if change.is_create() {
            Some(FileChangeEvent::Created(path))
        } else if change.is_delete() {
            Some(FileChangeEvent::Deleted(path))
        } else if change.is_rename_new() {
            Some(FileChangeEvent::Created(path))
        } else if change.is_modify() {
            Some(FileChangeEvent::Modified(path))
        } else {
            None
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Ensure shutdown is signalled
        self.shutdown.store(true, Ordering::Relaxed);
    }
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            foreground: false,
            rescan: false,
            web: false,
            log_level: None,
            verbose: false,
            usn_poll_interval_ms: DEFAULT_USN_POLL_INTERVAL_MS,
            watcher_debounce_ms: DEFAULT_WATCHER_DEBOUNCE_MS,
        }
    }
}

impl std::fmt::Display for DaemonState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped => write!(f, "stopped"),
            Self::Starting => write!(f, "starting"),
            Self::Running => write!(f, "running"),
            Self::Stopping => write!(f, "stopping"),
        }
    }
}

/// Classify why an embedded `filefind-web` bind failed with `AddrInUse`.
fn classify_embedded_bind_contention(
    probe: filefind_web::ServerProbe,
    expected_database_id: &str,
    expected_allow_mutations: bool,
    url: &str,
) -> WebDashboardState {
    match probe {
        filefind_web::ServerProbe::FilefindWeb(health) => {
            if health.source == filefind_web::DataSourceKind::OfflineDatabase {
                return WebDashboardState::ExternalIncompatible {
                    url: url.to_string(),
                    reason: "an offline filefind-web snapshot is occupying this port and cannot serve live updates"
                        .to_string(),
                };
            }
            if health.database_id.as_deref() != Some(expected_database_id) {
                return WebDashboardState::ExternalIncompatible {
                    url: url.to_string(),
                    reason: "a filefind-web dashboard for a different index database is occupying this port"
                        .to_string(),
                };
            }
            if health.allow_mutations != expected_allow_mutations {
                return WebDashboardState::ExternalIncompatible {
                    url: url.to_string(),
                    reason: format!(
                        "a filefind-web dashboard with allow_mutations={} is occupying this port (expected {})",
                        health.allow_mutations, expected_allow_mutations
                    ),
                };
            }
            WebDashboardState::ExternalCompatible { url: url.to_string() }
        }
        filefind_web::ServerProbe::OtherListener | filefind_web::ServerProbe::NotRunning => {
            WebDashboardState::PortOccupied { url: url.to_string() }
        }
    }
}

/// Resolve uppercase drive letters to monitor from `paths`, falling back to `detected_ntfs` when `paths` is empty.
fn configured_drives_for_paths(paths: &[String], detected_ntfs: &[char]) -> Vec<char> {
    let mut drives: Vec<char> = if paths.is_empty() {
        detected_ntfs.iter().map(char::to_ascii_uppercase).collect()
    } else {
        paths
            .iter()
            .filter_map(|path_str| extract_drive_letter_from_str(path_str))
            .collect()
    };

    drives.sort_unstable();
    drives.dedup();
    drives
}

/// Return paths outside `journal_drives` that need the file watcher instead of a USN journal.
///
/// When `paths` is empty, any drive in `detected_ntfs` without an active journal monitor falls back to the watcher.
///
/// The journal of a drive names the content of a linked directory by another path, so such a path is included,
/// with `resolve` as for [`is_linked_directory`].
fn paths_without_journal_for(
    paths: &[String],
    detected_ntfs: &[char],
    journal_drives: &[char],
    resolve: impl Fn(&Path) -> std::io::Result<PathBuf>,
) -> Vec<PathBuf> {
    if paths.is_empty() {
        return configured_drives_for_paths(paths, detected_ntfs)
            .into_iter()
            .filter(|drive| !journal_drives.contains(drive))
            .map(|drive| PathBuf::from(format!("{drive}:")))
            .collect();
    }

    paths
        .iter()
        .filter_map(|path_str| {
            if path_str.is_empty() {
                return None;
            }
            if extract_drive_letter_from_str(path_str).is_some_and(|drive| journal_drives.contains(&drive))
                && !is_linked_directory(Path::new(path_str), &resolve)
            {
                return None;
            }
            Some(PathBuf::from(path_str))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use filefind_common::{FileEntry, IndexedVolume, VolumeType};
    use std::path::PathBuf;
    use tempfile::TempDir;

    #[test]
    fn test_usn_scope_respects_roots_and_exclusions() {
        let mut config = Config::default();
        config.daemon.paths = vec!["C:\\Docs".into()];
        config.daemon.exclude = vec!["*.tmp".into()];
        let daemon = Daemon::new(config, DaemonOptions::default());

        assert!(daemon.should_index_path("c:\\docs\\report.txt"));
        assert!(!daemon.should_index_path("C:\\Documents\\report.txt"));
        assert!(!daemon.should_index_path("C:\\Docs\\draft.tmp"));
        assert!(!daemon.should_index_path("D:\\Docs\\report.txt"));
    }

    #[test]
    fn test_usn_rename_over_an_indexed_file_replaces_it_without_a_rescan() {
        let mut config = Config::default();
        config.daemon.paths = vec!["C:\\Docs".into()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().expect("open database");
        let volume = IndexedVolume::new("USN-REPLACE".into(), "C:".into(), VolumeType::Ntfs);
        let volume_id = database.upsert_volume(&volume).expect("insert volume");
        for (name, path, reference) in [
            ("new.txt", "C:\\Docs\\new.txt", 100),
            ("saved.txt", "C:\\Docs\\saved.txt", 200),
        ] {
            let mut entry = FileEntry::new(volume_id, name.into(), path.into(), false);
            entry.mft_reference = Some(reference);
            database.insert_file(&entry).expect("insert entry");
        }
        daemon.database = Some(Arc::new(database));
        let change = UsnChange {
            usn: 1,
            file_reference: 100,
            parent_reference: 5,
            name: "saved.txt".into(),
            reason: 0x0000_2000,
            attributes: 0x20,
            is_directory: false,
        };

        let mut writes = daemon.begin_changes();
        assert!(
            daemon.update_renamed_file(&mut writes, 'C', &change, "C:\\Docs\\saved.txt"),
            "a rename over an indexed file must not request a rescan"
        );
        assert!(writes.finish());
        let database = daemon.database.as_ref().expect("database");
        assert_eq!(
            database.search_by_path("C:\\Docs\\new.txt", 1).expect("search"),
            [] as [filefind_common::FileEntry; 0]
        );
        assert_eq!(
            database
                .search_by_path("C:\\Docs\\saved.txt", 10)
                .expect("search")
                .len(),
            1
        );
    }

    #[test]
    #[cfg(windows)]
    fn test_queued_path_changes_update_index_and_path_cache() {
        let temp_dir = TempDir::new().expect("create temp directory");
        let root = temp_dir.path().join("root");
        let old_directory = root.join("Old");
        let new_directory = root.join("New");
        let removed_directory = root.join("Gone");
        std::fs::create_dir_all(&new_directory).expect("create renamed directory");
        std::fs::write(new_directory.join("child.txt"), "contents").expect("create child file");
        let path_string = |path: &Path| path.to_string_lossy().into_owned();
        let drive_letter = path_string(&root)
            .chars()
            .next()
            .expect("temp path has a drive letter")
            .to_ascii_uppercase();

        let database_path = temp_dir.path().join("filefind.db");
        let mut config = Config::default();
        config.daemon.paths = vec![path_string(&root)];
        config.daemon.database_path = Some(database_path.clone());
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open(&database_path).expect("open database");
        let volume = IndexedVolume::new("QUEUE".into(), format!("{drive_letter}:"), VolumeType::Ntfs);
        let volume_id = database.upsert_volume(&volume).expect("insert volume");
        for (path, is_directory) in [
            (old_directory.clone(), true),
            (old_directory.join("child.txt"), false),
            (removed_directory.clone(), true),
        ] {
            let name = path.file_name().expect("entry name").to_string_lossy().into_owned();
            database
                .insert_file(&FileEntry::new(volume_id, name, path_string(&path), is_directory))
                .expect("insert entry");
        }
        index_queue::enqueue(
            &database,
            &[
                PathChange::Moved {
                    from: old_directory.clone(),
                    to: new_directory.clone(),
                    is_directory: true,
                },
                PathChange::Removed {
                    path: removed_directory.clone(),
                    is_directory: true,
                },
            ],
            false,
        )
        .expect("queue changes");
        daemon.database = Some(Arc::new(database));
        let moved_key = DirectoryCacheKey {
            drive_letter,
            mft_reference: 42,
        };
        let removed_key = DirectoryCacheKey {
            drive_letter,
            mft_reference: 43,
        };
        daemon.path_cache.insert(moved_key, path_string(&old_directory));
        daemon.path_cache.insert(removed_key, path_string(&removed_directory));

        daemon.apply_queued_path_changes();

        let database = daemon.database.as_ref().expect("database");
        assert!(!index_queue::has_pending(database).expect("check queue"));
        let indexed = |path: &Path| {
            !database
                .search_by_path(&path_string(path), 1)
                .expect("search")
                .is_empty()
        };
        assert!(indexed(&new_directory.join("child.txt")));
        assert!(!indexed(&old_directory.join("child.txt")));
        assert!(!indexed(&removed_directory));
        assert_eq!(
            daemon.path_cache.get(&moved_key),
            Some(path_string(&new_directory).as_str())
        );
        assert_eq!(daemon.path_cache.get(&removed_key), None);
    }

    #[test]
    fn test_apply_queued_path_changes_without_database_is_a_no_op() {
        let mut daemon = Daemon::new(Config::default(), DaemonOptions::default());

        daemon.apply_queued_path_changes();

        assert!(daemon.database.is_none());
        assert!(daemon.path_cache.is_empty());
    }

    #[test]
    fn test_usn_directory_moved_out_of_scope_removes_indexed_subtree() {
        let mut config = Config::default();
        config.daemon.paths = vec!["C:\\Docs".into()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().expect("open database");
        let volume = IndexedVolume::new("USN-SCOPE".into(), "C:".into(), VolumeType::Ntfs);
        let volume_id = database.upsert_volume(&volume).expect("insert volume");
        for (name, path) in [("Old", "C:\\Docs\\Old"), ("child.txt", "C:\\Docs\\Old\\child.txt")] {
            database
                .insert_file(&FileEntry::new(volume_id, name.into(), path.into(), name == "Old"))
                .expect("insert entry");
        }
        daemon.database = Some(Arc::new(database));
        daemon.path_cache.insert(
            DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 42,
            },
            "C:\\Docs\\Old".into(),
        );
        let change = UsnChange {
            usn: 1,
            file_reference: 42,
            parent_reference: 5,
            name: "Old".into(),
            reason: 0x0000_2000,
            attributes: 0x10,
            is_directory: true,
        };

        let mut writes = daemon.begin_changes();
        assert!(daemon.handle_out_of_scope_change(&mut writes, 'C', &change, "C:\\Other\\Old".into()));
        assert!(writes.finish());
        assert_eq!(
            daemon.path_cache.get(&DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 42,
            }),
            Some("C:\\Other\\Old")
        );
        let database = daemon.database.as_ref().expect("database");
        assert_eq!(
            database.search_by_path("C:\\Docs\\Old\\child.txt", 1).expect("search"),
            [] as [filefind_common::FileEntry; 0]
        );
    }

    #[test]
    fn test_usn_directory_moved_out_of_scope_removes_a_subtree_known_only_to_the_index() {
        let mut config = Config::default();
        config.daemon.paths = vec!["C:\\Docs".into()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().expect("open database");
        let volume = IndexedVolume::new("USN-SCOPE".into(), "C:".into(), VolumeType::Ntfs);
        let volume_id = database.upsert_volume(&volume).expect("insert volume");
        for (name, path) in [("Old", "C:\\Docs\\Old"), ("child.txt", "C:\\Docs\\Old\\child.txt")] {
            let mut entry = FileEntry::new(volume_id, name.into(), path.into(), name == "Old");
            entry.mft_reference = (name == "Old").then_some(42);
            database.insert_file(&entry).expect("insert entry");
        }
        daemon.database = Some(Arc::new(database));
        let change = UsnChange {
            usn: 1,
            file_reference: 42,
            parent_reference: 5,
            name: "Old".into(),
            reason: 0x0000_2000,
            attributes: 0x10,
            is_directory: true,
        };

        let mut writes = daemon.begin_changes();
        assert!(daemon.handle_out_of_scope_change(&mut writes, 'C', &change, "C:\\Other\\Old".into()));
        assert!(writes.finish());
        assert_eq!(
            daemon.path_cache.get(&DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 42,
            }),
            Some("C:\\Other\\Old")
        );
        let database = daemon.database.as_ref().expect("database");
        assert_eq!(
            database.get_all_files().expect("read the index"),
            [] as [filefind_common::FileEntry; 0]
        );
    }

    #[test]
    fn test_daemon_state_display() {
        assert_eq!(DaemonState::Stopped.to_string(), "stopped");
        assert_eq!(DaemonState::Starting.to_string(), "starting");
        assert_eq!(DaemonState::Running.to_string(), "running");
        assert_eq!(DaemonState::Stopping.to_string(), "stopping");
    }

    #[test]
    fn test_daemon_state_display_all_variants() {
        // Verify all variants have distinct display strings
        let states = [
            DaemonState::Stopped,
            DaemonState::Starting,
            DaemonState::Running,
            DaemonState::Stopping,
        ];

        let displays: Vec<String> = states.iter().map(std::string::ToString::to_string).collect();

        // All should be unique
        for (index, display) in displays.iter().enumerate() {
            for (index_other, other) in displays.iter().enumerate() {
                if index != index_other {
                    assert_ne!(display, other, "State displays should be unique");
                }
            }
        }
    }

    #[test]
    fn test_daemon_state_debug() {
        let state = DaemonState::Running;
        let debug_str = format!("{state:?}");
        assert!(debug_str.contains("Running"));
    }

    #[test]
    fn test_daemon_state_clone_copy() {
        let state = DaemonState::Starting;
        let copied = state;
        assert_eq!(state, copied);
    }

    #[test]
    fn test_daemon_state_equality() {
        assert_eq!(DaemonState::Stopped, DaemonState::Stopped);
        assert_ne!(DaemonState::Stopped, DaemonState::Running);
        assert_ne!(DaemonState::Starting, DaemonState::Stopping);
    }

    #[test]
    fn test_daemon_options_default() {
        let options = DaemonOptions::default();
        assert!(!options.rescan);
        assert_eq!(options.usn_poll_interval_ms, DEFAULT_USN_POLL_INTERVAL_MS);
        assert_eq!(options.watcher_debounce_ms, DEFAULT_WATCHER_DEBOUNCE_MS);
    }

    #[test]
    fn test_daemon_options_custom() {
        let options = DaemonOptions {
            foreground: true,
            rescan: true,
            web: true,
            log_level: None,
            verbose: false,
            usn_poll_interval_ms: 500,
            watcher_debounce_ms: 200,
        };

        assert!(options.foreground);
        assert!(options.rescan);
        assert!(options.web);
        assert_eq!(options.usn_poll_interval_ms, 500);
        assert_eq!(options.watcher_debounce_ms, 200);
    }

    #[test]
    fn test_daemon_new() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        assert_eq!(daemon.state(), DaemonState::Stopped);
        assert!(!daemon.is_running());
        assert!(daemon.database.is_none());
        assert!(daemon.volume_monitors.is_empty());
        assert!(daemon.file_watcher.is_none());
    }

    #[test]
    fn test_daemon_new_with_rescan_option() {
        let config = Config::default();
        let options = DaemonOptions {
            rescan: true,
            ..Default::default()
        };
        let daemon = Daemon::new(config, options);

        assert!(daemon.options.rescan);
        assert_eq!(daemon.state(), DaemonState::Stopped);
    }

    #[test]
    fn test_daemon_options_watcher_debounce_range() {
        // Test that custom debounce intervals work
        let options = DaemonOptions {
            watcher_debounce_ms: 1,
            ..Default::default()
        };
        assert_eq!(options.watcher_debounce_ms, 1);

        let options = DaemonOptions {
            watcher_debounce_ms: 10000,
            ..Default::default()
        };
        assert_eq!(options.watcher_debounce_ms, 10000);
    }

    #[test]
    fn test_daemon_options_usn_poll_interval_range() {
        // Test that custom poll intervals work
        let options = DaemonOptions {
            usn_poll_interval_ms: 100,
            ..Default::default()
        };
        assert_eq!(options.usn_poll_interval_ms, 100);

        let options = DaemonOptions {
            usn_poll_interval_ms: 5000,
            ..Default::default()
        };
        assert_eq!(options.usn_poll_interval_ms, 5000);
    }

    #[test]
    fn test_daemon_shutdown_handle() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        let shutdown = daemon.shutdown_handle();
        assert!(!shutdown.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn test_daemon_shutdown_handle_set() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        let shutdown = daemon.shutdown_handle();

        // Initially not set
        assert!(!shutdown.load(std::sync::atomic::Ordering::Relaxed));

        // Set shutdown
        shutdown.store(true, std::sync::atomic::Ordering::Relaxed);

        // Verify it's set
        assert!(shutdown.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn test_daemon_initial_state() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        // Verify initial state is Stopped
        assert_eq!(daemon.state(), DaemonState::Stopped);
        assert!(!daemon.is_running());

        // Verify no monitors are set up
        assert!(daemon.volume_monitors.is_empty());
        assert!(daemon.file_watcher.is_none());
        assert!(daemon.watcher_receiver.is_none());

        // Verify path cache is empty
        assert!(daemon.path_cache.is_empty());
    }

    #[test]
    fn test_daemon_is_paused_initially_false() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        assert!(!daemon.is_paused);
    }

    #[test]
    fn test_daemon_options_debug() {
        let options = DaemonOptions::default();
        let debug_str = format!("{options:?}");
        assert!(debug_str.contains("DaemonOptions"));
        assert!(debug_str.contains("rescan"));
    }

    #[test]
    fn test_volume_monitor_struct() {
        // VolumeMonitor is private, but we can test it exists via its usage in Daemon
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        // Volume monitors should be empty initially
        assert!(daemon.volume_monitors.is_empty());
    }

    #[test]
    fn test_daemon_state_not_running_when_stopped() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        assert_eq!(daemon.state(), DaemonState::Stopped);
        assert!(!daemon.is_running());
    }

    #[test]
    fn test_daemon_ipc_state_initialized() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        // IPC state should be initialized
        assert_eq!(daemon.ipc_state.state.load(), filefind_common::DaemonStateInfo::Stopped);
        assert!(!daemon.ipc_state.is_paused.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn test_get_configured_drives_empty() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        let drives = daemon.get_configured_drives();
        assert_eq!(drives, detect_ntfs_volumes());
    }

    #[test]
    fn test_get_configured_drives_single_drive() {
        let mut config = Config::default();
        config.daemon.paths = vec!["C:\\Users".to_string()];
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        let drives = daemon.get_configured_drives();
        assert_eq!(drives, vec!['C']);
    }

    #[test]
    fn test_get_configured_drives_multiple_drives() {
        let mut config = Config::default();
        config.daemon.paths = vec![
            "C:\\Users".to_string(),
            "D:\\Projects".to_string(),
            "E:\\Data".to_string(),
        ];
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        let drives = daemon.get_configured_drives();
        assert_eq!(drives, vec!['C', 'D', 'E']);
    }

    #[test]
    fn test_get_configured_drives_deduplicates() {
        let mut config = Config::default();
        config.daemon.paths = vec![
            "C:\\Users".to_string(),
            "C:\\Projects".to_string(),
            "D:\\Data".to_string(),
            "C:\\Documents".to_string(),
        ];
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        let drives = daemon.get_configured_drives();
        assert_eq!(drives, vec!['C', 'D']);
    }

    #[test]
    fn test_get_configured_drives_lowercase_normalized() {
        let mut config = Config::default();
        config.daemon.paths = vec!["c:\\Users".to_string(), "d:\\Projects".to_string()];
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        let drives = daemon.get_configured_drives();
        assert_eq!(drives, vec!['C', 'D']);
    }

    #[test]
    fn test_get_configured_drives_ignores_unc_paths() {
        let mut config = Config::default();
        config.daemon.paths = vec![
            "C:\\Users".to_string(),
            "\\\\server\\share".to_string(),
            "\\\\192.168.1.1\\data".to_string(),
        ];
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        let drives = daemon.get_configured_drives();
        assert_eq!(drives, vec!['C']);
    }

    #[test]
    fn test_get_configured_drives_drive_letter_only() {
        let mut config = Config::default();
        config.daemon.paths = vec!["C:".to_string(), "D:\\".to_string()];
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        let drives = daemon.get_configured_drives();
        assert_eq!(drives, vec!['C', 'D']);
    }

    // --- stop() tests ---

    #[test]
    fn test_stop_already_stopped_daemon() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        // Daemon starts in Stopped state
        assert_eq!(daemon.state(), DaemonState::Stopped);

        // Stopping an already stopped daemon should be a no-op
        daemon.stop();
        assert_eq!(daemon.state(), DaemonState::Stopped);
    }

    #[test]
    fn test_stop_sets_shutdown_signal() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        // Manually set state to Running to test stop behavior
        daemon.state = DaemonState::Running;
        daemon.ipc_state.state.store(DaemonStateInfo::Running);

        let shutdown = daemon.shutdown_handle();
        assert!(!shutdown.load(std::sync::atomic::Ordering::Relaxed));

        daemon.stop();

        assert!(shutdown.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(daemon.state(), DaemonState::Stopped);
        assert_eq!(daemon.ipc_state.state.load(), DaemonStateInfo::Stopped);
    }

    #[test]
    fn test_stop_clears_volume_monitors() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        // Add a fake volume monitor without a USN monitor
        daemon.volume_monitors.insert(
            'C',
            VolumeMonitor {
                usn_monitor: None,
                volume_id: 1,
                last_usn: 100,
            },
        );
        daemon.state = DaemonState::Running;

        assert!(!daemon.volume_monitors.is_empty());
        daemon.stop();
        assert!(daemon.volume_monitors.is_empty());
        assert_eq!(daemon.state(), DaemonState::Stopped);
    }

    #[test]
    fn test_stop_transitions_through_stopping_state() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);
        daemon.state = DaemonState::Running;

        daemon.stop();

        // After stop completes, state should be Stopped (it transitioned through Stopping)
        assert_eq!(daemon.state(), DaemonState::Stopped);
        assert_eq!(daemon.ipc_state.state.load(), DaemonStateInfo::Stopped);
    }

    // --- should_perform_initial_scan() tests ---

    #[test]
    fn test_should_perform_initial_scan_no_database() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        // No database set => should scan
        let result = daemon.should_perform_initial_scan().expect("should not error");
        assert!(result);
    }

    #[test]
    fn test_should_perform_initial_scan_empty_database() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");
        daemon.database = Some(Arc::new(database));

        // Empty database => should scan
        let result = daemon.should_perform_initial_scan().expect("should not error");
        assert!(result);
    }

    #[test]
    fn test_should_perform_initial_scan_populated_database() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");

        // Add a volume and a file
        let volume = IndexedVolume {
            id: None,
            serial_number: "SERIAL-001".to_string(),
            label: None,
            mount_point: "C:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        let entry = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "test.txt".to_string(),
            full_path: "C:\\test.txt".to_string(),
            size: 10,
            is_directory: false,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database.insert_file(&entry).expect("Failed to insert file");

        daemon.database = Some(Arc::new(database));

        // Database has data => should NOT scan
        let result = daemon.should_perform_initial_scan().expect("should not error");
        assert!(!result);
    }

    #[test]
    fn test_should_perform_initial_scan_only_directories() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");

        let volume = IndexedVolume {
            id: None,
            serial_number: "SERIAL-002".to_string(),
            label: None,
            mount_point: "D:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        let dir_entry = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "docs".to_string(),
            full_path: "D:\\docs".to_string(),
            size: 0,
            is_directory: true,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database.insert_file(&dir_entry).expect("Failed to insert directory");

        daemon.database = Some(Arc::new(database));

        // Has directories but no files => should NOT scan (total_files=0 but total_directories=1)
        let result = daemon.should_perform_initial_scan().expect("should not error");
        assert!(!result);
    }

    // --- get_non_ntfs_paths() tests ---

    #[test]
    fn test_startup_watches_only_paths_without_a_journal() {
        let mut config = Config::default();
        config.daemon.paths = [
            "B:",
            "G:\\Convert",
            "G:\\Data",
            "M:",
            "X:",
            "Z:\\DATA",
            "\\\\192.168.1.106\\Home",
        ]
        .map(String::from)
        .to_vec();
        let daemon = Daemon::new(config, DaemonOptions::default());
        let detected_ntfs = ['B', 'C', 'G', 'M', 'N', 'P', 'S'];

        assert_eq!(
            daemon.startup_watched_paths(&detected_ntfs),
            [
                PathBuf::from("X:"),
                PathBuf::from("Z:\\DATA"),
                PathBuf::from("\\\\192.168.1.106\\Home")
            ]
        );
    }

    #[test]
    fn test_get_non_ntfs_paths_empty_config() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        let paths = daemon.get_non_ntfs_paths();
        let expected: Vec<PathBuf> = detect_ntfs_volumes()
            .into_iter()
            .map(|drive| PathBuf::from(format!("{drive}:")))
            .collect();
        assert_eq!(paths, expected);
    }

    #[test]
    fn test_get_non_ntfs_paths_with_monitored_ntfs_drive() {
        let mut config = Config::default();
        config.daemon.paths = vec!["C:\\Users".to_string()];
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        // Simulate that C: is being monitored via USN
        daemon.volume_monitors.insert(
            'C',
            VolumeMonitor {
                usn_monitor: None,
                volume_id: 1,
                last_usn: 0,
            },
        );

        let paths = daemon.get_non_ntfs_paths();
        assert_eq!(paths, [] as [std::path::PathBuf; 0]);
    }

    #[test]
    fn test_get_non_ntfs_paths_unc_paths() {
        let mut config = Config::default();
        config.daemon.paths = vec!["\\\\server\\share".to_string(), "\\\\192.168.1.1\\data".to_string()];
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        let paths = daemon.get_non_ntfs_paths();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], PathBuf::from("\\\\server\\share"));
        assert_eq!(paths[1], PathBuf::from("\\\\192.168.1.1\\data"));
    }

    #[test]
    fn test_get_non_ntfs_paths_mixed() {
        let mut config = Config::default();
        config.daemon.paths = vec![
            "C:\\Users".to_string(),
            "\\\\server\\share".to_string(),
            "D:\\Data".to_string(),
        ];
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        // Only C: is monitored
        daemon.volume_monitors.insert(
            'C',
            VolumeMonitor {
                usn_monitor: None,
                volume_id: 1,
                last_usn: 0,
            },
        );

        let paths = daemon.get_non_ntfs_paths();
        // D:\Data and \\server\share should be returned (C: is monitored)
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&PathBuf::from("\\\\server\\share")));
        assert!(paths.contains(&PathBuf::from("D:\\Data")));
    }

    #[test]
    fn test_get_non_ntfs_paths_all_monitored() {
        let mut config = Config::default();
        config.daemon.paths = vec!["C:\\Users".to_string(), "D:\\Data".to_string()];
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        daemon.volume_monitors.insert(
            'C',
            VolumeMonitor {
                usn_monitor: None,
                volume_id: 1,
                last_usn: 0,
            },
        );
        daemon.volume_monitors.insert(
            'D',
            VolumeMonitor {
                usn_monitor: None,
                volume_id: 1,
                last_usn: 0,
            },
        );

        let paths = daemon.get_non_ntfs_paths();
        assert_eq!(paths, [] as [std::path::PathBuf; 0]);
    }

    // --- usn_change_to_event() tests ---

    /// Apply one directory journal record of drive C in a transaction of its own.
    fn apply_directory_change(daemon: &mut Daemon, change: &UsnChange, path: &str) {
        let mut writes = daemon.begin_changes();
        assert!(daemon.update_directory_index(&mut writes, 'C', change, path));
        assert!(writes.finish());
    }

    /// Helper to create a `UsnChange` with the specified reason flags.
    fn make_usn_change(reason: u32) -> UsnChange {
        UsnChange {
            usn: 1000,
            file_reference: 42,
            parent_reference: 5,
            name: "test.txt".to_string(),
            reason,
            attributes: 0x20,
            is_directory: false,
        }
    }

    #[test]
    fn test_usn_change_to_event_create() {
        let change = make_usn_change(0x0000_0100); // USN_REASON_FILE_CREATE
        let event = Daemon::usn_change_to_event(&change, "C:\\test.txt");
        assert!(event.is_some());
        match event.expect("expected event") {
            FileChangeEvent::Created(path) => assert_eq!(path, PathBuf::from("C:\\test.txt")),
            other => panic!("Expected Created event, got {other:?}"),
        }
    }

    #[test]
    fn test_usn_change_to_event_delete() {
        let change = make_usn_change(0x0000_0200); // USN_REASON_FILE_DELETE
        let event = Daemon::usn_change_to_event(&change, "C:\\deleted.txt");
        assert!(event.is_some());
        match event.expect("expected event") {
            FileChangeEvent::Deleted(path) => assert_eq!(path, PathBuf::from("C:\\deleted.txt")),
            other => panic!("Expected Deleted event, got {other:?}"),
        }
    }

    #[test]
    fn test_usn_change_to_event_rename_new() {
        let change = make_usn_change(0x0000_2000); // USN_REASON_RENAME_NEW_NAME
        let event = Daemon::usn_change_to_event(&change, "C:\\renamed.txt");
        assert!(event.is_some());
        match event.expect("expected event") {
            FileChangeEvent::Created(path) => assert_eq!(path, PathBuf::from("C:\\renamed.txt")),
            other => panic!("Expected Created event (from rename), got {other:?}"),
        }
    }

    #[test]
    fn test_usn_change_to_event_modify_overwrite() {
        let change = make_usn_change(0x0000_0001); // USN_REASON_DATA_OVERWRITE
        let event = Daemon::usn_change_to_event(&change, "C:\\modified.txt");
        assert!(event.is_some());
        match event.expect("expected event") {
            FileChangeEvent::Modified(path) => assert_eq!(path, PathBuf::from("C:\\modified.txt")),
            other => panic!("Expected Modified event, got {other:?}"),
        }
    }

    #[test]
    fn test_usn_change_to_event_modify_extend() {
        let change = make_usn_change(0x0000_0002); // USN_REASON_DATA_EXTEND
        let event = Daemon::usn_change_to_event(&change, "C:\\extended.txt");
        assert!(event.is_some());
        match event.expect("expected event") {
            FileChangeEvent::Modified(path) => assert_eq!(path, PathBuf::from("C:\\extended.txt")),
            other => panic!("Expected Modified event, got {other:?}"),
        }
    }

    #[test]
    fn test_usn_change_to_event_modify_truncation() {
        let change = make_usn_change(0x0000_0004); // USN_REASON_DATA_TRUNCATION
        let event = Daemon::usn_change_to_event(&change, "C:\\truncated.txt");
        assert!(event.is_some());
        match event.expect("expected event") {
            FileChangeEvent::Modified(path) => assert_eq!(path, PathBuf::from("C:\\truncated.txt")),
            other => panic!("Expected Modified event, got {other:?}"),
        }
    }

    #[test]
    fn test_usn_change_to_event_unrecognized_reason() {
        // Security change only - not create, delete, rename, or modify
        let change = make_usn_change(0x0000_0800); // USN_REASON_SECURITY_CHANGE
        let event = Daemon::usn_change_to_event(&change, "C:\\secure.txt");
        assert!(event.is_none());
    }

    #[test]
    fn test_usn_change_to_event_priority_create_over_modify() {
        // Both create and modify flags set - create should win (checked first)
        let change = make_usn_change(0x0000_0100 | 0x0000_0001); // FILE_CREATE | DATA_OVERWRITE
        let event = Daemon::usn_change_to_event(&change, "C:\\both.txt");
        assert!(event.is_some());
        match event.expect("expected event") {
            FileChangeEvent::Created(path) => assert_eq!(path, PathBuf::from("C:\\both.txt")),
            other => panic!("Expected Created event (create takes priority), got {other:?}"),
        }
    }

    #[test]
    fn test_usn_change_to_event_delete_over_rename() {
        // Both delete and rename flags - delete should win (checked first)
        let change = make_usn_change(0x0000_0200 | 0x0000_2000); // FILE_DELETE | RENAME_NEW_NAME
        let event = Daemon::usn_change_to_event(&change, "C:\\gone.txt");
        assert!(event.is_some());
        match event.expect("expected event") {
            FileChangeEvent::Deleted(path) => assert_eq!(path, PathBuf::from("C:\\gone.txt")),
            other => panic!("Expected Deleted event (delete checked before rename), got {other:?}"),
        }
    }

    // --- resolve_usn_path_inner() tests ---

    #[test]
    fn test_resolve_usn_path_inner_cache_hit() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        daemon.path_cache.insert(
            DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 100,
            },
            "C:\\Users\\Documents".to_string(),
        );

        let result = daemon.resolve_usn_path('C', 100, "report.pdf");
        assert_eq!(result, Some("C:\\Users\\Documents\\report.pdf".to_string()));
    }

    #[test]
    fn test_resolve_usn_path_inner_reference_shared_by_drives() {
        let mut daemon = Daemon::new(Config::default(), DaemonOptions::default());
        daemon.path_cache.insert(
            DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 100,
            },
            "C:\\Data".to_string(),
        );
        daemon.path_cache.insert(
            DirectoryCacheKey {
                drive_letter: 'D',
                mft_reference: 100,
            },
            "D:\\Backup".to_string(),
        );

        assert_eq!(
            daemon.resolve_usn_path('C', 100, "file.txt").as_deref(),
            Some("C:\\Data\\file.txt")
        );
        assert_eq!(
            daemon.resolve_usn_path('D', 100, "file.txt").as_deref(),
            Some("D:\\Backup\\file.txt")
        );
    }

    #[test]
    fn test_resolve_usn_path_inner_uncached_parent_in_database() {
        let mut daemon = Daemon::new(Config::default(), DaemonOptions::default());
        let database = Database::open_in_memory().expect("open database");
        let volume = IndexedVolume {
            id: None,
            serial_number: "PARENT".into(),
            label: None,
            mount_point: "C:".into(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("insert volume");
        let mut directory = FileEntry::new(volume_id, "parent".into(), "C:\\parent".into(), true);
        directory.mft_reference = Some(123);
        database.insert_file(&directory).expect("insert parent");
        daemon.database = Some(Arc::new(database));

        assert_eq!(
            daemon.resolve_usn_path('C', 123, "new.txt").as_deref(),
            Some("C:\\parent\\new.txt")
        );
        assert!(daemon.resolve_usn_path('D', 123, "new.txt").is_none());
    }

    #[test]
    fn test_usn_directory_create_rename_and_delete_subtree() {
        let mut daemon = Daemon::new(Config::default(), DaemonOptions::default());
        let database = Database::open_in_memory().expect("open database");
        let volume = IndexedVolume {
            id: None,
            serial_number: "USN-DIRECTORY".into(),
            label: None,
            mount_point: "C:".into(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("insert volume");
        for (name, path) in [
            ("old", "C:\\old"),
            ("child", "C:\\old\\child"),
            ("file.txt", "C:\\old\\child\\file.txt"),
            ("other.txt", "C:\\old_extra\\other.txt"),
        ] {
            database
                .insert_file(&FileEntry::new(
                    volume_id,
                    name.into(),
                    path.into(),
                    name != "file.txt" && name != "other.txt",
                ))
                .expect("insert entry");
        }
        daemon.database = Some(Arc::new(database));

        let mut directory = make_usn_change(0x0000_0100);
        directory.is_directory = true;
        directory.file_reference = 100;
        apply_directory_change(&mut daemon, &directory, "C:\\old");
        directory.file_reference = 200;
        apply_directory_change(&mut daemon, &directory, "C:\\old\\child");
        assert_eq!(
            daemon.resolve_usn_path('C', 200, "file.txt").as_deref(),
            Some("C:\\old\\child\\file.txt")
        );

        directory.file_reference = 100;
        directory.reason = 0x0000_2000;
        directory.name = "new".into();
        apply_directory_change(&mut daemon, &directory, "C:\\new");
        assert_eq!(
            daemon.resolve_usn_path('C', 200, "file.txt").as_deref(),
            Some("C:\\new\\child\\file.txt")
        );
        let database = daemon.database.as_ref().expect("database");
        assert_eq!(
            database
                .search_by_path("C:\\new\\child\\file.txt", 10)
                .expect("search")
                .len(),
            1
        );

        directory.reason = 0x0000_0200;
        apply_directory_change(&mut daemon, &directory, "C:\\new");
        assert!(
            daemon
                .path_cache
                .get(&DirectoryCacheKey {
                    drive_letter: 'C',
                    mft_reference: 200,
                })
                .is_none()
        );
        let database = daemon.database.as_ref().expect("database");
        assert_eq!(
            database.search_by_path("C:\\new\\child\\file.txt", 10).expect("search"),
            [] as [filefind_common::FileEntry; 0]
        );
        assert_eq!(
            database
                .search_by_path("C:\\old_extra\\other.txt", 10)
                .expect("search")
                .len(),
            1
        );
    }

    #[test]
    fn test_resolve_usn_path_inner_root_parent() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        // Parent reference 5 is the MFT root directory
        let result = daemon.resolve_usn_path('C', 5, "boot.ini");
        assert_eq!(result, Some("C:\\boot.ini".to_string()));
    }

    #[test]
    fn test_resolve_usn_path_inner_root_parent_other_drive() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        let result = daemon.resolve_usn_path('D', 5, "data.db");
        assert_eq!(result, Some("D:\\data.db".to_string()));
    }

    #[test]
    fn test_resolve_usn_path_inner_cache_miss() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        // Unknown parent reference, not root
        let result = daemon.resolve_usn_path('C', 999, "unknown.txt");
        assert!(result.is_none());
    }

    #[test]
    fn test_resolve_usn_path_inner_multiple_cache_entries() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        daemon.path_cache.insert(
            DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 10,
            },
            "C:\\Users".to_string(),
        );
        daemon.path_cache.insert(
            DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 20,
            },
            "C:\\Users\\Documents".to_string(),
        );
        daemon.path_cache.insert(
            DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 30,
            },
            "C:\\Program Files".to_string(),
        );

        assert_eq!(
            daemon.resolve_usn_path('C', 10, "file1.txt"),
            Some("C:\\Users\\file1.txt".to_string())
        );
        assert_eq!(
            daemon.resolve_usn_path('C', 20, "file2.doc"),
            Some("C:\\Users\\Documents\\file2.doc".to_string())
        );
        assert_eq!(
            daemon.resolve_usn_path('C', 30, "app.exe"),
            Some("C:\\Program Files\\app.exe".to_string())
        );
    }

    // --- handle_change_event() tests ---

    #[test]
    fn test_handle_change_event_no_database() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        // Should not panic when database is None
        daemon.handle_change_event(FileChangeEvent::Created(PathBuf::from("C:\\test.txt")));
        daemon.handle_change_event(FileChangeEvent::Modified(PathBuf::from("C:\\test.txt")));
        daemon.handle_change_event(FileChangeEvent::Deleted(PathBuf::from("C:\\test.txt")));
        daemon.handle_change_event(FileChangeEvent::Renamed {
            from: PathBuf::from("C:\\old.txt"),
            to: PathBuf::from("C:\\new.txt"),
        });
    }

    #[test]
    fn test_handle_change_event_modified_with_database() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");
        daemon.database = Some(Arc::new(database));

        // Modified events are just logged, no database update
        daemon.handle_change_event(FileChangeEvent::Modified(PathBuf::from("C:\\test.txt")));
        // Should not panic or error
    }

    #[test]
    fn test_handle_change_event_delete_with_database() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");

        let volume = IndexedVolume {
            id: None,
            serial_number: "SN-DEL".to_string(),
            label: None,
            mount_point: "C:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        let entry = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "deleteme.txt".to_string(),
            full_path: "C:\\deleteme.txt".to_string(),
            size: 100,
            is_directory: false,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database.insert_file(&entry).expect("Failed to insert file");

        daemon.database = Some(Arc::new(database));

        // Delete the file
        daemon.handle_change_event(FileChangeEvent::Deleted(PathBuf::from("C:\\deleteme.txt")));

        // Verify the file was deleted from the database
        let db = daemon.database.as_ref().expect("database should exist");
        let results = db.search_by_name("deleteme.txt", 10).expect("search failed");
        assert!(results.is_empty(), "File should have been deleted from database");
    }

    #[test]
    fn test_handle_change_event_delete_nonexistent_file() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");
        daemon.database = Some(Arc::new(database));

        // Deleting a file that doesn't exist should not panic
        daemon.handle_change_event(FileChangeEvent::Deleted(PathBuf::from("C:\\nonexistent.txt")));
    }

    #[test]
    fn test_handle_change_event_create_existing_file() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");
        let volume = IndexedVolume {
            id: None,
            serial_number: "SN-CREATE".to_string(),
            label: None,
            mount_point: "C:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        database.upsert_volume(&volume).expect("Failed to upsert volume");
        daemon.database = Some(Arc::new(database));

        // Creating a file requires the file to exist on disk for metadata.
        // Use a temp file to test the Created event path.
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let temp_file = temp_dir.path().join("created.txt");
        std::fs::write(&temp_file, "hello").expect("Failed to write temp file");

        // The drive letter won't match our volume mount point, so volume_id lookup will fail
        // (no volume for the temp path's drive), but the code path is still exercised without panic.
        daemon.handle_change_event(FileChangeEvent::Created(temp_file));
    }

    #[test]
    #[cfg(windows)]
    fn test_usn_created_file_can_be_deleted_by_reference() {
        let temp_dir = TempDir::new().expect("create temp directory");
        let file_path = temp_dir.path().join("indexed.txt");
        std::fs::write(&file_path, "contents").expect("create test file");
        let mount_point = file_path.to_string_lossy().chars().take(2).collect::<String>();
        let mut daemon = Daemon::new(Config::default(), DaemonOptions::default());
        let database = Database::open_in_memory().expect("open database");
        let volume = IndexedVolume {
            id: None,
            serial_number: "SN-USN-CREATE".to_string(),
            label: None,
            mount_point,
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("insert volume");
        daemon.database = Some(Arc::new(database));

        daemon.apply_change_event(FileChangeEvent::Created(file_path.clone()), Some(9876));

        let database = daemon.database.as_ref().expect("database exists");
        assert_eq!(
            database
                .delete_files_by_mft_references(volume_id, &[9876])
                .expect("delete file"),
            1
        );
        assert_eq!(
            database
                .search_by_path(&file_path.to_string_lossy(), 10)
                .expect("search file"),
            [] as [filefind_common::FileEntry; 0]
        );
    }

    // --- get_volume_id_for_path() tests ---

    #[test]
    fn test_get_volume_id_for_path_no_database() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);

        let result = daemon.get_volume_id_for_path(Path::new("C:\\test.txt"));
        assert!(result.is_none());
    }

    #[test]
    fn test_get_volume_id_for_path_matching_volume() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");
        let volume = IndexedVolume {
            id: None,
            serial_number: "SN-VOL1".to_string(),
            label: None,
            mount_point: "C:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");
        daemon.database = Some(Arc::new(database));

        let result = daemon.get_volume_id_for_path(Path::new("C:\\Users\\file.txt"));
        assert_eq!(result, Some(volume_id));
    }

    #[test]
    fn test_get_volume_id_for_path_no_matching_volume() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");
        let volume = IndexedVolume {
            id: None,
            serial_number: "SN-VOL2".to_string(),
            label: None,
            mount_point: "C:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        database.upsert_volume(&volume).expect("Failed to upsert volume");
        daemon.database = Some(Arc::new(database));

        // D: drive is not indexed
        let result = daemon.get_volume_id_for_path(Path::new("D:\\test.txt"));
        assert!(result.is_none());
    }

    #[test]
    fn test_get_volume_id_for_path_case_insensitive() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");
        let volume = IndexedVolume {
            id: None,
            serial_number: "SN-CASE".to_string(),
            label: None,
            mount_point: "C:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");
        daemon.database = Some(Arc::new(database));

        // Lowercase c should match C:
        let result = daemon.get_volume_id_for_path(Path::new("c:\\test.txt"));
        assert_eq!(result, Some(volume_id));
    }

    #[test]
    fn test_get_volume_id_for_path_multiple_volumes() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");

        let vol_c = IndexedVolume {
            id: None,
            serial_number: "SN-C".to_string(),
            label: None,
            mount_point: "C:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let c_id = database.upsert_volume(&vol_c).expect("Failed to upsert C:");

        let vol_d = IndexedVolume {
            id: None,
            serial_number: "SN-D".to_string(),
            label: None,
            mount_point: "D:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let d_id = database.upsert_volume(&vol_d).expect("Failed to upsert D:");

        daemon.database = Some(Arc::new(database));

        assert_eq!(daemon.get_volume_id_for_path(Path::new("C:\\file.txt")), Some(c_id));
        assert_eq!(daemon.get_volume_id_for_path(Path::new("D:\\file.txt")), Some(d_id));
        assert!(daemon.get_volume_id_for_path(Path::new("E:\\file.txt")).is_none());
    }

    // --- build_path_cache() tests ---

    #[test]
    fn test_build_path_cache_no_database() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        // Should succeed with no database
        daemon
            .build_path_cache()
            .expect("build_path_cache should succeed without database");
        assert!(daemon.path_cache.is_empty());
    }

    #[test]
    fn test_build_path_cache_empty_database() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");
        daemon.database = Some(Arc::new(database));

        daemon.build_path_cache().expect("build_path_cache should succeed");
        assert!(daemon.path_cache.is_empty());
    }

    #[test]
    fn test_build_path_cache_with_directories() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");

        let volume = IndexedVolume {
            id: None,
            serial_number: "SN-CACHE".to_string(),
            label: None,
            mount_point: "C:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        // Insert directory with MFT reference
        let dir = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "Users".to_string(),
            full_path: "C:\\Users".to_string(),
            size: 0,
            is_directory: true,
            created_time: None,
            modified_time: None,
            mft_reference: Some(100),
        };
        database.insert_file(&dir).expect("Failed to insert directory");

        let dir2 = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "Documents".to_string(),
            full_path: "C:\\Users\\Documents".to_string(),
            size: 0,
            is_directory: true,
            created_time: None,
            modified_time: None,
            mft_reference: Some(200),
        };
        database.insert_file(&dir2).expect("Failed to insert directory");

        // Insert a file (should NOT be in the cache since it's not a directory)
        let file = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "readme.txt".to_string(),
            full_path: "C:\\readme.txt".to_string(),
            size: 50,
            is_directory: false,
            created_time: None,
            modified_time: None,
            mft_reference: Some(300),
        };
        database.insert_file(&file).expect("Failed to insert file");

        daemon.database = Some(Arc::new(database));

        daemon.build_path_cache().expect("build_path_cache should succeed");

        // Only directories with mft_reference should be in cache
        assert_eq!(daemon.path_cache.len(), 2);
        assert_eq!(
            daemon.path_cache.get(&DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 100,
            }),
            Some("C:\\Users")
        );
        assert_eq!(
            daemon.path_cache.get(&DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 200,
            }),
            Some("C:\\Users\\Documents")
        );
        assert!(
            daemon
                .path_cache
                .get(&DirectoryCacheKey {
                    drive_letter: 'C',
                    mft_reference: 300,
                })
                .is_none()
        );
    }

    #[test]
    fn test_build_path_cache_ignores_directories_without_mft_reference() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");

        let volume = IndexedVolume {
            id: None,
            serial_number: "SN-NOMFT".to_string(),
            label: None,
            mount_point: "C:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        let dir = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "NoMft".to_string(),
            full_path: "C:\\NoMft".to_string(),
            size: 0,
            is_directory: true,
            created_time: None,
            modified_time: None,
            mft_reference: None, // No MFT reference
        };
        database.insert_file(&dir).expect("Failed to insert directory");

        daemon.database = Some(Arc::new(database));

        daemon.build_path_cache().expect("build_path_cache should succeed");
        assert!(daemon.path_cache.is_empty());
    }

    // --- process_ipc_commands() tests ---

    #[tokio::test]
    async fn test_process_ipc_commands_no_receiver() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        // No IPC receiver set => should be a no-op
        daemon
            .process_ipc_commands()
            .await
            .expect("process_ipc_commands should succeed");
    }

    #[tokio::test]
    async fn test_process_ipc_commands_stop() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let (sender, receiver) = mpsc::channel(32);
        daemon.ipc_receiver = Some(receiver);

        sender.send(IpcToDaemon::Stop).await.expect("Failed to send");

        daemon
            .process_ipc_commands()
            .await
            .expect("process_ipc_commands should succeed");

        // Shutdown should have been signaled
        assert!(daemon.shutdown.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[tokio::test]
    async fn test_process_ipc_commands_pause_and_resume() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let (sender, receiver) = mpsc::channel(32);
        daemon.ipc_receiver = Some(receiver);

        // Send Pause
        sender.send(IpcToDaemon::Pause).await.expect("Failed to send");

        daemon
            .process_ipc_commands()
            .await
            .expect("process_ipc_commands should succeed");

        assert!(daemon.is_paused);
        assert!(daemon.ipc_state.is_paused.load(std::sync::atomic::Ordering::Relaxed));

        // Send Resume
        sender.send(IpcToDaemon::Resume).await.expect("Failed to send");

        daemon
            .process_ipc_commands()
            .await
            .expect("process_ipc_commands should succeed");

        assert!(!daemon.is_paused);
        assert!(!daemon.ipc_state.is_paused.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[tokio::test]
    async fn test_process_ipc_commands_prune_no_database() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let (sender, receiver) = mpsc::channel(32);
        daemon.ipc_receiver = Some(receiver);

        // Send Prune without a database - should not panic
        sender.send(IpcToDaemon::Prune).await.expect("Failed to send");

        daemon
            .process_ipc_commands()
            .await
            .expect("process_ipc_commands should succeed");
    }

    #[tokio::test]
    async fn test_process_ipc_commands_empty_channel() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let (_sender, receiver) = mpsc::channel::<IpcToDaemon>(32);
        daemon.ipc_receiver = Some(receiver);

        // No messages in channel => should be a no-op
        daemon
            .process_ipc_commands()
            .await
            .expect("process_ipc_commands should succeed");

        assert!(!daemon.shutdown.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!daemon.is_paused);
    }

    #[tokio::test]
    async fn test_process_ipc_commands_multiple_commands() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let (sender, receiver) = mpsc::channel(32);
        daemon.ipc_receiver = Some(receiver);

        // Queue multiple commands
        sender.send(IpcToDaemon::Pause).await.expect("Failed to send");
        sender.send(IpcToDaemon::Resume).await.expect("Failed to send");

        daemon
            .process_ipc_commands()
            .await
            .expect("process_ipc_commands should succeed");

        // After Pause then Resume, should not be paused
        assert!(!daemon.is_paused);
    }

    // --- Drop impl tests ---

    #[test]
    fn test_daemon_drop_sets_shutdown() {
        let shutdown;
        {
            let config = Config::default();
            let options = DaemonOptions::default();
            let daemon = Daemon::new(config, options);
            shutdown = daemon.shutdown_handle();
            assert!(!shutdown.load(std::sync::atomic::Ordering::Relaxed));
            // daemon is dropped here
        }
        assert!(shutdown.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn test_daemon_drop_already_shutdown() {
        let shutdown;
        {
            let config = Config::default();
            let options = DaemonOptions::default();
            let daemon = Daemon::new(config, options);
            shutdown = daemon.shutdown_handle();
            shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
            // daemon is dropped here - should not panic even if shutdown already set
        }
        assert!(shutdown.load(std::sync::atomic::Ordering::Relaxed));
    }

    // --- DaemonState / DaemonOptions edge cases ---

    #[test]
    fn test_daemon_options_clone() {
        let options = DaemonOptions {
            foreground: true,
            rescan: true,
            web: false,
            log_level: Some(LogLevel::Debug),
            verbose: true,
            usn_poll_interval_ms: 250,
            watcher_debounce_ms: 500,
        };
        let cloned = options.clone();
        assert_eq!(cloned.foreground, options.foreground);
        assert_eq!(cloned.rescan, options.rescan);
        assert_eq!(cloned.usn_poll_interval_ms, options.usn_poll_interval_ms);
        assert_eq!(cloned.watcher_debounce_ms, options.watcher_debounce_ms);
    }

    #[test]
    fn test_daemon_verbose_flag() {
        let mut config = Config::default();
        config.daemon.verbose = true;
        let options = DaemonOptions::default();
        let daemon = Daemon::new(config, options);
        assert!(daemon.verbose());

        let config2 = Config::default();
        let options2 = DaemonOptions::default();
        let daemon2 = Daemon::new(config2, options2);
        assert!(!daemon2.verbose());
    }

    #[test]
    fn test_daemon_is_running_various_states() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        assert!(!daemon.is_running());

        daemon.state = DaemonState::Starting;
        assert!(!daemon.is_running());

        daemon.state = DaemonState::Running;
        assert!(daemon.is_running());

        daemon.state = DaemonState::Stopping;
        assert!(!daemon.is_running());

        daemon.state = DaemonState::Stopped;
        assert!(!daemon.is_running());
    }

    // --- VolumeMonitor struct tests ---

    #[test]
    fn test_volume_monitor_without_usn() {
        let monitor = VolumeMonitor {
            usn_monitor: None,
            volume_id: 1,
            last_usn: 0,
        };
        assert!(monitor.usn_monitor.is_none());
        assert_eq!(monitor.last_usn, 0);
    }

    #[test]
    fn test_volume_monitor_last_usn_tracking() {
        let mut monitor = VolumeMonitor {
            usn_monitor: None,
            volume_id: 1,
            last_usn: 0,
        };
        monitor.last_usn = 12345;
        assert_eq!(monitor.last_usn, 12345);

        monitor.last_usn = 99999;
        assert_eq!(monitor.last_usn, 99999);
    }

    // --- handle_change_event rename path ---

    #[test]
    fn test_handle_change_event_rename_with_database() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");

        let volume = IndexedVolume {
            id: None,
            serial_number: "SN-REN".to_string(),
            label: None,
            mount_point: "C:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        let entry = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "old_name.txt".to_string(),
            full_path: "C:\\old_name.txt".to_string(),
            size: 200,
            is_directory: false,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database.insert_file(&entry).expect("Failed to insert file");

        daemon.database = Some(Arc::new(database));

        // Rename event - the old path should be deleted from the DB.
        // The new path won't be inserted because the file doesn't exist on disk,
        // but the old entry deletion is exercised.
        daemon.handle_change_event(FileChangeEvent::Renamed {
            from: PathBuf::from("C:\\old_name.txt"),
            to: PathBuf::from("C:\\new_name.txt"),
        });

        let db = daemon.database.as_ref().expect("database should exist");
        let results = db.search_by_name("old_name.txt", 10).expect("search failed");
        assert!(results.is_empty(), "Old file should have been deleted from database");
    }

    fn daemon_with_indexed_directory() -> Daemon {
        let mut daemon = Daemon::new(Config::default(), DaemonOptions::default());
        let database = Database::open_in_memory().expect("open database");
        let volume_id = database
            .upsert_volume(&IndexedVolume {
                id: None,
                serial_number: "SN-WATCHED".to_string(),
                label: None,
                mount_point: "C:".to_string(),
                volume_type: VolumeType::Network,
                is_online: true,
                last_scan_time: None,
                last_usn: None,
            })
            .expect("insert volume");
        for (full_path, is_directory) in [
            (r"C:\old_dir", true),
            (r"C:\old_dir\a.txt", false),
            (r"C:\old_dir\sub", true),
            (r"C:\old_dir\sub\b.txt", false),
            (r"C:\other\c.txt", false),
        ] {
            let name = full_path.rsplit('\\').next().expect("file name");
            database
                .insert_file(&FileEntry {
                    id: None,
                    volume_id,
                    parent_id: None,
                    name: name.to_string(),
                    full_path: full_path.to_string(),
                    is_directory,
                    size: 1,
                    created_time: None,
                    modified_time: None,
                    mft_reference: None,
                })
                .expect("insert entry");
        }
        daemon.database = Some(Arc::new(database));
        daemon
    }

    fn indexed_paths(daemon: &Daemon) -> Vec<String> {
        let database = daemon.database.as_ref().expect("database");
        let mut paths: Vec<String> = database
            .search_by_path("", 100)
            .expect("list entries")
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn test_watcher_directory_rename_moves_its_descendants() {
        let daemon = daemon_with_indexed_directory();

        assert!(daemon.apply_change_event(
            FileChangeEvent::Renamed {
                from: PathBuf::from(r"C:\old_dir"),
                to: PathBuf::from(r"C:\new_dir"),
            },
            None
        ));

        assert_eq!(
            indexed_paths(&daemon),
            vec![
                r"C:\new_dir",
                r"C:\new_dir\a.txt",
                r"C:\new_dir\sub",
                r"C:\new_dir\sub\b.txt",
                r"C:\other\c.txt",
            ]
        );
        let renamed = daemon
            .database
            .as_ref()
            .expect("database")
            .get_file_by_path(r"C:\new_dir")
            .expect("look up renamed directory")
            .expect("renamed directory is indexed");
        assert_eq!(renamed.name, "new_dir");
        assert!(renamed.is_directory);
    }

    #[test]
    fn test_watcher_directory_delete_removes_its_descendants() {
        let daemon = daemon_with_indexed_directory();

        assert!(daemon.apply_change_event(FileChangeEvent::Deleted(PathBuf::from(r"C:\old_dir")), None));

        assert_eq!(indexed_paths(&daemon), vec![r"C:\other\c.txt"]);
    }

    #[test]
    fn test_watcher_file_rename_moves_the_entry_when_the_file_exists() {
        let temp_dir = TempDir::new().expect("create temp directory");
        let old_path = temp_dir.path().join("old.txt");
        let new_path = temp_dir.path().join("new.txt");
        std::fs::write(&new_path, "renamed contents").expect("write renamed file");
        let old_path_string = old_path.to_string_lossy().to_string();
        let mount_point = if cfg!(windows) {
            old_path_string.chars().take(2).collect::<String>()
        } else {
            "/".to_string()
        };
        let mut daemon = Daemon::new(Config::default(), DaemonOptions::default());
        let database = Database::open_in_memory().expect("open database");
        let volume_id = database
            .upsert_volume(&IndexedVolume {
                id: None,
                serial_number: "SN-FILE-RENAME".to_string(),
                label: None,
                mount_point,
                volume_type: VolumeType::Network,
                is_online: true,
                last_scan_time: None,
                last_usn: None,
            })
            .expect("insert volume");
        database
            .insert_file(&FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "old.txt".to_string(),
                full_path: old_path_string.clone(),
                is_directory: false,
                size: 3,
                created_time: None,
                modified_time: None,
                mft_reference: None,
            })
            .expect("insert entry");
        daemon.database = Some(Arc::new(database));
        daemon.build_path_cache().expect("build path cache");

        assert!(daemon.apply_change_event(
            FileChangeEvent::Renamed {
                from: old_path,
                to: new_path.clone(),
            },
            None
        ));

        let database = daemon.database.as_ref().expect("database");
        assert!(
            database
                .get_file_by_path(&old_path_string)
                .expect("look up old")
                .is_none()
        );
        let renamed = database
            .get_file_by_path(&new_path.to_string_lossy())
            .expect("look up new")
            .expect("renamed file is indexed");
        assert_eq!(renamed.name, "new.txt");
        assert_eq!(renamed.size, "renamed contents".len() as u64);
    }

    // --- Integration-style: build_path_cache then resolve ---

    #[test]
    fn test_build_path_cache_then_resolve() {
        let config = Config::default();
        let options = DaemonOptions::default();
        let mut daemon = Daemon::new(config, options);

        let database = Database::open_in_memory().expect("Failed to create in-memory database");

        let volume = IndexedVolume {
            id: None,
            serial_number: "SN-INT".to_string(),
            label: None,
            mount_point: "C:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        // Insert directories with MFT references
        let entries = vec![
            FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "Windows".to_string(),
                full_path: "C:\\Windows".to_string(),
                size: 0,
                is_directory: true,
                created_time: None,
                modified_time: None,
                mft_reference: Some(50),
            },
            FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "System32".to_string(),
                full_path: "C:\\Windows\\System32".to_string(),
                size: 0,
                is_directory: true,
                created_time: None,
                modified_time: None,
                mft_reference: Some(60),
            },
        ];
        for entry in &entries {
            database.insert_file(entry).expect("Failed to insert directory");
        }

        daemon.database = Some(Arc::new(database));
        daemon.build_path_cache().expect("build_path_cache should succeed");

        // Now resolve paths using the cache
        assert_eq!(
            daemon.resolve_usn_path('C', 50, "notepad.exe"),
            Some("C:\\Windows\\notepad.exe".to_string())
        );
        assert_eq!(
            daemon.resolve_usn_path('C', 60, "cmd.exe"),
            Some("C:\\Windows\\System32\\cmd.exe".to_string())
        );
        // Unknown parent should return None
        assert!(daemon.resolve_usn_path('C', 999, "missing.dll").is_none());
        // Root parent should still work
        assert_eq!(
            daemon.resolve_usn_path('C', 5, "pagefile.sys"),
            Some("C:\\pagefile.sys".to_string())
        );
    }
}

#[cfg(test)]
mod test_multi_root_ownership {
    use filefind_common::types::{IndexedVolume, VolumeType};

    use super::*;

    #[test]
    fn multiple_unix_roots_and_unc_shares_keep_distinct_volume_ids() {
        let mut daemon = Daemon::new(Config::default(), DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        let unix_a = database
            .upsert_volume(&IndexedVolume::new(
                "UNIX-A".into(),
                "/data/a".into(),
                VolumeType::Local,
            ))
            .unwrap();
        let unix_b = database
            .upsert_volume(&IndexedVolume::new(
                "UNIX-B".into(),
                "/data/b".into(),
                VolumeType::Local,
            ))
            .unwrap();
        let unc_a = database
            .upsert_volume(&IndexedVolume::new(
                "UNC-A".into(),
                r"\\nas\media".into(),
                VolumeType::Network,
            ))
            .unwrap();
        let unc_b = database
            .upsert_volume(&IndexedVolume::new(
                "UNC-B".into(),
                r"\\nas\backup".into(),
                VolumeType::Network,
            ))
            .unwrap();

        daemon.database = Some(Arc::new(database));
        daemon.build_path_cache().unwrap();

        assert_eq!(
            daemon.get_volume_id_for_path(Path::new("/data/a/file.txt")),
            Some(unix_a)
        );
        assert_eq!(
            daemon.get_volume_id_for_path(Path::new("/data/b/file.txt")),
            Some(unix_b)
        );
        assert_eq!(daemon.get_volume_id_for_path(Path::new("/data/a-extra/file.txt")), None);
        assert_eq!(
            daemon.get_volume_id_for_path(Path::new(r"\\nas\media\film.mkv")),
            Some(unc_a)
        );
        assert_eq!(
            daemon.get_volume_id_for_path(Path::new(r"\\nas\backup\dump.tar")),
            Some(unc_b)
        );
    }

    #[test]
    fn should_index_path_applies_exclude_patterns_and_hidden_rules() {
        let mut config = Config::default();
        config.daemon.paths = vec!["/data/work".into()];
        config.daemon.exclude = vec!["target".into()];
        config.daemon.exclude_patterns = vec!["*.tmp".into(), "~$*".into()];
        let daemon = Daemon::new(config, DaemonOptions::default());

        assert!(daemon.should_index_path("/data/work/src/main.rs"));
        assert!(!daemon.should_index_path("/data/work/draft.tmp"));
        assert!(!daemon.should_index_path("/data/work/~$sheet.xlsx"));
        assert!(!daemon.should_index_path("/data/work/.hidden"));
        assert!(!daemon.should_index_path("/data/work/target/debug"));
        assert!(!daemon.should_index_path("/data/work-extra/main.rs"));
    }
}

#[cfg(test)]
mod test_watcher_event_reconciliation {
    use std::fs;

    use filefind_common::types::{IndexedVolume, VolumeType};
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn modified_event_refreshes_size_and_deletes_vanished_file() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let file_path = root.join("notes.txt");
        fs::write(&file_path, "hi").unwrap();

        let mut config = Config::default();
        config.daemon.paths = vec![root.to_string_lossy().into_owned()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "MOD-VOL".into(),
                root.to_string_lossy().into_owned(),
                VolumeType::Local,
            ))
            .unwrap();
        database
            .insert_file(&FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "notes.txt".into(),
                full_path: file_path.to_string_lossy().into_owned(),
                is_directory: false,
                size: 2,
                created_time: None,
                modified_time: None,
                mft_reference: None,
            })
            .unwrap();
        daemon.database = Some(Arc::new(database));
        daemon.build_path_cache().unwrap();

        fs::write(&file_path, "much longer updated contents").unwrap();
        assert!(daemon.apply_change_event(FileChangeEvent::Modified(file_path.clone()), None));

        let updated = daemon
            .database
            .as_ref()
            .unwrap()
            .get_file_by_path(&file_path.to_string_lossy())
            .unwrap()
            .unwrap();
        assert_eq!(updated.size, 28);

        fs::remove_file(&file_path).unwrap();
        assert!(daemon.apply_change_event(FileChangeEvent::Modified(file_path.clone()), None));
        assert!(
            daemon
                .database
                .as_ref()
                .unwrap()
                .get_file_by_path(&file_path.to_string_lossy())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_delete_event_for_a_watched_root_keeps_its_entries_and_asks_for_a_scan() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("disconnected");
        let show = root.join("show");
        let episode = show.join("one.mkv");
        let mut config = Config::default();
        config.daemon.paths = vec![root.to_string_lossy().into_owned()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "SHARE".into(),
                root.to_string_lossy().into_owned(),
                VolumeType::Network,
            ))
            .unwrap();
        for (path, is_directory) in [(&root, true), (&show, true), (&episode, false)] {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            database
                .insert_file(&FileEntry::new(
                    volume_id,
                    name,
                    path.to_string_lossy().into_owned(),
                    is_directory,
                ))
                .unwrap();
        }
        let database = Arc::new(database);
        daemon.database = Some(Arc::clone(&database));
        daemon.file_watcher = Some(FileWatcher::new(vec![root.clone()], Vec::new(), 100, true));
        let is_indexed = |path: &Path| {
            let path = path.to_string_lossy();
            database.get_file_by_path(&path).unwrap().is_some()
        };

        for event in [
            FileChangeEvent::Deleted(root.clone()),
            FileChangeEvent::Modified(root.clone()),
        ] {
            assert!(daemon.apply_change_event(event, None));
            assert!([&root, &show, &episode].into_iter().all(|path| is_indexed(path)));
            assert!(daemon.file_watcher.as_ref().unwrap().take_rescan_request());
        }

        assert!(daemon.apply_change_event(FileChangeEvent::Deleted(show.clone()), None));
        assert!(is_indexed(&root));
        assert!(!is_indexed(&show) && !is_indexed(&episode));
        assert!(!daemon.file_watcher.as_ref().unwrap().take_rescan_request());
    }

    #[test]
    fn created_directory_event_indexes_nested_descendants_and_respects_exclusions() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        let incoming = root.join("incoming");
        fs::create_dir_all(incoming.join("sub")).unwrap();
        fs::write(incoming.join("a.txt"), "alpha").unwrap();
        fs::write(incoming.join("sub").join("b.txt"), "beta").unwrap();
        fs::write(incoming.join("ignored.tmp"), "skip").unwrap();
        fs::write(incoming.join(".hidden"), "skip").unwrap();

        let mut config = Config::default();
        config.daemon.paths = vec![root.to_string_lossy().into_owned()];
        config.daemon.exclude_patterns = vec!["*.tmp".into()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        database
            .upsert_volume(&IndexedVolume::new(
                "INCOMING-VOL".into(),
                root.to_string_lossy().into_owned(),
                VolumeType::Local,
            ))
            .unwrap();
        daemon.database = Some(Arc::new(database));
        daemon.build_path_cache().unwrap();

        assert!(daemon.apply_change_event(FileChangeEvent::Created(incoming.clone()), None));

        let db = daemon.database.as_ref().unwrap();
        assert!(db.get_file_by_path(&incoming.to_string_lossy()).unwrap().is_some());
        assert!(
            db.get_file_by_path(&incoming.join("a.txt").to_string_lossy())
                .unwrap()
                .is_some()
        );
        assert!(
            db.get_file_by_path(&incoming.join("sub").to_string_lossy())
                .unwrap()
                .is_some()
        );
        assert!(
            db.get_file_by_path(&incoming.join("sub").join("b.txt").to_string_lossy())
                .unwrap()
                .is_some()
        );
        assert!(
            db.get_file_by_path(&incoming.join("ignored.tmp").to_string_lossy())
                .unwrap()
                .is_none()
        );
        assert!(
            db.get_file_by_path(&incoming.join(".hidden").to_string_lossy())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn failed_watcher_event_requests_reconciliation_and_success_refreshes_ipc_counts() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let good_file = root.join("good.txt");
        fs::write(&good_file, "ok").unwrap();

        let mut config = Config::default();
        config.daemon.paths = vec![root.to_string_lossy().into_owned()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        database
            .upsert_volume(&IndexedVolume::new(
                "IPC-COUNT-VOL".into(),
                root.to_string_lossy().into_owned(),
                VolumeType::Local,
            ))
            .unwrap();
        daemon.database = Some(Arc::new(database));
        daemon.build_path_cache().unwrap();

        let (sender, receiver) = mpsc::channel(8);
        sender.try_send(FileChangeEvent::Created(good_file)).unwrap();
        daemon.watcher_receiver = Some(receiver);

        assert!(!daemon.process_watcher_events());
        assert_eq!(daemon.ipc_state.get_status().indexed_files, 1);

        // Sending a created event for an unindexed volume fails application and requests reconciliation.
        let mut orphan_daemon = Daemon::new(Config::default(), DaemonOptions::default());
        orphan_daemon.database = Some(Arc::new(Database::open_in_memory().unwrap()));
        let (orphan_tx, orphan_rx) = mpsc::channel(8);
        orphan_tx
            .try_send(FileChangeEvent::Created(PathBuf::from("/unindexed/file.txt")))
            .unwrap();
        orphan_daemon.watcher_receiver = Some(orphan_rx);
        assert!(orphan_daemon.process_watcher_events());
    }
}

#[cfg(test)]
mod test_usn_journal_replay {
    use filefind_common::types::{IndexedVolume, VolumeType};

    use super::*;
    use crate::test_fixtures::{USN_JOURNAL_NESTED_DELETE, USN_JOURNAL_POSIX_DELETE, fixture_buffers};

    /// Root directory the replaying daemon indexes.
    const INDEXED_ROOT: &str = "C:\\Work";

    /// Directory outside the indexed root that stands in for the parents of unrelated files.
    const OUTSIDE_ROOT: &str = "C:\\Temp";

    /// Directory that is renamed in place, emptied, and deleted in the nested fixture.
    const NESTED_DIRECTORY: u64 = 2_122_090;

    /// Parent of the nested directory.
    const NESTED_PARENT: u64 = 128_657;

    /// Parents of the new files that reuse the MFT references of the deleted nested entries.
    const REUSING_PARENTS: [u64; 4] = [127_179, 129_529, 130_098, 130_099];

    /// Directory that is deleted twice with POSIX semantics in the POSIX delete fixture.
    const POSIX_DIRECTORY: u64 = 3_047_337;

    /// The parents the POSIX deleted directory is first renamed from and then created again in.
    const POSIX_PARENTS: [u64; 2] = [2_120_637, 1_044_979];

    /// An index entry seeded before replaying a journal read.
    struct SeedEntry {
        reference: u64,
        path: String,
        is_directory: bool,
    }

    /// Parse the single captured journal read of a fixture.
    fn captured_changes(name: &str) -> (Vec<UsnChange>, i64) {
        let buffers = fixture_buffers(name);
        UsnMonitor::parse_usn_buffer(&buffers[0], buffers[0].len())
    }

    /// Build a daemon indexing [`INDEXED_ROOT`] on drive C with `indexed` in its database.
    ///
    /// Every indexed directory and every entry of `cached` is in the directory path cache.
    fn replay_daemon(indexed: &[SeedEntry], cached: &[SeedEntry]) -> Daemon {
        let mut config = Config::default();
        config.daemon.paths = vec![INDEXED_ROOT.into()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        let volume = IndexedVolume::new("USN-REPLAY".into(), "C:".into(), VolumeType::Ntfs);
        let volume_id = database.upsert_volume(&volume).unwrap();
        for seed in indexed {
            let name = seed.path.rsplit('\\').next().unwrap().to_string();
            let mut entry = FileEntry::new(volume_id, name, seed.path.clone(), seed.is_directory);
            entry.mft_reference = Some(seed.reference);
            database.insert_file(&entry).unwrap();
        }
        daemon.database = Some(Arc::new(database));
        for seed in indexed.iter().filter(|seed| seed.is_directory).chain(cached) {
            daemon.path_cache.insert(
                DirectoryCacheKey {
                    drive_letter: 'C',
                    mft_reference: seed.reference,
                },
                seed.path.clone(),
            );
        }
        daemon
    }

    /// Every indexed path on drive C, sorted.
    fn indexed_paths(daemon: &Daemon) -> Vec<String> {
        let mut paths: Vec<String> = daemon
            .database
            .as_ref()
            .unwrap()
            .search_by_path("C:\\", 100_000)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn nested_rename_and_delete_replays_without_a_rescan() {
        let (changes, next_usn) = captured_changes(USN_JOURNAL_NESTED_DELETE);
        let old_name = changes
            .iter()
            .find(|change| change.file_reference == NESTED_DIRECTORY && change.is_rename_old())
            .unwrap()
            .name
            .clone();
        let directory_path = format!("{INDEXED_ROOT}\\{old_name}");
        let children: Vec<&UsnChange> = changes
            .iter()
            .filter(|change| change.parent_reference == NESTED_DIRECTORY && change.is_delete())
            .collect();
        assert_eq!(children.len(), 36);
        let mut indexed = vec![SeedEntry {
            reference: NESTED_DIRECTORY,
            path: directory_path.clone(),
            is_directory: true,
        }];
        indexed.extend(children.iter().map(|child| SeedEntry {
            reference: child.file_reference,
            path: format!("{directory_path}\\{}", child.name),
            is_directory: child.is_directory,
        }));
        let mut cached = vec![SeedEntry {
            reference: NESTED_PARENT,
            path: INDEXED_ROOT.into(),
            is_directory: true,
        }];
        cached.extend(REUSING_PARENTS.iter().map(|&reference| SeedEntry {
            reference,
            path: format!("{OUTSIDE_ROOT}\\{reference}"),
            is_directory: true,
        }));
        let mut daemon = replay_daemon(&indexed, &cached);
        let references: Vec<u64> = indexed.iter().map(|seed| seed.reference).collect();
        let replayed: Vec<UsnChange> = changes
            .into_iter()
            .filter(|change| {
                change.parent_reference == NESTED_DIRECTORY
                    || change.file_reference == NESTED_DIRECTORY && change.parent_reference == NESTED_PARENT
                    || REUSING_PARENTS.contains(&change.parent_reference) && references.contains(&change.file_reference)
            })
            .collect();
        assert_eq!(replayed.len(), 262);
        let batch = DriveUsnBatch {
            drive_letter: 'C',
            changes: replayed,
            next_usn,
        };

        assert!(
            !daemon.apply_usn_batches(vec![batch], false),
            "replay requested a rescan"
        );
        assert_eq!(indexed_paths(&daemon), Vec::<String>::new());
        assert_eq!(
            daemon.database.as_ref().unwrap().get_volume_last_usn('C').unwrap(),
            Some(next_usn)
        );
    }

    #[test]
    fn posix_delete_through_the_deleted_directory_replays_without_a_rescan() {
        let (changes, next_usn) = captured_changes(USN_JOURNAL_POSIX_DELETE);
        let old_name = changes
            .iter()
            .find(|change| change.file_reference == POSIX_DIRECTORY && change.is_rename_old())
            .unwrap()
            .name
            .clone();
        let parents: Vec<SeedEntry> = POSIX_PARENTS
            .iter()
            .zip(["A", "B"])
            .map(|(&reference, name)| SeedEntry {
                reference,
                path: format!("{INDEXED_ROOT}\\{name}"),
                is_directory: true,
            })
            .collect();
        let mut indexed = parents;
        indexed.push(SeedEntry {
            reference: POSIX_DIRECTORY,
            path: format!("{INDEXED_ROOT}\\A\\{old_name}"),
            is_directory: true,
        });
        let mut daemon = replay_daemon(&indexed, &[]);
        let replayed: Vec<UsnChange> = changes
            .into_iter()
            .filter(|change| change.file_reference == POSIX_DIRECTORY || change.parent_reference == POSIX_DIRECTORY)
            .collect();
        assert_eq!(replayed.len(), 11);
        let batch = DriveUsnBatch {
            drive_letter: 'C',
            changes: replayed,
            next_usn,
        };

        assert!(
            !daemon.apply_usn_batches(vec![batch], false),
            "replay requested a rescan"
        );
        assert_eq!(indexed_paths(&daemon), ["C:\\Work\\A", "C:\\Work\\B"]);
    }

    /// Reference of a folder on drive C that no indexed root contains.
    const UNINDEXED_FOLDER: u64 = 900_001;

    /// Reference of an indexed folder below [`INDEXED_ROOT`].
    const INDEXED_FOLDER: u64 = 900_002;

    /// Reference of an indexed video below [`INDEXED_ROOT`].
    const INDEXED_VIDEO: u64 = 900_003;

    /// Build a journal record of drive C.
    fn change(reference: u64, parent: u64, name: &str, reason: u32, is_directory: bool) -> UsnChange {
        UsnChange {
            usn: 1,
            file_reference: reference,
            parent_reference: parent,
            name: name.into(),
            reason,
            attributes: if is_directory { 0x10 } else { 0x20 },
            is_directory,
        }
    }

    /// Replay `changes` on a daemon that indexes [`INDEXED_ROOT`] with an indexed folder and video in it.
    fn replay_outside_index(changes: Vec<UsnChange>) -> Daemon {
        let indexed = [
            SeedEntry {
                reference: INDEXED_FOLDER,
                path: format!("{INDEXED_ROOT}\\Photos"),
                is_directory: true,
            },
            SeedEntry {
                reference: 900_004,
                path: format!("{INDEXED_ROOT}\\Photos\\beach.jpg"),
                is_directory: false,
            },
            SeedEntry {
                reference: INDEXED_VIDEO,
                path: format!("{INDEXED_ROOT}\\movie.mkv"),
                is_directory: false,
            },
        ];
        let cached = [SeedEntry {
            reference: NESTED_PARENT,
            path: INDEXED_ROOT.into(),
            is_directory: true,
        }];
        let mut daemon = replay_daemon(&indexed, &cached);
        let batch = DriveUsnBatch {
            drive_letter: 'C',
            changes,
            next_usn: 2,
        };
        assert!(
            !daemon.apply_usn_batches(vec![batch], false),
            "a change outside the indexed root requested a rescan"
        );
        daemon
    }

    #[test]
    fn video_created_in_an_unindexed_folder_needs_no_rescan() {
        let daemon = replay_outside_index(vec![
            change(900_010, UNINDEXED_FOLDER, "clip.mp4", 0x0000_0100, false),
            change(900_010, UNINDEXED_FOLDER, "clip.mp4", 0x8000_0102, false),
        ]);
        assert_eq!(indexed_paths(&daemon).len(), 3);
    }

    #[test]
    fn indexed_folder_moved_to_an_unindexed_folder_leaves_the_index() {
        let daemon = replay_outside_index(vec![
            change(INDEXED_FOLDER, NESTED_PARENT, "Photos", 0x0000_1000, true),
            change(INDEXED_FOLDER, UNINDEXED_FOLDER, "Photos", 0x0000_2000, true),
            change(INDEXED_FOLDER, UNINDEXED_FOLDER, "Photos", 0x8000_2000, true),
        ]);
        assert_eq!(indexed_paths(&daemon), ["C:\\Work\\movie.mkv"]);
    }

    #[test]
    fn indexed_video_moved_to_an_unindexed_folder_leaves_the_index() {
        let daemon = replay_outside_index(vec![
            change(INDEXED_VIDEO, NESTED_PARENT, "movie.mkv", 0x0000_1000, false),
            change(INDEXED_VIDEO, UNINDEXED_FOLDER, "movie.mkv", 0x0000_2000, false),
            change(INDEXED_VIDEO, UNINDEXED_FOLDER, "movie.mkv", 0x8000_2000, false),
        ]);
        assert_eq!(
            indexed_paths(&daemon),
            ["C:\\Work\\Photos", "C:\\Work\\Photos\\beach.jpg"]
        );
    }
}

#[cfg(test)]
mod test_directory_rename_file_collision {
    use filefind_common::types::{IndexedVolume, VolumeType};
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn directory_rename_onto_existing_regular_file_does_not_rebase_subtree() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let root_str = root.to_string_lossy().into_owned();
        let old_dir = root.join("old_dir");
        let old_child = old_dir.join("child.txt");
        let regular_file = root.join("target.txt");
        std::fs::write(&regular_file, b"plain file").unwrap();

        let mut config = Config::default();
        config.daemon.paths = vec![root_str.clone()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                format!("path:{root_str}"),
                root_str,
                VolumeType::Local,
            ))
            .unwrap();
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "old_dir".into(),
                old_dir.to_string_lossy().into_owned(),
                true,
            ))
            .unwrap();
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "child.txt".into(),
                old_child.to_string_lossy().into_owned(),
                false,
            ))
            .unwrap();
        daemon.database = Some(Arc::new(database));
        daemon.build_path_cache().unwrap();

        assert!(daemon.apply_change_event(
            FileChangeEvent::Renamed {
                from: old_dir,
                to: regular_file.clone(),
            },
            None,
        ));

        let database = daemon.database.as_ref().unwrap();
        let target_str = regular_file.to_string_lossy().into_owned();
        let target_entry = database.get_file_by_path(&target_str).unwrap().unwrap();
        assert!(
            !target_entry.is_directory,
            "regular file target must not be indexed as a directory"
        );
        let child_under_file = regular_file.join("child.txt").to_string_lossy().into_owned();
        assert!(
            database.get_file_by_path(&child_under_file).unwrap().is_none(),
            "directory descendants must not be rebased under a regular file"
        );
    }
}

#[cfg(test)]
mod test_auto_detected_drive_monitoring {
    use super::*;

    #[test]
    fn empty_paths_selects_all_detected_ntfs_drives() {
        assert_eq!(configured_drives_for_paths(&[], &['D', 'c', 'C']), vec!['C', 'D']);
        assert_eq!(configured_drives_for_paths(&[], &[]), Vec::<char>::new());
    }

    #[test]
    fn explicit_paths_override_detected_ntfs_drives() {
        let paths = vec!["E:\\Media".to_string(), "\\\\nas\\share".to_string()];
        assert_eq!(configured_drives_for_paths(&paths, &['C', 'D']), vec!['E']);
    }

    #[test]
    fn empty_paths_falls_back_to_watcher_when_usn_monitor_fails() {
        let mut daemon = Daemon::new(Config::default(), DaemonOptions::default());
        let detected = ['C', 'D'];

        assert_eq!(daemon.startup_watched_paths(&detected), [] as [PathBuf; 0]);
        assert_eq!(
            daemon.non_ntfs_paths_for(&detected),
            vec![PathBuf::from("C:"), PathBuf::from("D:")]
        );

        daemon.volume_monitors.insert(
            'C',
            VolumeMonitor {
                usn_monitor: None,
                volume_id: 1,
                last_usn: 0,
            },
        );
        assert_eq!(daemon.non_ntfs_paths_for(&detected), vec![PathBuf::from("D:")]);

        daemon.volume_monitors.insert(
            'D',
            VolumeMonitor {
                usn_monitor: None,
                volume_id: 1,
                last_usn: 0,
            },
        );
        assert_eq!(daemon.non_ntfs_paths_for(&detected), [] as [PathBuf; 0]);
    }
}

#[cfg(test)]
mod test_usn_drive_isolation {
    use super::*;
    use filefind_common::{IndexedVolume, VolumeType};

    #[test]
    fn failed_usn_batch_on_one_drive_does_not_block_healthy_drive_checkpoint() {
        let mut config = Config::default();
        config.daemon.paths = vec!["C:".to_string(), "Z:".to_string()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        let volume_c = database
            .upsert_volume(&IndexedVolume::new(
                "VOL-C".to_string(),
                "C:".to_string(),
                VolumeType::Ntfs,
            ))
            .unwrap();
        database.update_volume_usn(volume_c, 100).unwrap();
        let mut entry = FileEntry::new(volume_c, "old.txt".to_string(), "C:\\old.txt".to_string(), false);
        entry.mft_reference = Some(42);
        database.insert_file(&entry).unwrap();
        daemon.database = Some(Arc::new(database));
        daemon.build_path_cache().unwrap();

        let failing_batch = DriveUsnBatch {
            drive_letter: 'Z',
            changes: vec![UsnChange {
                usn: 10,
                file_reference: 99,
                parent_reference: 5,
                name: "missing_volume.txt".to_string(),
                reason: 0x0000_0200,
                attributes: 0x20,
                is_directory: false,
            }],
            next_usn: 50,
        };
        let healthy_batch = DriveUsnBatch {
            drive_letter: 'C',
            changes: vec![UsnChange {
                usn: 120,
                file_reference: 42,
                parent_reference: 5,
                name: "old.txt".to_string(),
                reason: 0x0000_0200,
                attributes: 0x20,
                is_directory: false,
            }],
            next_usn: 150,
        };

        let needs_rescan = daemon.apply_usn_batches(vec![failing_batch, healthy_batch], false);
        assert!(needs_rescan, "failed drive Z should still signal recovery");
        assert_eq!(
            daemon.database.as_ref().unwrap().get_volume_last_usn('C').unwrap(),
            Some(150),
            "healthy drive C must advance its persisted checkpoint independently of drive Z"
        );
        assert!(
            daemon
                .database
                .as_ref()
                .unwrap()
                .get_file_by_path("C:\\old.txt")
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(test)]
mod test_moved_directory_exclusions {
    use super::*;
    use filefind_common::{IndexedVolume, VolumeType};

    #[test]
    fn watcher_directory_rename_prunes_newly_excluded_descendants() {
        let mut config = Config::default();
        config.daemon.paths = vec!["/data".to_string()];
        config.daemon.exclude_patterns = vec!["*/Published/private.txt".to_string(), "*/Published/secret".to_string()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "path:/data".to_string(),
                "/data".to_string(),
                VolumeType::Local,
            ))
            .unwrap();
        for (path, is_dir) in [
            ("/data/Draft", true),
            ("/data/Draft/keep.txt", false),
            ("/data/Draft/private.txt", false),
            ("/data/Draft/secret", true),
            ("/data/Draft/secret/nested.txt", false),
            ("/data/DraftBackup/stay.txt", false),
        ] {
            let name = path.rsplit('/').next().unwrap().to_string();
            database
                .insert_file(&FileEntry::new(volume_id, name, path.to_string(), is_dir))
                .unwrap();
        }
        daemon.database = Some(Arc::new(database));
        daemon.build_path_cache().unwrap();

        let applied = daemon.apply_change_event(
            FileChangeEvent::Renamed {
                from: PathBuf::from("/data/Draft"),
                to: PathBuf::from("/data/Published"),
            },
            None,
        );
        assert!(applied);

        let mut remaining: Vec<String> = daemon
            .database
            .as_ref()
            .unwrap()
            .search_by_path("", 100)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        remaining.sort();
        assert_eq!(
            remaining,
            vec![
                "/data/DraftBackup/stay.txt",
                "/data/Published",
                "/data/Published/keep.txt",
            ]
        );
    }

    #[test]
    fn usn_directory_rename_prunes_excluded_descendants_and_updates_path_cache() {
        let mut config = Config::default();
        config.daemon.paths = vec!["C:\\Work".to_string()];
        config.daemon.exclude_patterns = vec!["*/Published/private.txt".to_string(), "*/Published/secret".to_string()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "VOL-C".to_string(),
                "C:".to_string(),
                VolumeType::Ntfs,
            ))
            .unwrap();
        for (path, reference, is_dir) in [
            ("C:\\Work\\Draft", 100, true),
            ("C:\\Work\\Draft\\keep.txt", 101, false),
            ("C:\\Work\\Draft\\private.txt", 102, false),
            ("C:\\Work\\Draft\\secret", 103, true),
            ("C:\\Work\\Draft\\secret\\hidden.txt", 104, false),
        ] {
            let name = path.rsplit('\\').next().unwrap().to_string();
            let mut entry = FileEntry::new(volume_id, name, path.to_string(), is_dir);
            entry.mft_reference = Some(reference);
            database.insert_file(&entry).unwrap();
        }
        daemon.database = Some(Arc::new(database));
        daemon.build_path_cache().unwrap();

        let change = UsnChange {
            usn: 500,
            file_reference: 100,
            parent_reference: 5,
            name: "Published".to_string(),
            reason: 0x0000_2000,
            attributes: 0x10,
            is_directory: true,
        };
        let mut writes = daemon.begin_changes();
        assert!(daemon.update_directory_index(&mut writes, 'C', &change, "C:\\Work\\Published"));
        assert!(writes.finish());

        let mut remaining: Vec<String> = daemon
            .database
            .as_ref()
            .unwrap()
            .search_by_path("", 100)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        remaining.sort();
        assert_eq!(remaining, vec!["C:\\Work\\Published", "C:\\Work\\Published\\keep.txt"]);
        assert_eq!(
            daemon.path_cache.get(&DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 103,
            }),
            None,
            "excluded nested directory should be evicted from path_cache"
        );
    }
}

#[cfg(test)]
mod test_embedded_web_bind_contention {
    use super::*;
    use filefind_web::{DataSourceKind, ServerProbe, WEB_SERVICE_NAME, WebHealthResponse};

    fn sample_health(source: DataSourceKind, allow_mutations: bool, database_id: Option<&str>) -> WebHealthResponse {
        WebHealthResponse {
            service: WEB_SERVICE_NAME.to_string(),
            status: "ok".to_string(),
            source,
            generation: 4,
            allow_mutations,
            database_id: database_id.map(ToString::to_string),
        }
    }

    #[test]
    fn classifies_compatible_incompatible_and_unrelated_listeners() {
        let url = "http://127.0.0.1:7878";
        assert_eq!(
            classify_embedded_bind_contention(
                ServerProbe::FilefindWeb(sample_health(DataSourceKind::DaemonIpc, true, Some("/db/a.redb"))),
                "/db/a.redb",
                true,
                url
            ),
            WebDashboardState::ExternalCompatible { url: url.to_string() }
        );
        assert!(matches!(
            classify_embedded_bind_contention(
                ServerProbe::FilefindWeb(sample_health(DataSourceKind::OfflineDatabase, true, Some("/db/a.redb"))),
                "/db/a.redb",
                true,
                url
            ),
            WebDashboardState::ExternalIncompatible { .. }
        ));
        assert!(matches!(
            classify_embedded_bind_contention(
                ServerProbe::FilefindWeb(sample_health(DataSourceKind::DaemonIpc, true, Some("/db/b.redb"))),
                "/db/a.redb",
                true,
                url
            ),
            WebDashboardState::ExternalIncompatible { .. }
        ));
        assert!(matches!(
            classify_embedded_bind_contention(
                ServerProbe::FilefindWeb(sample_health(DataSourceKind::DaemonIpc, false, Some("/db/a.redb"))),
                "/db/a.redb",
                true,
                url
            ),
            WebDashboardState::ExternalIncompatible { .. }
        ));
        assert_eq!(
            classify_embedded_bind_contention(ServerProbe::OtherListener, "/db/a.redb", true, url),
            WebDashboardState::PortOccupied { url: url.to_string() }
        );
    }
}

#[cfg(test)]
mod test_daemon_sync_invariants {
    use cli_tools_common::PathChange;
    use filefind_common::{IndexedVolume, VolumeType};

    use super::*;

    #[test]
    fn queued_directory_move_drained_during_ipc_read_still_rebases_path_cache() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("filefind.redb");
        let work_dir = temp.path().join("work");
        let old_dir = work_dir.join("OldDir");
        let new_dir = work_dir.join("NewDir");
        let mut config = Config::default();
        config.daemon.database_path = Some(db_path.clone());
        config.daemon.paths = vec![work_dir.to_string_lossy().to_string()];

        let database = Arc::new(Database::open(&db_path).unwrap());
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "VOL-LOCAL".to_string(),
                temp.path().to_string_lossy().to_string(),
                VolumeType::Local,
            ))
            .unwrap();
        let old_sub = old_dir.join("Sub");
        let old_file = old_sub.join("note.txt");
        for (path, is_dir) in [(&old_dir, true), (&old_sub, true), (&old_file, false)] {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let entry = FileEntry::new(volume_id, name, path.to_string_lossy().to_string(), is_dir);
            database.insert_file(&entry).unwrap();
        }

        let mut daemon = Daemon::new(config.clone(), DaemonOptions::default());
        daemon.database = Some(Arc::clone(&database));
        daemon.ipc_state.attach_database(Arc::clone(&database), config);
        daemon.reload_memory_index().unwrap();

        index_queue::enqueue(
            &database,
            &[PathChange::Moved {
                from: old_dir.clone(),
                to: new_dir.clone(),
                is_directory: true,
            }],
            false,
        )
        .unwrap();

        // Simulate an IPC/web read draining pending_path_changes before the daemon main loop runs.
        daemon.ipc_state.ensure_published_for_read();
        assert_eq!(index_queue::pending_count(&database).unwrap(), 0);
        assert!(
            daemon
                .ipc_state
                .memory_index
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_path(&new_dir.join("Sub").join("note.txt").to_string_lossy()),
            "MemoryIndex should reflect the moved directory immediately after IPC read sync"
        );
        let drained = daemon.ipc_state.take_drained_directory_changes();
        assert_eq!(
            drained,
            vec![PathChange::Moved {
                from: old_dir,
                to: new_dir,
                is_directory: true,
            }],
            "IPC read drain must preserve directory changes for the daemon path_cache"
        );

        // Verify Daemon::apply_queued_path_changes applies IPC-drained directory moves to path_cache
        // even when pending_path_changes is already empty.
        daemon.path_cache.insert(
            DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 100,
            },
            "C:\\Work\\OldDir".to_string(),
        );
        daemon.path_cache.insert(
            DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 101,
            },
            "C:\\Work\\OldDir\\Sub".to_string(),
        );
        daemon
            .ipc_state
            .record_drained_directory_changes(vec![PathChange::Moved {
                from: PathBuf::from("C:\\Work\\OldDir"),
                to: PathBuf::from("C:\\Work\\NewDir"),
                is_directory: true,
            }]);
        daemon.apply_queued_path_changes();

        assert_eq!(
            daemon.path_cache.get(&DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 100,
            }),
            Some("C:\\Work\\NewDir"),
            "parent directory entry in path_cache must be rebased even when IPC drained the queue"
        );
        assert_eq!(
            daemon.path_cache.get(&DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference: 101,
            }),
            Some("C:\\Work\\NewDir\\Sub"),
            "child directory entry in path_cache must be rebased even when IPC drained the queue"
        );
    }

    #[test]
    #[cfg(windows)]
    fn queued_directory_move_spelled_with_different_case_rebases_the_stored_path_cache_entries() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("filefind.redb");
        let work_dir = temp.path().join("Work");
        let old_dir = work_dir.join("OldDir");
        let old_sub = old_dir.join("Sub");
        let new_dir = work_dir.join("NewDir");
        let mut config = Config::default();
        config.daemon.database_path = Some(db_path.clone());
        config.daemon.paths = vec![work_dir.to_string_lossy().to_string()];

        let database = Arc::new(Database::open(&db_path).unwrap());
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "VOL-LOCAL".to_string(),
                temp.path().to_string_lossy().to_string(),
                VolumeType::Local,
            ))
            .unwrap();
        for path in [&old_dir, &old_sub] {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let entry = FileEntry::new(volume_id, name, path.to_string_lossy().to_string(), true);
            database.insert_file(&entry).unwrap();
        }

        let mut daemon = Daemon::new(config.clone(), DaemonOptions::default());
        daemon.database = Some(Arc::clone(&database));
        daemon.ipc_state.attach_database(Arc::clone(&database), config);
        daemon.reload_memory_index().unwrap();
        let old_dir_string = old_dir.to_string_lossy().to_string();
        let drive_letter = extract_drive_letter_from_str(&old_dir_string)
            .unwrap()
            .to_ascii_uppercase();
        let old_dir_key = DirectoryCacheKey {
            drive_letter,
            mft_reference: 100,
        };
        let old_sub_key = DirectoryCacheKey {
            drive_letter,
            mft_reference: 101,
        };
        daemon.path_cache.insert(old_dir_key, old_dir_string.clone());
        daemon
            .path_cache
            .insert(old_sub_key, old_sub.to_string_lossy().to_string());

        index_queue::enqueue(
            &database,
            &[PathChange::moved_directory(
                PathBuf::from(old_dir_string.to_lowercase()),
                PathBuf::from(work_dir.to_string_lossy().to_lowercase()).join("NewDir"),
            )],
            false,
        )
        .unwrap();
        daemon.apply_queued_path_changes();

        assert_eq!(
            daemon.path_cache.get(&old_dir_key),
            Some(new_dir.to_string_lossy().as_ref())
        );
        assert_eq!(
            daemon.path_cache.get(&old_sub_key),
            Some(new_dir.join("Sub").to_string_lossy().as_ref())
        );
    }

    #[test]
    fn noop_daemon_delete_does_not_consume_external_database_revision() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("filefind.redb");
        let mut config = Config::default();
        config.daemon.database_path = Some(db_path.clone());
        config.daemon.paths = vec!["C:\\".to_string()];

        let database = Arc::new(Database::open(&db_path).unwrap());
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "VOL-C".to_string(),
                "C:".to_string(),
                VolumeType::Ntfs,
            ))
            .unwrap();
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "initial.txt".to_string(),
                "C:\\initial.txt".to_string(),
                false,
            ))
            .unwrap();

        let mut daemon = Daemon::new(config.clone(), DaemonOptions::default());
        daemon.database = Some(Arc::clone(&database));
        daemon.ipc_state.attach_database(Arc::clone(&database), config);
        daemon.reload_memory_index().unwrap();

        // External writer commits one new file, advancing index_revision by 1.
        let external = Database::open(&db_path).unwrap();
        external
            .insert_file(&FileEntry::new(
                volume_id,
                "external.txt".to_string(),
                "C:\\external.txt".to_string(),
                false,
            ))
            .unwrap();

        // Daemon processes a no-op delete for an unindexed MFT reference.
        let mut writes = daemon.begin_changes();
        assert!(daemon.delete_by_reference(&mut writes, 'C', 999_999));
        assert!(writes.finish());

        // Subsequent stale sync must observe and reload the external commit.
        daemon.sync_memory_index_if_stale();
        assert!(
            daemon
                .ipc_state
                .memory_index
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_path("C:\\external.txt"),
            "no-op daemon delete must not swallow an unapplied external commit revision"
        );
    }

    #[test]
    fn usn_checkpoint_updates_memory_index_in_place_without_full_reload() {
        let mut config = Config::default();
        config.daemon.paths = vec!["C:\\".to_string()];
        let database = Arc::new(Database::open_in_memory().unwrap());
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "VOL-C".to_string(),
                "C:".to_string(),
                VolumeType::Ntfs,
            ))
            .unwrap();
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "doc.txt".to_string(),
                "C:\\doc.txt".to_string(),
                false,
            ))
            .unwrap();

        let mut daemon = Daemon::new(config.clone(), DaemonOptions::default());
        daemon.database = Some(Arc::clone(&database));
        daemon.ipc_state.attach_database(Arc::clone(&database), config);
        daemon.reload_memory_index().unwrap();

        let batch = DriveUsnBatch {
            drive_letter: 'C',
            changes: vec![UsnChange {
                usn: 500,
                file_reference: 42,
                parent_reference: 5,
                name: "old.tmp".to_string(),
                reason: 0x0000_1000,
                attributes: 0,
                is_directory: false,
            }],
            next_usn: 500,
        };
        assert!(!daemon.apply_usn_batches(vec![batch], false));

        assert_eq!(
            daemon.ipc_state.published_revision(),
            database.index_revision().unwrap(),
            "USN bookmark update should advance MemoryIndex revision in place"
        );
        assert!(
            !daemon.ipc_state.sync_if_stale(&database).unwrap(),
            "MemoryIndex should not need a full reload after a USN bookmark update"
        );
        let volumes = daemon
            .ipc_state
            .memory_index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_all_volumes();
        assert_eq!(volumes.len(), 1);
        assert_eq!(volumes[0].last_usn, Some(500));
    }
}

#[cfg(test)]
mod test_change_batch_equivalence {
    use std::collections::{BTreeMap, BTreeSet};
    #[cfg(windows)]
    use std::fs;

    use filefind_common::MemoryIndex;
    use filefind_common::types::{IndexedVolume, VolumeType};
    #[cfg(windows)]
    use tempfile::tempdir;

    use super::*;

    /// Reason flag of a journal record for a created entry.
    const CREATE: u32 = 0x0000_0100;

    /// Reason flag of a journal record for a deleted entry.
    const DELETE: u32 = 0x0000_0200;

    /// Reason flag of a journal record carrying the old name of a renamed entry.
    const RENAME_OLD: u32 = 0x0000_1000;

    /// Reason flag of a journal record carrying the new name of a renamed entry.
    const RENAME_NEW: u32 = 0x0000_2000;

    /// Reason flag of a journal record for a file whose data grew.
    const MODIFY: u32 = 0x0000_0002;

    /// USN the replayed batch asks the daemon to store as the bookmark of its drive.
    const NEXT_USN: i64 = 4_242;

    /// Time limit no replay reaches, so only the change count closes a write transaction.
    const NO_TIME_LIMIT: Duration = Duration::from_secs(3600);

    /// Change count no replay reaches, so the whole poll is one write transaction.
    const ONE_TRANSACTION: usize = usize::MAX;

    /// Reference of the indexed root directory.
    const ROOT: u64 = 100;

    /// Reference of a directory that the path cache does not hold and the index does not know.
    const UNINDEXED: u64 = 901;

    /// An index entry or cached directory that exists before the replay.
    struct SeedEntry {
        reference: u64,
        path: String,
        is_directory: bool,
    }

    /// A daemon setup and the journal records replayed on it.
    struct Scenario {
        /// Daemon configuration with the indexed roots and exclusions.
        config: Config,
        /// Drive whose journal is replayed.
        drive_letter: char,
        /// Entries in the index before the replay, whose directories are also in the path cache.
        indexed: Vec<SeedEntry>,
        /// Directories in the path cache that have no index entry.
        cached: Vec<SeedEntry>,
        /// Volume mounts the daemon holds for volumes the database does not have.
        stale_mounts: Vec<VolumeMount>,
        /// The journal records to replay.
        changes: Vec<UsnChange>,
    }

    /// Everything a replay leaves behind that has to be the same however the changes are committed.
    #[derive(Debug, PartialEq)]
    struct ReplayState {
        /// Whether the replay asked for a recovery rescan.
        needs_rescan: bool,
        /// Every entry of the index database.
        files: Vec<FileEntry>,
        /// The USN bookmark stored for the replayed drive.
        bookmark: Option<i64>,
        /// The cached path of every reference the scenario names, or `None` for one that is not cached.
        cached_directories: BTreeMap<u64, Option<String>>,
        /// Number of directories in the path cache.
        cached_directory_count: usize,
        /// The in-memory entry at the path of every database entry, without its identifier.
        memory_files: Vec<Option<FileEntry>>,
        /// The volumes of the in-memory index, without their scan times.
        memory_volumes: Vec<IndexedVolume>,
    }

    /// The state after a replay and the number of commits it took.
    struct Replay {
        state: ReplayState,
        commits: u64,
    }

    impl ReplayState {
        /// The indexed paths, sorted.
        fn paths(&self) -> Vec<&str> {
            let mut paths: Vec<&str> = self.files.iter().map(|entry| entry.full_path.as_str()).collect();
            paths.sort_unstable();
            paths
        }
    }

    /// Build a journal record.
    fn record(reference: u64, parent: u64, name: &str, reason: u32, is_directory: bool) -> UsnChange {
        UsnChange {
            usn: 1,
            file_reference: reference,
            parent_reference: parent,
            name: name.into(),
            reason,
            attributes: if is_directory { 0x10 } else { 0x20 },
            is_directory,
        }
    }

    /// Build a seeded file entry.
    fn file(reference: u64, path: &str) -> SeedEntry {
        SeedEntry {
            reference,
            path: path.into(),
            is_directory: false,
        }
    }

    /// Build a seeded directory entry.
    fn directory(reference: u64, path: &str) -> SeedEntry {
        SeedEntry {
            reference,
            path: path.into(),
            is_directory: true,
        }
    }

    /// Drop the entry identifier, which the in-memory index does not learn for entries inserted several at a time.
    fn without_id(mut entry: FileEntry) -> FileEntry {
        entry.id = None;
        entry
    }

    /// Drop the scan times, which a bookmark update sets to the current time.
    fn without_scan_times(mut volumes: Vec<IndexedVolume>) -> Vec<IndexedVolume> {
        for volume in &mut volumes {
            volume.last_scan_time = None;
        }
        volumes
    }

    /// Replay the scenario on a fresh daemon whose write transactions take at most `max_changes` changes.
    ///
    /// Checks that the published in-memory index matches a fresh load of the database.
    fn replay(scenario: &Scenario, max_changes: usize) -> Replay {
        let drive_letter = scenario.drive_letter;
        let mut daemon = Daemon::new(scenario.config.clone(), DaemonOptions::default());
        daemon.batch_limits = ChangeBatchLimits {
            max_changes,
            max_open_time: NO_TIME_LIMIT,
        };
        let database = Arc::new(Database::open_in_memory().unwrap());
        let volume = IndexedVolume::new("BATCH-EQUIVALENCE".into(), format!("{drive_letter}:"), VolumeType::Ntfs);
        let volume_id = database.upsert_volume(&volume).unwrap();
        for seed in &scenario.indexed {
            let name = seed.path.rsplit('\\').next().unwrap().to_string();
            let mut entry = FileEntry::new(volume_id, name, seed.path.clone(), seed.is_directory);
            entry.mft_reference = Some(seed.reference);
            database.insert_file(&entry).unwrap();
        }
        daemon.database = Some(Arc::clone(&database));
        daemon
            .ipc_state
            .attach_database(Arc::clone(&database), scenario.config.clone());
        daemon.build_path_cache().unwrap();
        for seed in &scenario.cached {
            daemon.path_cache.insert(
                DirectoryCacheKey {
                    drive_letter,
                    mft_reference: seed.reference,
                },
                seed.path.clone(),
            );
        }
        daemon.volume_mounts.extend(scenario.stale_mounts.iter().cloned());
        daemon.reload_memory_index().unwrap();
        let revision_before = database.index_revision().unwrap();

        let batch = DriveUsnBatch {
            drive_letter,
            changes: scenario.changes.clone(),
            next_usn: NEXT_USN,
        };
        let needs_rescan = daemon.apply_usn_batches(vec![batch], false);

        let revision = database.index_revision().unwrap();
        assert_eq!(
            daemon.ipc_state.published_revision(),
            revision,
            "the in-memory index is at the last committed revision"
        );
        let files = database.get_all_files().unwrap();
        let fresh = MemoryIndex::load_from_database(&database).unwrap();
        let published = daemon.ipc_state.memory_index.read().unwrap();
        assert_eq!(published.len(), fresh.len());
        let memory_files: Vec<Option<FileEntry>> = files
            .iter()
            .map(|entry| published.get_file_by_path(&entry.full_path).map(without_id))
            .collect();
        let fresh_files: Vec<Option<FileEntry>> = files
            .iter()
            .map(|entry| fresh.get_file_by_path(&entry.full_path).map(without_id))
            .collect();
        assert_eq!(memory_files, fresh_files, "the published entries match a fresh load");
        let memory_volumes = without_scan_times(published.get_all_volumes());
        assert_eq!(memory_volumes, without_scan_times(fresh.get_all_volumes()));
        drop(published);

        let references: BTreeSet<u64> = scenario
            .changes
            .iter()
            .flat_map(|change| [change.file_reference, change.parent_reference])
            .chain(
                scenario
                    .indexed
                    .iter()
                    .chain(&scenario.cached)
                    .map(|seed| seed.reference),
            )
            .collect();
        let cached_directories = references
            .into_iter()
            .map(|mft_reference| {
                let key = DirectoryCacheKey {
                    drive_letter,
                    mft_reference,
                };
                (mft_reference, daemon.path_cache.get(&key).map(str::to_string))
            })
            .collect();
        Replay {
            state: ReplayState {
                needs_rescan,
                files,
                bookmark: database.get_volume_last_usn(drive_letter).unwrap(),
                cached_directories,
                cached_directory_count: daemon.path_cache.len(),
                memory_files,
                memory_volumes,
            },
            commits: revision - revision_before,
        }
    }

    /// Replay the scenario with a commit per change, in chunks, and as one transaction,
    /// and check that all of them leave the same index, path cache, and in-memory index.
    ///
    /// Returns the replay with a commit per change and the replay in one transaction.
    fn assert_equivalent(scenario: &Scenario) -> (Replay, Replay) {
        let per_change = replay(scenario, 1);
        let chunked = replay(scenario, 4);
        let batched = replay(scenario, ONE_TRANSACTION);
        assert_eq!(chunked.state, per_change.state, "chunks of four changes");
        assert_eq!(batched.state, per_change.state, "one transaction");
        assert!(chunked.commits <= per_change.commits);
        assert!(batched.commits <= chunked.commits);
        (per_change, batched)
    }

    /// A daemon indexing "C:\\Work" with files and nested directories,
    /// and journal records that rename, move, replace, and delete them.
    ///
    /// With `failing_change` the records hold a directory move to a drive that has no indexed volume,
    /// which the database rejects.
    fn journal_scenario(failing_change: bool) -> Scenario {
        /// Reference of a cached directory on a drive that has no indexed volume.
        const OTHER_DRIVE: u64 = 900;

        let mut config = Config::default();
        config.daemon.paths = vec!["C:\\Work".into(), "Q:\\Other".into()];
        config.daemon.exclude_patterns = vec!["*.tmp".into(), "*/Published/secret".into()];
        let indexed = vec![
            directory(110, "C:\\Work\\Draft"),
            file(111, "C:\\Work\\Draft\\keep.txt"),
            directory(112, "C:\\Work\\Draft\\secret"),
            file(113, "C:\\Work\\Draft\\secret\\hidden.txt"),
            directory(120, "C:\\Work\\Shows"),
            directory(121, "C:\\Work\\Shows\\Season"),
            file(122, "C:\\Work\\Shows\\Season\\one.mkv"),
            file(123, "C:\\Work\\Shows\\two.mkv"),
            file(124, "C:\\Work\\Shows\\three.mkv"),
            directory(130, "C:\\Work\\Photos"),
            file(131, "C:\\Work\\Photos\\beach.jpg"),
            directory(150, "C:\\Work\\Music"),
            file(151, "C:\\Work\\Music\\song.mp3"),
            file(152, "C:\\Work\\Music\\other.mp3"),
            file(140, "C:\\Work\\movie.mkv"),
            file(141, "C:\\Work\\notes.txt"),
            file(142, "C:\\Work\\old.txt"),
        ];
        let cached = vec![directory(ROOT, "C:\\Work"), directory(OTHER_DRIVE, "Q:\\Other")];
        let mut changes = vec![
            // A file renamed in place.
            record(140, ROOT, "movie.mkv", RENAME_OLD, false),
            record(140, ROOT, "film.mkv", RENAME_NEW, false),
            // A file moved into a directory that is renamed right after, pruning its excluded subdirectory.
            record(141, 110, "notes.txt", RENAME_NEW, false),
            record(110, ROOT, "Published", RENAME_NEW, true),
            // A file renamed inside the directory that was renamed earlier in the same poll.
            record(111, 110, "kept.txt", RENAME_NEW, false),
            // A deleted file whose path another file takes.
            record(142, ROOT, "old.txt", DELETE, false),
            record(123, ROOT, "old.txt", RENAME_NEW, false),
            // A file renamed over an indexed file.
            record(151, 130, "beach.jpg", RENAME_NEW, false),
        ];
        if failing_change {
            changes.push(record(130, OTHER_DRIVE, "Photos", RENAME_NEW, true));
        }
        changes.extend([
            // A directory moved out of the index, a nested directory moved up, and a deleted subtree.
            record(150, UNINDEXED, "Music", RENAME_NEW, true),
            record(121, ROOT, "Season 1", RENAME_NEW, true),
            record(120, ROOT, "Shows", DELETE, true),
            record(120, ROOT, "Shows", DELETE, true),
            // A changed file that is gone from the disk, a file created outside the index,
            // a file renamed to an excluded name, and a file renamed in a directory moved earlier.
            record(151, 130, "beach.jpg", MODIFY, false),
            record(950, UNINDEXED, "clip.mp4", CREATE, false),
            record(140, ROOT, "film.tmp", RENAME_NEW, false),
            record(122, 121, "pilot.mkv", RENAME_NEW, false),
        ]);
        Scenario {
            config,
            drive_letter: 'C',
            indexed,
            cached,
            stale_mounts: Vec::new(),
            changes,
        }
    }

    /// The paths [`journal_scenario`] leaves in the index.
    const JOURNAL_SCENARIO_PATHS: [&str; 7] = [
        "C:\\Work\\Photos",
        "C:\\Work\\Published",
        "C:\\Work\\Published\\kept.txt",
        "C:\\Work\\Published\\notes.txt",
        "C:\\Work\\Season 1",
        "C:\\Work\\Season 1\\pilot.mkv",
        "C:\\Work\\old.txt",
    ];

    #[test]
    fn renames_moves_and_subtree_deletes_match_a_commit_per_change() {
        let (per_change, batched) = assert_equivalent(&journal_scenario(false));

        assert!(!batched.state.needs_rescan);
        assert_eq!(batched.state.paths(), JOURNAL_SCENARIO_PATHS);
        assert_eq!(batched.state.bookmark, Some(NEXT_USN));
        assert_eq!(
            batched.commits, 1,
            "the changes and the bookmark of a poll are one commit"
        );
        assert_eq!(
            per_change.commits, 14,
            "thirteen records change the index, and the bookmark is a commit of its own"
        );
    }

    #[test]
    fn a_failing_change_keeps_the_other_changes_of_its_batch() {
        let (per_change, batched) = assert_equivalent(&journal_scenario(true));

        assert!(batched.state.needs_rescan, "the failed change asks for a rescan");
        assert_eq!(batched.state.paths(), JOURNAL_SCENARIO_PATHS);
        assert_eq!(batched.state.bookmark, None, "a failed drive keeps its bookmark");
        assert_eq!(batched.commits, 1);
        assert_eq!(per_change.commits, 13);
    }

    #[test]
    fn directory_renames_and_deletes_update_the_path_cache_alike() {
        let (_, batched) = assert_equivalent(&journal_scenario(false));

        let cached: Vec<(u64, Option<&str>)> = [ROOT, 110, 112, 120, 121, 130, 150]
            .into_iter()
            .map(|reference| (reference, batched.state.cached_directories[&reference].as_deref()))
            .collect();
        assert_eq!(
            cached,
            [
                (ROOT, Some("C:\\Work")),
                (110, Some("C:\\Work\\Published")),
                (112, None),
                (120, None),
                (121, Some("C:\\Work\\Season 1")),
                (130, Some("C:\\Work\\Photos")),
                (150, None),
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn creates_walks_and_a_failed_move_match_a_commit_per_change() {
        /// Reference of the cached directory that the daemon holds a volume mount for that the database does not have.
        const STALE: u64 = 205;

        /// Reference of an indexed directory.
        const MOVED: u64 = 208;

        /// Reference of a cached directory on a drive that has no indexed volume.
        const OTHER_DRIVE: u64 = 900;

        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("incoming").join("sub")).unwrap();
        fs::create_dir_all(root.join("Stale")).unwrap();
        fs::create_dir_all(root.join("short_lived")).unwrap();
        fs::write(root.join("incoming").join("a.txt"), "alpha").unwrap();
        fs::write(root.join("incoming").join("late.txt"), "late").unwrap();
        fs::write(root.join("incoming").join("sub").join("b.txt"), "beta").unwrap();
        fs::write(root.join("short_lived").join("gone_soon.txt"), "soon").unwrap();
        fs::write(root.join("Stale").join("x.txt"), "stale").unwrap();
        fs::write(root.join("new.txt"), "new").unwrap();
        fs::write(root.join("renamed.txt"), "renamed").unwrap();
        fs::write(root.join("modified.txt"), "longer contents").unwrap();
        // NTFS copies the time of a changed directory to the listing of its parent when a handle of it closes,
        // so the directories are opened here, and every replay then lists the same times.
        for directory in ["incoming/sub", "incoming", "Stale", "short_lived"] {
            fs::metadata(root.join(directory)).unwrap();
        }
        let root_path = root.to_string_lossy().into_owned();
        let path = |relative: &str| format!("{root_path}\\{relative}");
        let drive_letter = root_path.chars().next().unwrap().to_ascii_uppercase();

        let mut config = Config::default();
        config.daemon.paths = vec![root_path.clone(), "Q:\\Other".into()];
        let scenario = Scenario {
            config,
            drive_letter,
            indexed: vec![
                file(203, &path("before.txt")),
                file(206, &path("modified.txt")),
                file(207, &path("gone.txt")),
                directory(MOVED, &path("moved")),
            ],
            cached: vec![
                directory(ROOT, &root_path),
                directory(STALE, &path("Stale")),
                directory(OTHER_DRIVE, "Q:\\Other"),
            ],
            stale_mounts: vec![VolumeMount {
                volume_id: 999,
                mount_point: path("Stale"),
                is_online: true,
            }],
            changes: vec![
                // A created directory, which is walked, a created file, and a file created in the new directory.
                record(200, ROOT, "incoming", CREATE, true),
                record(201, ROOT, "new.txt", CREATE, false),
                record(202, 200, "late.txt", CREATE, false),
                // A renamed file that exists at its new path.
                record(203, ROOT, "before.txt", RENAME_OLD, false),
                record(203, ROOT, "renamed.txt", RENAME_NEW, false),
                // A file created below a stale mount, which belongs to the volume of the drive.
                record(204, STALE, "x.txt", CREATE, false),
                // A directory moved to a drive that has no indexed volume, which the database rejects.
                record(MOVED, OTHER_DRIVE, "moved", RENAME_NEW, true),
                // A file that grew, and a file that is gone from the disk.
                record(206, ROOT, "modified.txt", MODIFY, false),
                record(207, ROOT, "gone.txt", MODIFY, false),
                // A directory created and deleted in the same poll.
                record(210, ROOT, "short_lived", CREATE, true),
                record(210, ROOT, "short_lived", DELETE, true),
            ],
        };

        let (per_change, batched) = assert_equivalent(&scenario);

        assert!(batched.state.needs_rescan, "the failed move asks for a rescan");
        assert_eq!(batched.state.bookmark, None);
        let mut expected = vec![
            path("Stale\\x.txt"),
            path("moved"),
            path("incoming"),
            path("incoming\\a.txt"),
            path("incoming\\late.txt"),
            path("incoming\\sub"),
            path("incoming\\sub\\b.txt"),
            path("modified.txt"),
            path("new.txt"),
            path("renamed.txt"),
        ];
        expected.sort_unstable();
        assert_eq!(batched.state.paths(), expected);
        let modified = batched
            .state
            .files
            .iter()
            .find(|entry| entry.full_path == path("modified.txt"))
            .unwrap();
        assert_eq!(modified.size, 15);
        assert_eq!(batched.commits, 1);
        assert!(per_change.commits > batched.commits);
    }
}

#[cfg(test)]
mod test_journal_volumes {
    use super::*;

    const FILE: u64 = 300;
    const ROOT: u64 = 5;
    const DELETE: u32 = 0x0000_0200;

    fn record(name: &str, reason: u32) -> UsnChange {
        UsnChange {
            usn: 1,
            file_reference: FILE,
            parent_reference: ROOT,
            name: name.into(),
            reason,
            attributes: 0x20,
            is_directory: false,
        }
    }

    /// A daemon with two volume rows at "D:", as an index from before volumes were retired can hold them.
    fn daemon_with_two_volumes_at_d() -> (Daemon, i64, i64) {
        let mut config = Config::default();
        config.daemon.paths = vec!["D:".into()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        let mut ids = Vec::new();
        for (serial, usn) in [("FIRST", 100), ("SECOND", 200)] {
            let volume_id = database
                .upsert_volume(&IndexedVolume::new(serial.into(), "D:".into(), VolumeType::Ntfs))
                .unwrap();
            database.update_volume_usn(volume_id, usn).unwrap();
            ids.push(volume_id);
        }
        database.set_volume_online(ids[0], true).unwrap();
        daemon.database = Some(Arc::new(database));
        daemon.build_path_cache().unwrap();
        (daemon, ids[0], ids[1])
    }

    fn insert_file(daemon: &Daemon, volume_id: i64, path: &str) {
        let name = path.rsplit('\\').next().unwrap();
        let mut entry = FileEntry::new(volume_id, name.into(), path.into(), false);
        entry.mft_reference = Some(FILE);
        daemon.database.as_ref().unwrap().insert_file(&entry).unwrap();
    }

    #[test]
    fn monitor_reads_the_bookmark_of_the_mounted_serial() {
        let (mut daemon, first, second) = daemon_with_two_volumes_at_d();

        for (serial, volume_id, usn) in [("SECOND", second, 200), ("FIRST", first, 100)] {
            let volume = daemon.mounted_volume(serial).unwrap().unwrap();
            assert_eq!((volume.id, volume.last_usn), (Some(volume_id), Some(usn)));
        }
        assert!(daemon.mounted_volume("UNKNOWN").unwrap().is_none());
    }

    #[test]
    fn disk_that_is_back_takes_its_drive_letter_over() {
        let (mut daemon, first, second) = daemon_with_two_volumes_at_d();
        daemon
            .database
            .as_ref()
            .unwrap()
            .set_volume_online(first, false)
            .unwrap();

        let volume = daemon.mounted_volume("FIRST").unwrap().unwrap();

        assert_eq!((volume.id, volume.last_usn), (Some(first), Some(100)));
        let database = daemon.database.as_ref().unwrap();
        assert!(database.get_volume_by_serial("FIRST").unwrap().unwrap().is_online);
        assert!(!database.get_volume_by_serial("SECOND").unwrap().unwrap().is_online);
        assert_eq!(daemon.get_volume_id_for_path(Path::new("D:\\a.txt")), Some(first));
        assert_ne!(first, second);
    }

    #[test]
    fn poll_changes_only_the_volume_of_the_monitor() {
        let (mut daemon, first, second) = daemon_with_two_volumes_at_d();
        insert_file(&daemon, first, "D:\\first.txt");
        insert_file(&daemon, second, "D:\\second.txt");
        daemon.volume_monitors.insert(
            'D',
            VolumeMonitor {
                usn_monitor: None,
                volume_id: second,
                last_usn: 200,
            },
        );

        let needs_rescan = daemon.apply_usn_batches(
            vec![DriveUsnBatch {
                drive_letter: 'D',
                changes: vec![record("second.txt", DELETE)],
                next_usn: 250,
            }],
            false,
        );

        assert!(!needs_rescan);
        let database = daemon.database.as_ref().unwrap();
        assert_eq!(database.get_volume_usn(first).unwrap(), Some(100));
        assert_eq!(database.get_volume_usn(second).unwrap(), Some(250));
        assert!(database.get_file_by_path("D:\\first.txt").unwrap().is_some());
        assert!(database.get_file_by_path("D:\\second.txt").unwrap().is_none());
    }

    #[test]
    fn walk_volume_on_a_journal_drive_asks_for_a_startup_scan() {
        let mut config = Config::default();
        config.daemon.paths = vec!["D:\\Data".into(), "E:\\Share".into(), "F:".into()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Arc::new(Database::open_in_memory().unwrap());
        daemon.database = Some(Arc::clone(&database));
        database
            .upsert_volume(&IndexedVolume::new("DRIVE".into(), "D:".into(), VolumeType::Ntfs))
            .unwrap();
        database
            .upsert_volume(&IndexedVolume::new_walked("E:\\Share", VolumeType::Network))
            .unwrap();
        database
            .upsert_volume(&IndexedVolume::new_walked("F:\\", VolumeType::Local))
            .unwrap();
        assert!(!daemon.has_walk_volume_on_journal_drive(&['D', 'E']).unwrap());
        assert!(daemon.has_walk_volume_on_journal_drive(&['D', 'F']).unwrap());

        database
            .upsert_volume(&IndexedVolume::new_walked("D:\\Data", VolumeType::Local))
            .unwrap();
        assert!(daemon.has_walk_volume_on_journal_drive(&['D', 'E']).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn records_below_a_walk_volume_leave_no_row_behind() {
        use std::fs;

        const PARENT: u64 = 301;
        const CREATE: u32 = 0x0000_0100;
        const RENAME_OLD: u32 = 0x0000_1000;
        const RENAME_NEW: u32 = 0x0000_2000;

        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().to_string_lossy().into_owned();
        let drive_letter = data.chars().next().unwrap().to_ascii_uppercase();
        let mut config = Config::default();
        config.daemon.paths = vec![data.clone()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Arc::new(Database::open_in_memory().unwrap());
        daemon.database = Some(Arc::clone(&database));
        let drive = database
            .upsert_volume(&IndexedVolume::new(
                "DRIVE".into(),
                format!("{drive_letter}:"),
                VolumeType::Ntfs,
            ))
            .unwrap();
        database
            .upsert_volume(&IndexedVolume::new_walked(&data, VolumeType::Local))
            .unwrap();
        daemon.build_path_cache().unwrap();
        daemon.path_cache.insert(
            DirectoryCacheKey {
                drive_letter,
                mft_reference: PARENT,
            },
            data,
        );
        let mut poll = |name: &str, reasons: &[(&str, u32)]| {
            let changes = reasons
                .iter()
                .map(|(name, reason)| UsnChange {
                    parent_reference: PARENT,
                    ..record(name, *reason)
                })
                .collect();
            let batch = DriveUsnBatch {
                drive_letter,
                changes,
                next_usn: 1_000,
            };
            assert!(!daemon.apply_usn_batches(vec![batch], false), "{name}");
            let rows: Vec<(String, i64)> = database
                .get_all_files()
                .unwrap()
                .into_iter()
                .map(|entry| (entry.name, entry.volume_id))
                .collect();
            rows
        };

        fs::write(temp.path().join("a.txt"), "a").unwrap();
        assert_eq!(poll("create", &[("a.txt", CREATE)]), [("a.txt".to_string(), drive)]);

        fs::rename(temp.path().join("a.txt"), temp.path().join("b.txt")).unwrap();
        assert_eq!(
            poll("rename", &[("a.txt", RENAME_OLD), ("b.txt", RENAME_NEW)]),
            [("b.txt".to_string(), drive)]
        );

        fs::remove_file(temp.path().join("b.txt")).unwrap();
        assert_eq!(poll("delete", &[("b.txt", DELETE)]), []);
    }
}

#[cfg(test)]
mod test_absent_drives {
    use super::*;

    /// A daemon that follows "D:" with a stored bookmark and a failed read.
    fn daemon_with_failed_drive() -> Daemon {
        let mut config = Config::default();
        config.daemon.paths = vec!["D:".into()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("SERIAL".into(), "D:".into(), VolumeType::Ntfs))
            .unwrap();
        database.update_volume_usn(volume_id, 700).unwrap();
        daemon.database = Some(Arc::new(database));
        start_from_bookmark(&mut daemon, 'D').unwrap();
        daemon.fail_drive('D');
        daemon
    }

    /// Start a monitor without a journal from the bookmark of the stored volume.
    fn start_from_bookmark(daemon: &mut Daemon, drive: char) -> Result<bool> {
        daemon.start_usn_monitor_with(drive, "SERIAL", |_| Ok(None))
    }

    fn fail_to_start(_: &mut Daemon, _: char) -> Result<bool> {
        anyhow::bail!("no volume")
    }

    #[test]
    fn recovered_drive_continues_after_the_records_that_failed() {
        let mut daemon = daemon_with_failed_drive();
        // A scan of some roots of the drive leaves the stored bookmark at 700.
        daemon.recovered_usns.insert('D', 900);

        daemon.restart_usn_monitors(|_| true, start_from_bookmark);
        assert_eq!(daemon.volume_monitors[&'D'].last_usn, 900);

        // A later scan of a healthy drive starts from the stored bookmark again.
        daemon.restart_usn_monitors(|_| true, start_from_bookmark);
        assert_eq!(daemon.volume_monitors[&'D'].last_usn, 700);
    }

    fn next_scan_after_an_hour(daemon: &Daemon) -> Option<ScanReason> {
        let now = Instant::now() + Duration::from_secs(3600);
        daemon.schedule.next_scan(daemon.scan_conditions(false, now), now)
    }

    #[test]
    fn failed_drive_that_is_gone_is_dropped_without_a_scan() {
        let mut daemon = daemon_with_failed_drive();

        daemon.drop_absent_drives(|_| false);

        assert!(daemon.volume_monitors.is_empty());
        assert!(daemon.failed_usn_drives.is_empty());
        assert!(!daemon.recovery_pending);
        assert_eq!(next_scan_after_an_hour(&daemon), None);
        // The journal covers the drive once it is back, so the watcher does not take its path over.
        assert_eq!(daemon.non_ntfs_paths_for(&[]), Vec::<PathBuf>::new());
    }

    #[test]
    fn drive_that_goes_away_during_a_scan_does_not_fail_the_scan() {
        let mut daemon = daemon_with_failed_drive();

        daemon.restart_usn_monitors(|_| false, fail_to_start);

        assert!(daemon.volume_monitors.is_empty());
        assert_eq!(next_scan_after_an_hour(&daemon), None);
    }

    #[test]
    fn mounted_drive_that_fails_keeps_its_recovery_scan() {
        let mut daemon = daemon_with_failed_drive();

        daemon.drop_absent_drives(|_| true);
        assert_eq!(next_scan_after_an_hour(&daemon), Some(ScanReason::Recovery));

        daemon.restart_usn_monitors(|_| true, fail_to_start);
        assert_eq!(daemon.volume_monitors[&'D'].last_usn, 700);
        assert_eq!(next_scan_after_an_hour(&daemon), Some(ScanReason::Recovery));

        daemon.restart_usn_monitors(|_| true, start_from_bookmark);
        assert_eq!(next_scan_after_an_hour(&daemon), None);
    }

    #[test]
    fn drive_that_is_back_continues_from_its_bookmark() {
        let mut daemon = daemon_with_failed_drive();
        daemon.drop_absent_drives(|_| false);

        daemon.restore_absent_drives(|_| false, start_from_bookmark);
        assert!(daemon.volume_monitors.is_empty());

        daemon.restore_absent_drives(|_| true, start_from_bookmark);
        assert_eq!(daemon.volume_monitors[&'D'].last_usn, 700);
        assert!(daemon.absent_drives.is_empty());
        assert_eq!(next_scan_after_an_hour(&daemon), None);
    }

    #[test]
    fn drive_that_is_back_without_a_journal_gets_a_recovery_scan() {
        let mut daemon = daemon_with_failed_drive();
        daemon.drop_absent_drives(|_| false);

        daemon.restore_absent_drives(|_| true, fail_to_start);

        assert_eq!(next_scan_after_an_hour(&daemon), Some(ScanReason::Recovery));
        daemon.restart_usn_monitors(|_| true, start_from_bookmark);
        assert!(daemon.failed_usn_drives.is_empty());
    }
}

#[cfg(test)]
mod test_unindexed_drives {
    use super::*;

    const DELETE: u32 = 0x0000_0200;

    fn start_serial(daemon: &mut Daemon, drive: char) -> Result<bool> {
        daemon.start_usn_monitor_with(drive, "SERIAL", |_| Ok(None))
    }

    /// A daemon whose only configured path is a mistyped directory of a present drive.
    fn daemon_with_mistyped_path() -> Daemon {
        let mut config = Config::default();
        config.daemon.paths = vec!["D:\\Mistyped".into()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        daemon.database = Some(Arc::new(Database::open_in_memory().unwrap()));
        daemon
    }

    #[test]
    fn drive_without_a_volume_gets_no_monitor_and_no_scan() {
        let mut daemon = daemon_with_mistyped_path();

        daemon.start_missing_usn_monitors(&['D', 'E'], start_serial);

        assert!(daemon.volume_monitors.is_empty());
        assert!(!daemon.scan_conditions(false, Instant::now()).live_failure);
        assert_eq!(daemon.non_ntfs_paths_for(&['D']), [PathBuf::from("D:\\Mistyped")]);
    }

    #[test]
    fn drive_follows_the_bookmark_of_the_scan_that_indexed_it() {
        let mut daemon = daemon_with_mistyped_path();
        daemon.start_missing_usn_monitors(&['D'], start_serial);
        let database = Arc::clone(daemon.database.as_ref().unwrap());

        let volume_id = database
            .upsert_volume(&IndexedVolume::new("SERIAL".into(), "D:".into(), VolumeType::Ntfs))
            .unwrap();
        database.update_volume_usn(volume_id, 300).unwrap();
        daemon.start_missing_usn_monitors(&['D', 'E'], start_serial);

        assert_eq!(daemon.volume_monitors.len(), 1);
        let monitor = &daemon.volume_monitors[&'D'];
        assert_eq!((monitor.volume_id, monitor.last_usn), (volume_id, 300));
        assert_eq!(daemon.non_ntfs_paths_for(&['D']), Vec::<PathBuf>::new());
    }

    #[test]
    fn monitored_drive_whose_volume_was_removed_is_left_alone_after_one_scan() {
        let mut daemon = daemon_with_mistyped_path();
        let database = Arc::clone(daemon.database.as_ref().unwrap());
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("SERIAL".into(), "D:".into(), VolumeType::Ntfs))
            .unwrap();
        assert!(start_serial(&mut daemon, 'D').unwrap());
        database.delete_volume(volume_id).unwrap();
        daemon.failed_usn_drives.insert('D');

        daemon.restart_usn_monitors(|_| true, start_serial);

        assert!(daemon.volume_monitors.is_empty());
        assert!(!daemon.scan_conditions(false, Instant::now()).live_failure);
    }

    #[test]
    fn delete_record_without_a_volume_still_fails_its_batch() {
        let daemon = daemon_with_mistyped_path();
        let change = UsnChange {
            usn: 1,
            file_reference: 99,
            parent_reference: 5,
            name: "gone.txt".into(),
            reason: DELETE,
            attributes: 0x20,
            is_directory: false,
        };
        let mut writes = daemon.begin_changes();
        assert!(!daemon.delete_by_reference(&mut writes, 'D', change.file_reference));
    }
}

#[cfg(test)]
mod test_unreadable_incoming_directories {
    use std::fs;

    use cli_tools_common::test_support::TempTree;

    use super::*;

    /// A daemon that indexes the tree at `root` as one walked volume, and the id of the volume.
    fn daemon_for(root: &Path) -> (Daemon, i64) {
        let root = root.to_string_lossy().into_owned();
        let mut config = Config::default();
        config.daemon.paths = vec![root.clone()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new_walked(&root, VolumeType::Local))
            .unwrap();
        daemon.database = Some(Arc::new(database));
        daemon.build_path_cache().unwrap();
        (daemon, volume_id)
    }

    fn incoming_tree() -> TempTree {
        let tree = TempTree::new();
        for directory in ["incoming/gone", "incoming/kept"] {
            fs::create_dir_all(tree.path().join(directory)).unwrap();
            fs::write(tree.path().join(directory).join("file.txt"), "text").unwrap();
        }
        tree
    }

    fn is_indexed(daemon: &Daemon, path: &Path) -> bool {
        let database = daemon.database.as_ref().unwrap();
        database.get_file_by_path(&path.to_string_lossy()).unwrap().is_some()
    }

    #[test]
    fn subdirectory_that_is_gone_when_it_is_read_is_skipped() {
        let tree = incoming_tree();
        let (daemon, volume_id) = daemon_for(tree.path());
        let incoming = tree.path().join("incoming");
        let mut writes = daemon.begin_changes();

        let handled = daemon.index_directory_descendants_with(&mut writes, volume_id, &incoming, |directory| {
            if directory.ends_with("gone") {
                fs::remove_dir_all(directory)?;
            }
            fs::read_dir(directory)
        });

        assert!(handled);
        assert!(writes.finish());
        assert!(is_indexed(&daemon, &incoming.join("kept").join("file.txt")));
        assert!(!is_indexed(&daemon, &incoming.join("gone").join("file.txt")));
    }

    #[test]
    fn unreadable_root_of_the_incoming_tree_counts_as_handled() {
        let tree = incoming_tree();
        let (daemon, volume_id) = daemon_for(tree.path());
        let mut writes = daemon.begin_changes();

        assert!(daemon.index_directory_descendants(&mut writes, volume_id, &tree.path().join("missing")));
        assert!(writes.finish());
    }

    #[cfg(unix)]
    #[test]
    fn subdirectory_that_denies_access_requests_no_scan() {
        use std::os::unix::fs::PermissionsExt;

        let tree = incoming_tree();
        let (daemon, _) = daemon_for(tree.path());
        let incoming = tree.path().join("incoming");
        let denied = incoming.join("gone");
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();

        let handled = daemon.apply_change_event(FileChangeEvent::Created(incoming.clone()), None);

        fs::set_permissions(&denied, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(handled);
        assert!(is_indexed(&daemon, &incoming.join("kept").join("file.txt")));
    }
}

#[cfg(test)]
mod test_recovery_backoff {
    use super::*;

    fn start(daemon: &mut Daemon, drive: char) -> Result<bool> {
        daemon.start_usn_monitor_with(drive, "SERIAL", |_| Ok(None))
    }

    fn next_scan(daemon: &Daemon, now: Instant) -> Option<ScanReason> {
        daemon.schedule.next_scan(daemon.scan_conditions(false, now), now)
    }

    #[test]
    fn drive_that_fails_after_its_scan_waits_for_the_next_one() {
        let mut config = Config::default();
        config.daemon.paths = vec!["D:".into()];
        config.daemon.scan_interval_seconds = 3600;
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        database
            .upsert_volume(&IndexedVolume::new("SERIAL".into(), "D:".into(), VolumeType::Ntfs))
            .unwrap();
        daemon.database = Some(Arc::new(database));
        start(&mut daemon, 'D').unwrap();

        daemon.fail_drive('D');
        assert_eq!(next_scan(&daemon, Instant::now()), Some(ScanReason::Recovery));
        daemon.restart_usn_monitors(|_| true, start);
        assert_eq!(next_scan(&daemon, Instant::now()), None);

        daemon.fail_drive('D');
        let now = Instant::now();
        assert_eq!(next_scan(&daemon, now), None);
        assert_eq!(
            next_scan(&daemon, now + Duration::from_secs(60)),
            Some(ScanReason::Recovery)
        );

        daemon.is_paused = true;
        assert_eq!(next_scan(&daemon, now + Duration::from_secs(60)), None);
    }
}

#[cfg(test)]
mod test_returned_roots {
    use std::fs;

    use cli_tools_common::test_support::TempTree;

    use super::*;

    /// A daemon that watches `roots` and no NTFS drive.
    fn watching_daemon(roots: &[&Path]) -> Daemon {
        let mut config = Config::default();
        config.daemon.paths = roots.iter().map(|root| root.to_string_lossy().into_owned()).collect();
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        daemon
            .start_file_watcher(roots.iter().map(|root| root.to_path_buf()).collect())
            .unwrap();
        daemon
    }

    #[tokio::test]
    async fn root_without_a_watch_is_scanned_alone_when_it_is_there() {
        let tree = TempTree::new();
        let healthy = tree.path().join("healthy");
        let missing = tree.path().join("missing");
        fs::create_dir(&healthy).unwrap();
        let mut daemon = watching_daemon(&[&healthy, &missing]);

        assert_eq!(daemon.take_returned_roots(), Vec::<String>::new());

        fs::create_dir(&missing).unwrap();
        let root = missing.to_string_lossy().into_owned();
        assert_eq!(daemon.take_returned_roots(), std::slice::from_ref(&root));

        daemon.schedule.set_unavailable_roots([root.clone()]);
        assert_eq!(daemon.take_returned_roots(), [root], "a root is listed once");

        let paths = daemon.get_non_ntfs_paths();
        daemon.arrange_file_watcher(paths).unwrap();
        assert_eq!(daemon.take_returned_roots(), Vec::<String>::new());
        daemon.stop();
    }

    #[tokio::test]
    async fn replaced_watcher_leaves_its_events_to_a_scan() {
        let tree = TempTree::new();
        let first = tree.path().join("first");
        let second = tree.path().join("second");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        let mut daemon = watching_daemon(&[&first]);
        let (sender, receiver) = mpsc::channel(1);
        sender
            .try_send(FileChangeEvent::Created(first.join("new.txt")))
            .unwrap();
        daemon.watcher_receiver = Some(receiver);

        daemon.arrange_file_watcher(vec![first.clone()]).unwrap();
        assert!(!daemon.scan_conditions(false, Instant::now()).watcher_requests_scan);

        daemon.arrange_file_watcher(vec![first, second]).unwrap();
        assert!(daemon.scan_conditions(false, Instant::now()).watcher_requests_scan);
        daemon.stop();
    }

    #[tokio::test]
    async fn root_that_stays_away_requests_no_scan() {
        let tree = TempTree::new();
        let missing = tree.path().join("missing");
        let mut daemon = watching_daemon(&[&missing]);
        daemon
            .schedule
            .set_unavailable_roots([missing.to_string_lossy().into_owned()]);
        let now = Instant::now() + Duration::from_secs(120);

        assert_eq!(daemon.take_returned_roots(), Vec::<String>::new());
        assert_eq!(daemon.schedule.next_scan(daemon.scan_conditions(false, now), now), None);
        daemon.stop();
    }
}

#[cfg(test)]
mod test_missing_paths_below_a_watched_root {
    use std::fs;

    use cli_tools_common::test_support::TempTree;

    use super::*;

    /// A daemon that watches "root" in `tree` and has indexed "root/directory/file.txt".
    fn daemon_for(tree: &TempTree) -> (Daemon, PathBuf) {
        let root = tree.path().join("root");
        let directory = root.join("directory");
        fs::create_dir_all(&directory).unwrap();
        let root_path = root.to_string_lossy().into_owned();
        let mut config = Config::default();
        config.daemon.paths = vec![root_path.clone()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new_walked(&root_path, VolumeType::Local))
            .unwrap();
        for (path, name, is_directory) in [
            (directory.clone(), "directory", true),
            (directory.join("file.txt"), "file.txt", false),
        ] {
            let path = path.to_string_lossy().into_owned();
            database
                .insert_file(&FileEntry::new(volume_id, name.into(), path, is_directory))
                .unwrap();
        }
        daemon.database = Some(Arc::new(database));
        daemon.build_path_cache().unwrap();
        daemon.file_watcher = Some(FileWatcher::new(vec![root], Vec::new(), 100, true));
        (daemon, directory)
    }

    fn indexed_count(daemon: &Daemon) -> usize {
        daemon.database.as_ref().unwrap().get_all_files().unwrap().len()
    }

    fn events(directory: &Path) -> [FileChangeEvent; 2] {
        [
            FileChangeEvent::Modified(directory.to_path_buf()),
            FileChangeEvent::Renamed {
                from: directory.join("file.txt"),
                to: directory.join("renamed.txt"),
            },
        ]
    }

    #[test]
    fn entries_stay_when_the_root_is_gone_too() {
        let tree = TempTree::new();
        let (daemon, directory) = daemon_for(&tree);
        fs::remove_dir_all(tree.path().join("root")).unwrap();

        for event in events(&directory) {
            assert!(daemon.apply_change_event(event, None));
            assert_eq!(indexed_count(&daemon), 2);
            assert!(daemon.file_watcher.as_ref().unwrap().take_rescan_request());
        }
    }

    #[test]
    fn subtree_is_removed_when_only_the_directory_is_gone() {
        let tree = TempTree::new();
        let (daemon, directory) = daemon_for(&tree);
        fs::remove_dir_all(&directory).unwrap();

        assert!(daemon.apply_change_event(FileChangeEvent::Modified(directory), None));

        assert_eq!(indexed_count(&daemon), 0);
        assert!(!daemon.file_watcher.as_ref().unwrap().take_rescan_request());
    }
}

#[cfg(test)]
mod test_rename_chains_in_one_window {
    use std::fs;

    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::watcher::debounced_renames;

    /// Index entries named by `names`, rename them on disk and in the watcher,
    /// and return the indexed names with the contents that each name has on disk.
    fn names_after(names: &[&str], renames: &[(&str, &str)], is_directory: bool) -> Vec<String> {
        let tree = TempTree::new();
        let root = tree.path().to_string_lossy().into_owned();
        let mut config = Config::default();
        config.daemon.paths = vec![root.clone()];
        let mut daemon = Daemon::new(config, DaemonOptions::default());
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new_walked(&root, VolumeType::Local))
            .unwrap();
        let insert = |path: PathBuf, is_directory: bool| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let entry = FileEntry::new(volume_id, name, path.to_string_lossy().into_owned(), is_directory);
            database.insert_file(&entry).unwrap();
        };
        for name in names {
            let path = tree.path().join(name);
            if is_directory {
                fs::create_dir(&path).unwrap();
                fs::write(path.join(format!("in {name}")), name).unwrap();
                insert(path.join(format!("in {name}")), false);
            } else {
                fs::write(&path, name).unwrap();
            }
            insert(path, is_directory);
        }
        daemon.database = Some(Arc::new(database));
        daemon.build_path_cache().unwrap();

        let paths: Vec<(PathBuf, PathBuf)> = renames
            .iter()
            .map(|(from, to)| (tree.path().join(from), tree.path().join(to)))
            .collect();
        for (from, to) in &paths {
            fs::rename(from, to).unwrap();
        }
        for change in debounced_renames(&paths, &daemon.scope) {
            assert!(daemon.apply_change_event(change, None));
        }

        let mut indexed: Vec<String> = daemon
            .database
            .as_ref()
            .unwrap()
            .get_all_files()
            .unwrap()
            .into_iter()
            .map(|entry| {
                let relative = Path::new(&entry.full_path).strip_prefix(tree.path()).unwrap();
                assert!(tree.path().join(relative).exists(), "{}", relative.display());
                relative.to_string_lossy().replace('\\', "/")
            })
            .collect();
        indexed.sort();
        indexed
    }

    const SWAP: [(&str, &str); 3] = [("a", "tmp"), ("b", "a"), ("tmp", "b")];

    #[test]
    fn swapped_names_both_stay_indexed() {
        assert_eq!(names_after(&["a", "b"], &SWAP, false), ["a", "b"]);
        assert_eq!(names_after(&["a", "b"], &SWAP, true), ["a", "a/in b", "b", "b/in a"]);
    }

    #[test]
    fn rotated_names_stay_indexed() {
        let rotation = [("a", "tmp"), ("b", "b.old"), ("tmp", "b")];

        assert_eq!(names_after(&["a", "b"], &rotation, false), ["b", "b.old"]);
        assert_eq!(
            names_after(&["a", "b"], &rotation, true),
            ["b", "b.old", "b.old/in b", "b/in a"]
        );
    }

    #[test]
    fn cycle_of_three_names_stays_indexed() {
        let cycle = [("a", "tmp"), ("c", "a"), ("b", "c"), ("tmp", "b")];

        assert_eq!(names_after(&["a", "b", "c"], &cycle, false), ["a", "b", "c"]);
        assert_eq!(
            names_after(&["a", "b", "c"], &cycle, true),
            ["a", "a/in c", "b", "b/in a", "c", "c/in b"]
        );
    }

    #[test]
    fn chain_onto_an_unrelated_name_leaves_only_the_last_one() {
        let chain = [("a", "b"), ("b", "c")];

        assert_eq!(names_after(&["a"], &chain, false), ["c"]);
        assert_eq!(names_after(&["a"], &chain, true), ["c", "c/in a"]);
    }
}

#[cfg(all(test, windows))]
mod test_linked_roots {
    use super::*;

    #[test]
    fn linked_root_is_watched_on_a_drive_with_a_journal() {
        let paths = [r"Q:\Link".to_string(), r"Q:\Media".to_string()];
        let resolve = |path: &Path| {
            let is_link = path == Path::new(r"Q:\Link");
            Ok(if is_link {
                r"R:\Target".into()
            } else {
                path.to_path_buf()
            })
        };

        let watched = paths_without_journal_for(&paths, &['Q'], &['Q'], resolve);

        assert_eq!(watched, [PathBuf::from(r"Q:\Link")]);
    }
}

#[cfg(test)]
mod test_followed_directory_move {
    use std::fs;

    use cli_tools_common::test_support::TempTree;

    use super::*;

    #[test]
    fn cached_path_of_a_new_directory_at_the_old_path_stays() {
        let tree = TempTree::new();
        // The journal followed the move from "old" to "new", and then another directory was created at "old".
        let old = tree.path().join("old");
        let new = tree.path().join("new");
        fs::create_dir(&old).unwrap();
        fs::create_dir(&new).unwrap();
        let mut config = Config::default();
        config.daemon.database_path = Some(tree.path().join("filefind.redb"));
        config.daemon.paths = vec![tree.path().to_string_lossy().into_owned()];
        let database = Arc::new(Database::open(&tree.path().join("filefind.redb")).unwrap());
        let volume = IndexedVolume::new_walked(&tree.path().to_string_lossy(), VolumeType::Local);
        let volume_id = database.upsert_volume(&volume).unwrap();
        let mut daemon = Daemon::new(config.clone(), DaemonOptions::default());
        daemon.database = Some(Arc::clone(&database));
        daemon.ipc_state.attach_database(Arc::clone(&database), config);
        let mut keys = Vec::new();
        for (path, mft_reference) in [(&new, 100), (&old, 200)] {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let full_path = path.to_string_lossy().into_owned();
            let entry = FileEntry::new(volume_id, name, full_path.clone(), true);
            database.insert_file(&entry).unwrap();
            let key = DirectoryCacheKey {
                drive_letter: 'C',
                mft_reference,
            };
            daemon.path_cache.insert(key, full_path);
            keys.push(key);
        }
        daemon.reload_memory_index().unwrap();

        index_queue::enqueue(
            &database,
            &[PathChange::moved_directory(old.clone(), new.clone())],
            false,
        )
        .unwrap();
        daemon.apply_queued_path_changes();

        assert_eq!(daemon.path_cache.get(&keys[0]), Some(new.to_string_lossy().as_ref()));
        assert_eq!(daemon.path_cache.get(&keys[1]), Some(old.to_string_lossy().as_ref()));
    }
}

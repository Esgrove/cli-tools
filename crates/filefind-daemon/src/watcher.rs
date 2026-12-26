//! File system watcher for non-NTFS drives.
//!
//! This module provides file system monitoring for drives that don't support MFT/USN Journal access
//! (network drives, FAT32, exFAT, etc.) using the `notify` crate which wraps platform-native file watching APIs.
//!
//! On Windows, this uses `ReadDirectoryChangesW`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
#[cfg(all(test, windows))]
use notify::EventKind;
#[cfg(all(test, windows))]
use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use filefind_common::IndexScope;
#[cfg(test)]
use filefind_common::scope::matches_exclude_rules;
use filefind_common::types::FileChangeEvent;
use filefind_common::walk::{ScanEntry, WalkReport, walk_directory, walk_directory_report};
use filefind_common::{extract_drive_letter, get_persistent_drive_mapping, is_unc_path, normalize_drive_root};

mod pending_events;

use pending_events::PendingEvents;

/// Default debounce duration to coalesce rapid file changes.
const DEFAULT_DEBOUNCE_MS: u64 = 1000;

/// File system watcher for monitoring directories.
pub struct FileWatcher {
    /// The paths being watched.
    watched_paths: Vec<PathBuf>,

    /// Patterns to exclude from watching.
    exclude_patterns: Vec<String>,

    /// Filename glob patterns to exclude from watching.
    exclude_globs: Vec<String>,

    /// Debounce duration in milliseconds.
    debounce_ms: u64,

    /// Whether to watch recursively.
    recursive: bool,

    /// Shutdown flag.
    shutdown: Arc<AtomicBool>,

    /// A watcher error means changes may have been missed.
    rescan_needed: Arc<AtomicBool>,

    /// Number of configured paths successfully registered with the OS watcher.
    registered_watches: Arc<AtomicUsize>,

    /// Underlying OS watcher kept alive so newly available roots can be registered without recreating healthy watches.
    watcher: Arc<Mutex<Option<RecommendedWatcher>>>,

    /// Normalized paths already registered with `watcher`.
    registered_paths: Arc<Mutex<HashSet<PathBuf>>>,
}

impl FileWatcher {
    /// Create a new file watcher.
    #[cfg(test)]
    #[must_use]
    pub fn new(paths: Vec<PathBuf>, exclude_patterns: Vec<String>, debounce_ms: u64, recursive: bool) -> Self {
        Self::with_scope(
            paths,
            IndexScope::new(Vec::new(), exclude_patterns, Vec::new()),
            debounce_ms,
            recursive,
        )
    }

    /// Create a new file watcher with the full shared [`IndexScope`].
    #[must_use]
    pub fn with_scope(paths: Vec<PathBuf>, scope: IndexScope, debounce_ms: u64, recursive: bool) -> Self {
        Self {
            watched_paths: paths.into_iter().map(|path| normalize_drive_root(&path)).collect(),
            exclude_patterns: scope.exclude,
            exclude_globs: scope.exclude_patterns,
            debounce_ms,
            recursive,
            shutdown: Arc::new(AtomicBool::new(false)),
            rescan_needed: Arc::new(AtomicBool::new(false)),
            registered_watches: Arc::new(AtomicUsize::new(0)),
            watcher: Arc::new(Mutex::new(None)),
            registered_paths: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Create a new file watcher for a single path.
    #[cfg(test)]
    #[must_use]
    pub fn for_path(path: PathBuf) -> Self {
        Self {
            watched_paths: vec![path],
            exclude_patterns: Vec::new(),
            exclude_globs: Vec::new(),
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            recursive: true,
            shutdown: Arc::new(AtomicBool::new(false)),
            rescan_needed: Arc::new(AtomicBool::new(false)),
            registered_watches: Arc::new(AtomicUsize::new(0)),
            watcher: Arc::new(Mutex::new(None)),
            registered_paths: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Add a path to watch.
    #[cfg(test)]
    pub fn add_path(&mut self, path: PathBuf) {
        if !self.watched_paths.contains(&path) {
            self.watched_paths.push(path);
        }
    }

    /// Add an exclusion pattern.
    #[cfg(test)]
    pub fn add_exclude_pattern(&mut self, pattern: String) {
        if !self.exclude_patterns.contains(&pattern) {
            self.exclude_patterns.push(pattern);
        }
    }

    /// Start watching for file changes with debouncing.
    ///
    /// Returns a channel receiver for change events and a shutdown handle.
    ///
    /// Events for the same path within `debounce_ms` milliseconds are coalesced into one change.
    /// The old and new names of a rename are paired into one rename change.
    ///
    /// # Errors
    /// Returns an error if the underlying filesystem watcher cannot be created or fails to watch configured paths.
    pub fn start(&self) -> Result<(mpsc::Receiver<FileChangeEvent>, Arc<AtomicBool>)> {
        let (event_tx, event_rx) = mpsc::channel(1000);
        let shutdown = self.shutdown.clone();
        let watched_paths = self.watched_paths.clone();
        let watched_roots: Vec<String> = watched_paths
            .iter()
            .filter_map(|path| path.to_str().map(ToString::to_string))
            .collect();
        let scope = IndexScope::new(watched_roots, self.exclude_patterns.clone(), self.exclude_globs.clone());
        let debounce_ms = self.debounce_ms;
        let recursive = self.recursive;

        // Create a channel for notify events
        let (notify_tx, mut notify_rx) = mpsc::channel(1000);

        // Create the watcher
        let watcher_shutdown = shutdown.clone();
        let rescan_needed = Arc::clone(&self.rescan_needed);
        let mut watcher: RecommendedWatcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
            if watcher_shutdown.load(Ordering::Relaxed) {
                return;
            }

            match res {
                Ok(event) => {
                    if event.need_rescan() {
                        warn!("File watcher reported overflow or rescan flag, requesting reconciliation");
                        rescan_needed.store(true, Ordering::Release);
                    }
                    // Use blocking send since we're in a sync callback
                    if notify_tx.blocking_send(event).is_err() {
                        rescan_needed.store(true, Ordering::Release);
                    }
                }
                Err(error) => {
                    error!("File watcher error: {}", error);
                    rescan_needed.store(true, Ordering::Release);
                }
            }
        })
        .context("Failed to create file watcher")?;

        // Add paths to watch and record which ones actually registered.
        let mut initial_registered = HashSet::new();
        let registered = Self::watch_configured_paths(&mut watcher, &watched_paths, recursive, &mut initial_registered);
        if let Ok(mut paths) = self.registered_paths.lock() {
            *paths = initial_registered;
        }
        if let Ok(mut guard) = self.watcher.lock() {
            *guard = Some(watcher);
        }
        self.registered_watches.store(registered, Ordering::Release);

        // Spawn async task to process events with debouncing
        let process_shutdown = shutdown.clone();
        let watcher_handle = Arc::clone(&self.watcher);
        let debounce_duration = Duration::from_millis(debounce_ms);
        tokio::spawn(async move {
            info!("File watcher started (debounce: {}ms)", debounce_ms);

            let mut pending_events = PendingEvents::new();
            let mut last_flush = std::time::Instant::now();

            while !process_shutdown.load(Ordering::Relaxed) {
                let poll_interval = Duration::from_millis((debounce_ms / 2).clamp(50, 1000));
                match tokio::time::timeout(poll_interval, notify_rx.recv()).await {
                    Ok(Some(event)) => {
                        pending_events.ingest_with_scope(event, &scope, std::time::Instant::now());
                    }
                    Ok(None) => break,
                    Err(_) => { /* Timeout – check for events to flush */ }
                }

                if Self::flush_pending_events(&mut pending_events, &mut last_flush, debounce_duration, &event_tx).await
                    == Err(())
                {
                    break;
                }
            }

            // Flush any remaining pending events on shutdown
            for change in pending_events.take_all() {
                let _ = event_tx.send(change).await;
            }

            if let Ok(mut guard) = watcher_handle.lock() {
                *guard = None;
            }
            info!("File watcher stopped");
        });

        Ok((event_rx, shutdown))
    }

    /// Stop the file watcher.
    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.watcher.lock() {
            *guard = None;
        }
    }

    /// Register any configured paths that were unavailable at startup and are now accessible.
    ///
    /// Existing healthy watches stay registered on the same OS watcher so queued events are never dropped.
    /// Returns the number of newly registered paths.
    pub fn ensure_watches(&self) -> usize {
        let Ok(mut watcher_guard) = self.watcher.lock() else {
            return 0;
        };
        let Some(ref mut watcher) = *watcher_guard else {
            return 0;
        };
        let Ok(mut registered_paths) = self.registered_paths.lock() else {
            return 0;
        };
        let mode = if self.recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };

        let mut added = 0usize;
        for path in &self.watched_paths {
            if registered_paths.contains(path) || !path.exists() {
                continue;
            }
            match watcher.watch(path, mode) {
                Ok(()) => {
                    info!("Watching newly available path: {}", path.display());
                    registered_paths.insert(path.clone());
                    added += 1;
                }
                Err(error) => warn!("Failed to watch path {}: {}", path.display(), error),
            }
        }
        if added > 0 {
            self.registered_watches.store(registered_paths.len(), Ordering::Release);
        }
        added
    }

    /// Return whether any configured watched path has not yet registered with the OS watcher.
    #[must_use]
    pub fn has_unregistered_paths(&self) -> bool {
        self.registered_watch_count() < self.watched_paths.len()
    }

    /// Ask for a scan of the watched paths, since changes may have been missed.
    pub fn request_rescan(&self) {
        self.rescan_needed.store(true, Ordering::Release);
    }

    /// Return whether the watcher reported potentially missed changes since the last check.
    pub fn take_rescan_request(&self) -> bool {
        self.rescan_needed.swap(false, Ordering::AcqRel)
    }

    /// Return the number of configured paths successfully registered with the OS watcher.
    #[must_use]
    pub fn registered_watch_count(&self) -> usize {
        self.registered_watches.load(Ordering::Acquire)
    }

    /// Return whether the watcher watches exactly `paths`, comparing drive roots the way the watcher stores them.
    #[must_use]
    pub fn watches_exactly(&self, paths: &[PathBuf]) -> bool {
        self.watched_paths.len() == paths.len()
            && self
                .watched_paths
                .iter()
                .zip(paths)
                .all(|(watched, path)| *watched == normalize_drive_root(path))
    }

    /// Get the paths being watched.
    #[must_use]
    pub fn watched_paths(&self) -> &[PathBuf] {
        &self.watched_paths
    }

    /// Get the exclusion patterns.
    #[cfg(test)]
    #[must_use]
    pub fn exclude_patterns(&self) -> &[String] {
        &self.exclude_patterns
    }

    /// Check if a path should be excluded based on the exclusion patterns.
    #[cfg(test)]
    fn should_exclude(&self, path: &Path) -> bool {
        let path_str = path.to_string_lossy();
        matches_exclude_rules(&path_str, &self.exclude_patterns)
            || filefind_common::scope::matches_exclude_globs(&path_str, &self.exclude_globs)
    }

    /// Register each configured path with the underlying `notify` watcher and return how many succeeded.
    fn watch_configured_paths(
        watcher: &mut RecommendedWatcher,
        paths: &[PathBuf],
        recursive: bool,
        registered_paths: &mut HashSet<PathBuf>,
    ) -> usize {
        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };

        let mut registered = 0usize;
        for path in paths {
            if path.exists() {
                match watcher.watch(path, mode) {
                    Ok(()) => {
                        info!("Watching path: {}", path.display());
                        registered_paths.insert(path.clone());
                        registered += 1;
                    }
                    Err(error) => warn!("Failed to watch path {}: {}", path.display(), error),
                }
            } else {
                Self::log_inaccessible_path(path);
            }
        }
        registered
    }

    /// Log a descriptive warning for a path that could not be watched.
    ///
    /// Distinguishes between UNC network paths, mapped network drives (including offline persistent mappings),
    /// and regular local paths so the user gets an actionable message instead of a generic "does not exist".
    fn log_inaccessible_path(path: &Path) {
        if is_unc_path(path) {
            warn!(
                "Network path is not reachable (host may be offline), skipping: {}",
                path.display()
            );
            return;
        }

        // Check for a drive-letter path that is a mapped or persistent network drive
        if let Some(drive_letter) = extract_drive_letter(path)
            && let Some(remote_path) = get_persistent_drive_mapping(drive_letter)
        {
            warn!(
                "Mapped network drive is offline ({} -> {}), skipping: {}",
                drive_letter,
                remote_path,
                path.display()
            );
            return;
        }

        warn!("Path does not exist, skipping: {}", path.display());
    }

    /// Send debounced events that have aged past `debounce_duration`.
    ///
    /// Returns `Err(())` when the receiver has been dropped and the caller should stop the event loop.
    async fn flush_pending_events(
        pending_events: &mut PendingEvents,
        last_flush: &mut std::time::Instant,
        debounce_duration: Duration,
        event_tx: &mpsc::Sender<FileChangeEvent>,
    ) -> std::result::Result<(), ()> {
        let now = std::time::Instant::now();
        if now.duration_since(*last_flush) < debounce_duration {
            return Ok(());
        }

        for change in pending_events.take_due(now, debounce_duration) {
            debug!("File change detected (debounced): {}", change);
            if event_tx.send(change).await.is_err() {
                return Err(());
            }
        }

        *last_flush = now;
        Ok(())
    }
}

impl Default for FileWatcher {
    fn default() -> Self {
        Self {
            watched_paths: Vec::new(),
            exclude_patterns: Vec::new(),
            exclude_globs: Vec::new(),
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            recursive: true,
            shutdown: Arc::new(AtomicBool::new(false)),
            rescan_needed: Arc::new(AtomicBool::new(false)),
            registered_watches: Arc::new(AtomicUsize::new(0)),
            watcher: Arc::new(Mutex::new(None)),
            registered_paths: Arc::new(Mutex::new(HashSet::new())),
        }
    }
}

/// Replay captured watcher events through the debouncer the watcher uses, at their captured times.
///
/// `rebase_path` maps each captured path to the path to replay, such as a temporary directory standing in for a share.
/// Returns the changes the watcher would send to the daemon.
#[cfg(all(test, windows))]
pub fn replay_captured_events(
    events: &[crate::test_fixtures::replay::CapturedWatcherEvent],
    scope: &IndexScope,
    debounce: Duration,
    rebase_path: impl Fn(&str) -> PathBuf,
) -> Vec<FileChangeEvent> {
    let start = std::time::Instant::now();
    let mut pending_events = PendingEvents::new();
    let mut changes = Vec::new();
    for captured in events {
        let kind = match captured.kind.as_str() {
            "create" => EventKind::Create(CreateKind::Any),
            "remove" => EventKind::Remove(RemoveKind::Any),
            "rename-from" => EventKind::Modify(ModifyKind::Name(RenameMode::From)),
            "rename-to" => EventKind::Modify(ModifyKind::Name(RenameMode::To)),
            "rename-both" => EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            "rename-any" => EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
            "modify" => EventKind::Modify(ModifyKind::Any),
            "access" => EventKind::Access(notify::event::AccessKind::Any),
            "other" => EventKind::Other,
            _ => EventKind::Any,
        };
        let event = captured
            .paths
            .iter()
            .fold(Event::new(kind), |event, path| event.add_path(rebase_path(path)));
        let now = start + Duration::from_millis(captured.milliseconds);
        pending_events.ingest_with_scope(event, scope, now);
        changes.extend(pending_events.take_due(now, debounce));
    }
    changes.extend(pending_events.take_all());
    changes
}

/// Walk `root` with the shared [`IndexScope`] on the blocking pool, so the walk never stalls a runtime worker.
///
/// # Errors
/// Returns an error if the blocking walk task fails or `root` cannot be read.
pub async fn scan_directory_with_scope(root: &Path, scope: &IndexScope) -> Result<Vec<ScanEntry>> {
    let root = root.to_path_buf();
    let scope = scope.clone();
    tokio::task::spawn_blocking(move || walk_directory(&root, &scope))
        .await
        .context("Directory walk task failed")?
}

/// Scan a directory asynchronously using [`IndexScope`] and report any directories with read errors.
///
/// # Errors
/// Returns an error if the directory root cannot be read or the blocking task fails.
pub async fn scan_directory_report_with_scope(root: &Path, scope: &IndexScope) -> Result<WalkReport> {
    let root = root.to_path_buf();
    let scope = scope.clone();
    tokio::task::spawn_blocking(move || walk_directory_report(&root, &scope))
        .await
        .context("Directory walk task failed")?
}

/// Check if a path matches any of the exclusion patterns.
#[cfg(test)]
pub fn matches_exclude_patterns(path_str: &str, exclude_patterns: &[String]) -> bool {
    matches_exclude_rules(path_str, exclude_patterns)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rename_event_becomes_a_rename_change() {
        let event = Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Name(
            notify::event::RenameMode::Both,
        )))
        .add_path(PathBuf::from("old.txt"))
        .add_path(PathBuf::from("new.txt"));
        let mut pending_events = PendingEvents::new();

        pending_events.ingest(event, &[], std::time::Instant::now());

        let changes = pending_events.take_all();
        let described: Vec<String> = changes.iter().map(ToString::to_string).collect();
        assert_eq!(changes.len(), 1, "unexpected changes: {described:?}");
        assert!(
            matches!(
                changes.first(),
                Some(FileChangeEvent::Renamed { from, to }) if from == Path::new("old.txt") && to == Path::new("new.txt")
            ),
            "unexpected changes: {described:?}"
        );
    }

    #[test]
    fn test_watches_exactly_compares_normalized_drive_roots() {
        let paths = vec![PathBuf::from("X:"), PathBuf::from("Z:\\DATA")];
        let watcher = FileWatcher::with_scope(paths.clone(), IndexScope::default(), 100, true);
        assert!(watcher.watches_exactly(&paths));
        assert!(!watcher.watches_exactly(&paths[..1]));
        assert!(!watcher.watches_exactly(&[PathBuf::from("X:"), PathBuf::from("Y:\\DATA")]));
    }

    #[test]
    fn test_watcher_rescan_request_is_consumed() {
        let watcher = FileWatcher::for_path(PathBuf::from("missing"));
        watcher.rescan_needed.store(true, Ordering::Release);
        assert!(watcher.take_rescan_request());
        assert!(!watcher.take_rescan_request());
    }

    #[test]
    fn test_should_exclude() {
        let watcher = FileWatcher {
            watched_paths: vec![],
            exclude_patterns: vec![
                "*.tmp".to_string(),
                "*\\node_modules\\*".to_string(),
                "Thumbs.db".to_string(),
            ],
            exclude_globs: Vec::new(),
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            recursive: true,
            shutdown: Arc::new(AtomicBool::new(false)),
            rescan_needed: Arc::new(AtomicBool::new(false)),
            registered_watches: Arc::new(AtomicUsize::new(0)),
            watcher: Arc::new(Mutex::new(None)),
            registered_paths: Arc::new(Mutex::new(HashSet::new())),
        };

        assert!(watcher.should_exclude(Path::new("test.tmp")));
        assert!(watcher.should_exclude(Path::new("C:\\project\\node_modules\\pkg")));
        assert!(watcher.should_exclude(Path::new("C:\\photos\\Thumbs.db")));
        assert!(!watcher.should_exclude(Path::new("document.pdf")));
    }

    #[test]
    fn test_should_exclude_suffix_pattern() {
        // Pattern "*pattern" matches paths ending with "pattern"
        let watcher = FileWatcher {
            watched_paths: vec![],
            exclude_patterns: vec!["*.bak".to_string(), "*.tmp".to_string()],
            exclude_globs: Vec::new(),
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            recursive: true,
            shutdown: Arc::new(AtomicBool::new(false)),
            rescan_needed: Arc::new(AtomicBool::new(false)),
            registered_watches: Arc::new(AtomicUsize::new(0)),
            watcher: Arc::new(Mutex::new(None)),
            registered_paths: Arc::new(Mutex::new(HashSet::new())),
        };

        // Should match - ends with .bak
        assert!(watcher.should_exclude(Path::new("file.bak")));
        assert!(watcher.should_exclude(Path::new("C:\\folder\\data.bak")));
        assert!(watcher.should_exclude(Path::new("test.tmp")));

        // Should not match - different extension
        assert!(!watcher.should_exclude(Path::new("file.txt")));
        assert!(!watcher.should_exclude(Path::new("file.bak.txt")));
    }

    #[test]
    fn test_should_exclude_contains_pattern() {
        // Pattern "*pattern*" matches paths containing "pattern"
        let watcher = FileWatcher {
            watched_paths: vec![],
            exclude_patterns: vec!["*cache*".to_string(), "*node_modules*".to_string()],
            exclude_globs: Vec::new(),
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            recursive: true,
            shutdown: Arc::new(AtomicBool::new(false)),
            rescan_needed: Arc::new(AtomicBool::new(false)),
            registered_watches: Arc::new(AtomicUsize::new(0)),
            watcher: Arc::new(Mutex::new(None)),
            registered_paths: Arc::new(Mutex::new(HashSet::new())),
        };

        // Should match - contains "cache"
        assert!(watcher.should_exclude(Path::new("C:\\mycache\\file.txt")));
        assert!(watcher.should_exclude(Path::new("cache_dir")));
        assert!(watcher.should_exclude(Path::new("filecache")));

        // Should match - contains "node_modules"
        assert!(watcher.should_exclude(Path::new("C:\\project\\node_modules\\pkg")));

        // Should not match
        assert!(!watcher.should_exclude(Path::new("C:\\important\\file.txt")));
    }

    #[test]
    fn test_should_exclude_whole_component_pattern() {
        // Pattern without wildcards matches whole path components only
        let watcher = FileWatcher {
            watched_paths: vec![],
            exclude_patterns: vec!["Thumbs.db".to_string(), ".git".to_string()],
            exclude_globs: Vec::new(),
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            recursive: true,
            shutdown: Arc::new(AtomicBool::new(false)),
            rescan_needed: Arc::new(AtomicBool::new(false)),
            registered_watches: Arc::new(AtomicUsize::new(0)),
            watcher: Arc::new(Mutex::new(None)),
            registered_paths: Arc::new(Mutex::new(HashSet::new())),
        };

        assert!(watcher.should_exclude(Path::new("Thumbs.db")));
        assert!(watcher.should_exclude(Path::new("C:\\photos\\Thumbs.db")));
        assert!(watcher.should_exclude(Path::new("C:\\project\\.git\\config")));
        assert!(watcher.should_exclude(Path::new("thumbs.db")));

        assert!(!watcher.should_exclude(Path::new("file.txt")));
        assert!(!watcher.should_exclude(Path::new("C:\\project\\.gitignore")));
        assert!(!watcher.should_exclude(Path::new("C:\\photos\\OldThumbs.db")));
    }

    #[test]
    fn test_should_exclude_empty_patterns() {
        let watcher = FileWatcher {
            watched_paths: vec![],
            exclude_patterns: vec![],
            exclude_globs: Vec::new(),
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            recursive: true,
            shutdown: Arc::new(AtomicBool::new(false)),
            rescan_needed: Arc::new(AtomicBool::new(false)),
            registered_watches: Arc::new(AtomicUsize::new(0)),
            watcher: Arc::new(Mutex::new(None)),
            registered_paths: Arc::new(Mutex::new(HashSet::new())),
        };

        // With no patterns, nothing should be excluded
        assert!(!watcher.should_exclude(Path::new("any_file.txt")));
        assert!(!watcher.should_exclude(Path::new("C:\\Windows\\System32")));
        assert!(!watcher.should_exclude(Path::new(".hidden")));
    }

    #[test]
    fn test_should_exclude_multiple_patterns_first_match_wins() {
        let watcher = FileWatcher {
            watched_paths: vec![],
            exclude_patterns: vec!["*.log".to_string(), "*temp*".to_string(), "secret.txt".to_string()],
            exclude_globs: Vec::new(),
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            recursive: true,
            shutdown: Arc::new(AtomicBool::new(false)),
            rescan_needed: Arc::new(AtomicBool::new(false)),
            registered_watches: Arc::new(AtomicUsize::new(0)),
            watcher: Arc::new(Mutex::new(None)),
            registered_paths: Arc::new(Mutex::new(HashSet::new())),
        };

        // Each pattern can independently match
        assert!(watcher.should_exclude(Path::new("app.log")));
        assert!(watcher.should_exclude(Path::new("C:\\temp\\file.txt")));
        assert!(watcher.should_exclude(Path::new("secret.txt")));

        // None match
        assert!(!watcher.should_exclude(Path::new("important.txt")));
    }

    #[test]
    fn test_file_watcher_new() {
        let watcher = FileWatcher::new(
            vec![PathBuf::from("C:\\Test1"), PathBuf::from("D:\\Test2")],
            vec!["*.bak".to_string()],
            200,
            true,
        );

        assert_eq!(watcher.watched_paths().len(), 2);
        assert_eq!(watcher.exclude_patterns().len(), 1);
        assert!(!watcher.shutdown.load(Ordering::Relaxed));
    }

    #[test]
    fn test_file_watcher_for_path() {
        let path = PathBuf::from("C:\\SinglePath");
        let watcher = FileWatcher::for_path(path.clone());

        assert_eq!(watcher.watched_paths().len(), 1);
        assert_eq!(watcher.watched_paths()[0], path);
        assert_eq!(watcher.exclude_patterns(), [] as [String; 0]);
    }

    #[test]
    fn test_file_watcher_add_path() {
        let mut watcher = FileWatcher::new(vec![], vec![], DEFAULT_DEBOUNCE_MS, true);

        watcher.add_path(PathBuf::from("C:\\Path1"));
        assert_eq!(watcher.watched_paths.len(), 1);

        watcher.add_path(PathBuf::from("D:\\Path2"));
        assert_eq!(watcher.watched_paths.len(), 2);

        // Adding duplicate path should not increase count
        watcher.add_path(PathBuf::from("C:\\Path1"));
        assert_eq!(watcher.watched_paths.len(), 2);
    }

    #[test]
    fn test_file_watcher_add_exclude_pattern() {
        let mut watcher = FileWatcher::new(vec![], vec![], DEFAULT_DEBOUNCE_MS, true);

        watcher.add_exclude_pattern("*.tmp".to_string());
        assert_eq!(watcher.exclude_patterns.len(), 1);

        watcher.add_exclude_pattern("*.bak".to_string());
        assert_eq!(watcher.exclude_patterns.len(), 2);

        // Adding duplicate pattern should not increase count
        watcher.add_exclude_pattern("*.tmp".to_string());
        assert_eq!(watcher.exclude_patterns.len(), 2);
    }

    #[test]
    fn test_file_watcher_watched_paths() {
        let watcher = FileWatcher::new(
            vec![PathBuf::from("C:\\A"), PathBuf::from("D:\\B")],
            vec![],
            DEFAULT_DEBOUNCE_MS,
            true,
        );
        let paths = watcher.watched_paths();

        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&PathBuf::from("C:\\A")));
        assert!(paths.contains(&PathBuf::from("D:\\B")));
    }

    #[test]
    fn test_file_watcher_stop() {
        let watcher = FileWatcher::new(vec![], vec![], DEFAULT_DEBOUNCE_MS, true);

        assert!(!watcher.shutdown.load(Ordering::Relaxed));

        watcher.stop();

        assert!(watcher.shutdown.load(Ordering::Relaxed));
    }

    #[test]
    fn test_should_exclude_is_case_insensitive() {
        let watcher = FileWatcher {
            watched_paths: vec![],
            exclude_patterns: vec!["*.TMP".to_string(), "README.md".to_string()],
            exclude_globs: Vec::new(),
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            recursive: true,
            shutdown: Arc::new(AtomicBool::new(false)),
            rescan_needed: Arc::new(AtomicBool::new(false)),
            registered_watches: Arc::new(AtomicUsize::new(0)),
            watcher: Arc::new(Mutex::new(None)),
            registered_paths: Arc::new(Mutex::new(HashSet::new())),
        };

        assert!(watcher.should_exclude(Path::new("file.TMP")));
        assert!(watcher.should_exclude(Path::new("README.md")));
        assert!(watcher.should_exclude(Path::new("file.tmp")));
        assert!(watcher.should_exclude(Path::new("readme.md")));
        assert!(watcher.should_exclude(Path::new("README.MD")));
    }

    #[test]
    fn test_matches_exclude_patterns_suffix() {
        let patterns = vec!["*.tmp".to_string(), "*.log".to_string()];

        assert!(matches_exclude_patterns("file.tmp", &patterns));
        assert!(matches_exclude_patterns("C:\\Users\\test.log", &patterns));
        assert!(!matches_exclude_patterns("file.txt", &patterns));
    }

    #[test]
    fn test_matches_exclude_patterns_prefix() {
        let patterns = vec!["temp*".to_string()];

        assert!(matches_exclude_patterns("temp_file.txt", &patterns));
        assert!(matches_exclude_patterns("temporary", &patterns));
        assert!(!matches_exclude_patterns("file_temp.txt", &patterns));
    }

    #[test]
    fn test_matches_exclude_patterns_contains() {
        let patterns = vec!["*cache*".to_string()];

        assert!(matches_exclude_patterns("my_cache_dir", &patterns));
        assert!(matches_exclude_patterns("C:\\cache\\file.txt", &patterns));
        assert!(!matches_exclude_patterns("file.txt", &patterns));
    }

    #[test]
    fn test_matches_exclude_patterns_whole_component() {
        let patterns = vec!["node_modules".to_string()];

        assert!(matches_exclude_patterns("C:\\project\\node_modules\\pkg", &patterns));
        assert!(matches_exclude_patterns("node_modules", &patterns));
        assert!(!matches_exclude_patterns("C:\\project\\modules", &patterns));
        assert!(!matches_exclude_patterns(
            "C:\\project\\my_node_modules_backup",
            &patterns
        ));
    }

    #[test]
    fn test_matches_exclude_patterns_does_not_match_inside_file_names() {
        let patterns = vec!["Epic".to_string(), "GOG".to_string(), "Rockstar".to_string()];

        assert!(matches_exclude_patterns(
            "D:\\Games\\Epic\\Fortnite\\game.exe",
            &patterns
        ));
        assert!(matches_exclude_patterns("D:\\GOG", &patterns));
        assert!(matches_exclude_patterns("D:\\games\\rockstar\\gta.exe", &patterns));

        assert!(!matches_exclude_patterns(
            "Z:\\Data\\Holiday.TheEpicJourney.Part.One.1080p.mp4",
            &patterns
        ));
        assert!(!matches_exclude_patterns(
            "X:\\Videos\\Epic.Sample.Clip.1080p.mp4",
            &patterns
        ));
        assert!(!matches_exclude_patterns(
            "X:\\Videos\\Epic Games Trailer\\clip.mp4",
            &patterns
        ));
        assert!(!matches_exclude_patterns("X:\\Music\\Rockstar.Remix.mp3", &patterns));
    }

    #[test]
    fn test_matches_exclude_patterns_multi_component() {
        let patterns = vec!["C:\\Windows".to_string(), "Vortex Mods\\cache".to_string()];

        assert!(matches_exclude_patterns("C:\\Windows", &patterns));
        assert!(matches_exclude_patterns("C:\\Windows\\System32\\cmd.exe", &patterns));
        assert!(matches_exclude_patterns("c:/windows/system32", &patterns));
        assert!(matches_exclude_patterns(
            "D:\\Games\\Vortex Mods\\cache\\file.bin",
            &patterns
        ));

        assert!(!matches_exclude_patterns("C:\\WindowsApps\\app.exe", &patterns));
        assert!(!matches_exclude_patterns("D:\\Windows\\file.txt", &patterns));
        assert!(!matches_exclude_patterns(
            "D:\\Games\\Vortex Mods\\mods\\file.bin",
            &patterns
        ));
    }

    #[test]
    fn test_matches_exclude_patterns_trailing_separator_and_unc() {
        let patterns = vec!["\\\\server\\share\\".to_string(), "#Recycle\\".to_string()];

        assert!(matches_exclude_patterns("\\\\server\\share\\docs\\file.txt", &patterns));
        assert!(matches_exclude_patterns("X:\\#Recycle\\Videos\\file.mp4", &patterns));
        assert!(!matches_exclude_patterns("\\\\server\\shared\\file.txt", &patterns));
    }

    #[test]
    fn test_matches_exclude_patterns_lone_wildcard_matches_everything() {
        let patterns = vec!["*".to_string()];

        assert!(matches_exclude_patterns("C:\\anything.txt", &patterns));
    }

    #[test]
    fn test_matches_exclude_patterns_double_wildcard_matches_everything() {
        let patterns = vec!["**".to_string()];

        assert!(matches_exclude_patterns("C:\\anything.txt", &patterns));
        assert!(matches_exclude_patterns("", &patterns));
    }

    #[test]
    fn test_matches_exclude_patterns_contains_non_ascii() {
        let patterns = vec!["*äöü*".to_string(), "*日本*".to_string()];

        assert!(matches_exclude_patterns("C:\\Daten\\ÄÖÜ\\file.txt", &patterns));
        assert!(matches_exclude_patterns("C:\\日本語\\file.txt", &patterns));
        assert!(!matches_exclude_patterns("C:\\Daten\\aou\\file.txt", &patterns));
    }

    #[test]
    fn test_matches_exclude_patterns_non_ascii_prefix_and_suffix() {
        let patterns = vec!["*.été".to_string(), "日本*".to_string()];

        assert!(matches_exclude_patterns("C:\\photos\\vacances.ÉTÉ", &patterns));
        assert!(matches_exclude_patterns("日本語\\file.txt", &patterns));
        assert!(!matches_exclude_patterns("C:\\日本\\file.txt", &patterns));
    }

    #[test]
    fn test_matches_exclude_patterns_empty() {
        let patterns: Vec<String> = vec![];

        assert!(!matches_exclude_patterns("any_file.txt", &patterns));
        assert!(!matches_exclude_patterns("", &patterns));
    }
}

#[cfg(test)]
mod test_watcher_renames {
    use std::time::{Duration, Instant};

    use super::*;

    /// Collect debounced changes until `satisfied` returns true or the deadline passes.
    async fn collect_changes_until(
        receiver: &mut mpsc::Receiver<FileChangeEvent>,
        satisfied: impl Fn(&[FileChangeEvent]) -> bool,
    ) -> Vec<FileChangeEvent> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut changes = Vec::new();
        while !satisfied(&changes) && Instant::now() < deadline {
            if let Ok(Some(change)) = tokio::time::timeout(Duration::from_millis(200), receiver.recv()).await {
                changes.push(change);
            }
        }
        changes
    }

    #[tokio::test]
    async fn native_rename_events_become_rename_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        std::fs::write(root.join("old.txt"), "contents").unwrap();
        std::fs::create_dir(root.join("old dir")).unwrap();
        std::fs::write(root.join("old dir").join("inside.txt"), "inside").unwrap();
        let watcher = FileWatcher::new(vec![root.clone()], Vec::new(), 100, true);
        let (mut receiver, _shutdown) = watcher.start().unwrap();
        // Give the platform watcher a moment to arm and drain any setup events.
        tokio::time::sleep(Duration::from_millis(500)).await;
        while receiver.try_recv().is_ok() {}

        std::fs::rename(root.join("old.txt"), root.join("new.txt")).unwrap();
        std::fs::rename(root.join("old dir"), root.join("new dir")).unwrap();

        let observed = |changes: &[FileChangeEvent], from: &str, to: &str| {
            let paired = changes.iter().any(|change| {
                matches!(change, FileChangeEvent::Renamed { from: old, to: new }
                    if old == &root.join(from) && new == &root.join(to))
            });
            let split_on_macos = cfg!(target_os = "macos")
                && changes
                    .iter()
                    .any(|change| matches!(change, FileChangeEvent::Created(path) if path == &root.join(to)))
                && changes
                    .iter()
                    .any(|change| matches!(change, FileChangeEvent::Deleted(path) if path == &root.join(from)));
            paired || split_on_macos
        };

        let changes = collect_changes_until(&mut receiver, |changes| {
            observed(changes, "old.txt", "new.txt") && observed(changes, "old dir", "new dir")
        })
        .await;
        watcher.stop();
        let described: Vec<String> = changes.iter().map(ToString::to_string).collect();
        for (from, to) in [("old.txt", "new.txt"), ("old dir", "new dir")] {
            assert!(
                observed(&changes, from, to),
                "{from} -> {to} was not reported as a rename: {described:?}"
            );
        }
    }
}

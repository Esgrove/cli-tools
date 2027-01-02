//! File scanning and indexing functionality.
//!
//! This module provides functions for scanning file systems and indexing files into the database.
//! It supports multiple scanning strategies:
//! - MFT scanning for NTFS volumes (fast)
//! - Directory walking for non-NTFS volumes (fallback)
//!
//! Scans support two modes:
//! - **Normal/Incremental** (default): Scans drives and UPSERTs entries, then cleans up stale entries.
//!   For NTFS volumes, uses USN journal to efficiently identify deleted/renamed files.
//!   For non-NTFS, runs pruning after scan.
//! - **Clean/Force** (with `--force` flag): Deletes all existing entries for a volume before inserting new ones.
//!   Use when you want a complete rebuild.
//!
//! Clean scan is automatically used when the database is new or empty.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use cli_tools_common::{format_number, without_verbatim_prefix};
use filefind_common::IndexScope;
use filefind_common::scope::is_path_within_root;
use filefind_common::types::{IndexedVolume, VolumeType};
use filefind_common::walk::WalkReport;
use filefind_common::{
    Config, Database, FileEntry, PathType, classify_path, extract_drive_letter, get_persistent_drive_mapping,
    is_network_path, is_unc_path,
};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tracing::{debug, info, warn};

use crate::mft::{MftScanner, detect_ntfs_volumes};
use crate::pruner::prune_multiple_volumes;
use crate::usn::{UsnChange, UsnMonitor};
use crate::watcher::{scan_directory_report_with_scope, scan_directory_with_scope};

/// Progress stage logged when a root's scan finishes.
const SCANNED: &str = "Scanned";

/// Progress stage logged when a root's entries are written to the index.
const INDEXED: &str = "Indexed";

/// Outcome of scanning all configured roots, distinguishing unavailable roots from failed scan tasks.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ConfiguredScanOutcome {
    /// Total number of entries indexed across all successful roots.
    pub total_entries: usize,
    /// Configured roots that could not be accessed when the scan started.
    pub inaccessible_paths: Vec<String>,
    /// Number of accessible scan tasks that failed.
    pub failed_tasks: usize,
}

/// Output of a synchronous NTFS MFT scan before database ingestion.
struct NtfsScanOutput {
    /// Volume metadata read from the NTFS volume.
    volume_info: IndexedVolume,
    /// Indexed entries collected from the MFT.
    entries: Vec<FileEntry>,
    /// Current USN journal position when available.
    current_usn: Option<i64>,
}

/// Configured scan paths grouped by the scanning strategy each path requires.
struct CategorizedPaths {
    /// Drive letters of whole NTFS drives, scanned through the MFT.
    ntfs_drive_roots: Vec<char>,
    /// Local directories on NTFS drives, grouped by drive letter for filtered MFT scans.
    local_paths_by_drive: HashMap<char, Vec<String>>,
    /// Mapped network drives, scanned with directory walking since a share has no readable MFT.
    mapped_network_drives: Vec<PathBuf>,
    /// UNC network paths, scanned with directory walking.
    unc_paths: Vec<PathBuf>,
    /// Local directories that the MFT of their drive does not list under their own path.
    /// They have no drive letter (Unix paths), or are linked as told by [`is_linked_directory`].
    plain_directories: Vec<PathBuf>,
    /// Configured paths that could not be accessed during categorization.
    inaccessible_paths: Vec<String>,
}

/// Per-drive coverage metadata derived from categorized configured roots before spawning scan tasks.
struct DriveCoverageContext {
    /// Drives that have at least one configured root that this scan does not read.
    uncovered_drives: HashSet<char>,
    /// Drives being scanned as whole drive roots.
    full_drive_roots: HashSet<char>,
    /// Accessible local subdirectories grouped by drive letter.
    covered_local_paths_by_drive: HashMap<char, Vec<String>>,
}

/// Portion of an indexed volume that one scan result covers.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ScanCoverage {
    /// Complete configured coverage of the volume, owning volume-wide reconciliation and USN bookmark updates.
    VolumeComplete,
    /// Coverage limited to specific component-bounded subtrees on the volume.
    ///
    /// Reconciles only those subtrees without running volume-wide stale eviction or advancing the drive-wide bookmark.
    Subtrees(Vec<String>),
}

/// Categorized paths for scanning.
/// Result from a scan operation.
enum ScanResult {
    /// Successful scan with volume info and entries.
    Success {
        label: String,
        volume_info: IndexedVolume,
        entries: Vec<FileEntry>,
        elapsed: Duration,
        /// Current USN for NTFS volumes (to store after scan).
        current_usn: Option<i64>,
    },
    /// Scan failed.
    Failed { label: String, error: String },
}

impl ConfiguredScanOutcome {
    /// Whether any configured root was inaccessible or any scan task failed.
    #[must_use]
    pub const fn has_failures(&self) -> bool {
        !self.inaccessible_paths.is_empty() || self.failed_tasks > 0
    }

    /// Whether any accessible scan task failed.
    #[must_use]
    pub const fn has_task_failures(&self) -> bool {
        self.failed_tasks > 0
    }
}

impl CategorizedPaths {
    /// Total number of scan tasks.
    fn task_count(&self) -> usize {
        self.ntfs_drive_roots.len()
            + self.local_paths_by_drive.len()
            + self.mapped_network_drives.len()
            + self.unc_paths.len()
            + self.plain_directories.len()
    }
}

impl DriveCoverageContext {
    /// Build drive coverage metadata from categorized roots before spawning scan tasks.
    ///
    /// `other_roots` are the configured roots that were not chosen for the scan.
    fn from_categorized(categorized: &CategorizedPaths, other_roots: &[String]) -> Self {
        Self {
            uncovered_drives: categorized
                .inaccessible_paths
                .iter()
                .chain(other_roots)
                .filter_map(|path| extract_drive_letter(Path::new(path)))
                .collect(),
            full_drive_roots: categorized.ntfs_drive_roots.iter().copied().collect(),
            covered_local_paths_by_drive: categorized.local_paths_by_drive.clone(),
        }
    }

    /// Determine whether a configured scan result covers every configured root on its volume.
    fn coverage_for(&self, result: &ScanResult, partial: bool) -> ScanCoverage {
        let ScanResult::Success { volume_info, .. } = result else {
            return ScanCoverage::VolumeComplete;
        };
        if volume_info.volume_type != VolumeType::Ntfs {
            return ScanCoverage::VolumeComplete;
        }
        let Some(drive_letter) = extract_drive_letter(Path::new(&volume_info.mount_point)) else {
            return ScanCoverage::VolumeComplete;
        };
        if self.full_drive_roots.contains(&drive_letter) {
            return ScanCoverage::VolumeComplete;
        }
        if (partial || self.uncovered_drives.contains(&drive_letter))
            && let Some(paths) = self.covered_local_paths_by_drive.get(&drive_letter)
        {
            return ScanCoverage::Subtrees(paths.clone());
        }
        ScanCoverage::VolumeComplete
    }
}

/// Run a one-time scan.
///
/// If a path is provided, scans that specific path.
/// Otherwise, scans all configured paths or auto-detects NTFS volumes.
///
/// ## Scan Modes
///
/// - **Normal mode** (default):
///   Scans and UPSERTs entries,
///   then cleans up stale entries using USN journal (NTFS) or pruning (non-NTFS).
/// - **Clean mode** (`force_clean_scan`): Deletes all existing entries before inserting.
///   Used for complete rebuilds.
///
/// Clean scan is automatically used when the database is new or empty.
///
/// # Errors
/// Returns an error if opening the database or scanning any target path fails.
pub async fn run_scan(path: Option<PathBuf>, config: &Config) -> Result<()> {
    let database_path = config.database_path();

    // Create parent directory if needed
    if let Some(parent) = database_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut database = Database::open(&database_path)?;
    debug!("Database: {}", database_path.display());

    if let Some(ref scan_path) = path {
        // Scan a specific path provided via command line
        scan_single_path(&mut database, scan_path, config).await?;
    } else {
        // Scan all configured paths or auto-detect NTFS volumes
        scan_configured_paths(&mut database, config).await?;
    }

    Ok(())
}

/// Run a configured scan for the daemon and return a structured outcome
/// so unavailable roots can be retried without stalling live updates on healthy roots.
///
/// # Errors
/// Returns an error if the database cannot be opened or if no configured root is accessible.
pub async fn run_configured_scan(config: &Config) -> Result<ConfiguredScanOutcome> {
    let database_path = config.database_path();
    if let Some(parent) = database_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut database = Database::open(&database_path)?;
    debug!("Database: {}", database_path.display());
    scan_configured_paths_outcome(&mut database, config, None).await
}

/// Run a scan of only `roots`, each of them spelled as in the configured paths,
/// so a root that came back is indexed without reading the others again.
///
/// A volume that also holds other configured roots keeps their entries, its USN bookmark, and its last scan time.
///
/// # Errors
/// Returns an error if a root is not configured, the database cannot be opened, or no root is accessible.
pub async fn run_scan_of_roots(config: &Config, roots: &[String]) -> Result<ConfiguredScanOutcome> {
    let mut database = Database::open(&config.database_path())?;
    scan_configured_paths_outcome(&mut database, config, Some(roots)).await
}

/// Scan a single path, automatically detecting the appropriate scanning strategy.
///
/// # Arguments
/// * `database` - Database to store entries in
/// * `scan_path` - Path to scan
/// * `config` - Configuration settings
///
/// # Errors
/// Returns an error if `scan_path` is inaccessible or scanning or indexing it fails.
pub async fn scan_single_path(database: &mut Database, scan_path: &Path, config: &Config) -> Result<()> {
    let clean_scan = should_clean_scan(database, config)?;

    debug!("Scanning: {}", scan_path.display());

    if !is_path_accessible(scan_path) {
        if is_drive_letter_path(scan_path) {
            anyhow::bail!(
                "Path not accessible: {} (if this is a mapped network drive, try using a UNC path instead)",
                scan_path.display()
            );
        }
        anyhow::bail!("Path not accessible: {}", scan_path.display());
    }

    let start_time = Instant::now();
    let path_type = classify_path(scan_path);
    debug!("Detected path type: {}", path_type);

    let scope = IndexScope::new(
        vec![scan_path.to_string_lossy().into_owned()],
        config.daemon.exclude.clone(),
        config.daemon.exclude_patterns.clone(),
    );

    let count = match path_type {
        PathType::NtfsDriveRoot => {
            // Use MFT scanner for NTFS root drives (no filtering needed)
            let drive_letter = extract_drive_letter(scan_path).expect("NtfsDriveRoot should have a drive letter");

            debug!("Using MFT scanner for NTFS drive root");
            try_mft_with_fallback(database, drive_letter, &[], scan_path, &scope, clean_scan).await?
        }
        PathType::LocalDirectory => {
            // Use MFT scanner with path filter for local directories.
            // Paths without a drive letter (Unix) and linked directories use directory walking instead.
            if let Some(drive_letter) = extract_drive_letter(scan_path)
                && !is_linked_directory(scan_path, resolve_directory)
            {
                let path_filter = scan_path.to_string_lossy().into_owned();
                debug!("Using MFT scanner with path filter: {}", path_filter);
                try_mft_with_fallback(database, drive_letter, &[path_filter], scan_path, &scope, clean_scan).await?
            } else {
                debug!("Using directory scanner for local directory that the MFT does not list");
                scan_directory_to_db_with_scope(database, scan_path, &scope, clean_scan).await?
            }
        }
        PathType::MappedNetworkDrive => {
            // A share has no readable MFT, even when its server reports NTFS.
            debug!("Using directory scanner for mapped network drive");
            scan_directory_to_db_with_scope(database, scan_path, &scope, clean_scan).await?
        }
        PathType::UncPath => {
            // Use directory scanner for UNC paths (no drive letter for MFT)
            debug!("Using directory scanner for UNC path");
            scan_directory_to_db_with_scope(database, scan_path, &scope, clean_scan).await?
        }
    };

    let elapsed = start_time.elapsed();
    info!(
        "Indexed {} entries in {:.2}s",
        format_number(count as u64),
        elapsed.as_secs_f64()
    );

    Ok(())
}

/// Validate that `config` names at least one usable index root for the current platform.
///
/// On Unix, `[daemon].paths` must contain explicit absolute directories.
/// On Windows, an empty list falls back to detected local NTFS volumes.
///
/// # Errors
/// Returns an actionable error naming the config file path when no usable root is configured.
pub fn validate_configured_roots(config: &Config) -> Result<()> {
    let config_path = Config::expected_config_path();

    #[cfg(not(windows))]
    {
        if config.daemon.paths.is_empty() {
            anyhow::bail!(
                "No index paths configured.\n\
                 Add one or more absolute directories to [daemon].paths in {}, for example:\n\
                 \n\
                 [daemon]\n\
                 paths = [\"/Users/you/Documents\", \"/Volumes/Media\"]\n\
                 \n\
                 Or scan one directory directly with: filefindd scan /path/to/directory",
                config_path.display()
            );
        }

        let relative_paths: Vec<&str> = config
            .daemon
            .paths
            .iter()
            .filter(|entry| !Path::new(entry).is_absolute())
            .map(String::as_str)
            .collect();
        if !relative_paths.is_empty() {
            anyhow::bail!(
                "Configured [daemon].paths in {} must use absolute directories on Unix: {}",
                config_path.display(),
                relative_paths.join(", ")
            );
        }
    }

    if collect_paths_to_scan(config).is_none() {
        anyhow::bail!(
            "No accessible index paths found. Check [daemon].paths in {}",
            config_path.display()
        );
    }

    Ok(())
}

/// Scan all configured paths, or auto-detect NTFS volumes if none are configured.
///
/// # Arguments
/// * `database` - Database to store entries in
/// * `config` - Configuration settings
///
/// # Errors
/// Returns an error if any configured path is inaccessible or fails to scan.
pub async fn scan_configured_paths(database: &mut Database, config: &Config) -> Result<()> {
    let outcome = scan_configured_paths_outcome(database, config, None).await?;
    let failed_paths = outcome.inaccessible_paths.len() + outcome.failed_tasks;
    if failed_paths > 0 {
        anyhow::bail!("{failed_paths} scan path(s) failed; other paths were indexed");
    }
    Ok(())
}

/// Scan an NTFS volume using the MFT scanner with path filtering.
///
/// If `path_filters` is empty, indexes the entire drive.
/// Otherwise, only indexes files under the specified paths.
#[cfg(all(test, windows))]
pub fn scan_ntfs_volume_filtered(
    database: &mut Database,
    drive_letter: char,
    path_filters: &[String],
) -> Result<usize> {
    let start = Instant::now();
    let scope = IndexScope::new(path_filters.to_vec(), Vec::new(), Vec::new());
    let output = scan_ntfs_volume_sync(drive_letter, path_filters, &scope)?;
    apply_mft_scan_output(
        database,
        output,
        format!("{drive_letter}:"),
        start.elapsed(),
        &scope,
        false,
        read_stale_references_usn,
    )
}

/// Scan a directory and insert entries into the database.
///
/// # Arguments
/// * `database` - Database to store entries in
/// * `path` - Directory path to scan
/// * `exclude_patterns` - Patterns to exclude from scanning
/// * `clean_scan` - If true, deletes existing entries before inserting new ones
#[cfg(test)]
pub async fn scan_directory_to_db(
    database: &mut Database,
    path: &Path,
    exclude_patterns: &[String],
    clean_scan: bool,
) -> Result<usize> {
    let scope = IndexScope::new(
        vec![path.to_string_lossy().into_owned()],
        exclude_patterns.to_vec(),
        Vec::new(),
    );
    scan_directory_to_db_with_scope(database, path, &scope, clean_scan).await
}

/// Find deleted MFT references that were not subsequently recreated or renamed.
#[cfg(test)]
pub fn deleted_references(changes: &[UsnChange]) -> Vec<u64> {
    let mut deleted = HashSet::new();
    for change in changes {
        if change.is_delete() {
            deleted.insert(change.file_reference);
        } else if change.is_create() || change.is_rename_new() {
            deleted.remove(&change.file_reference);
        }
    }
    deleted.into_iter().collect()
}

/// Check if a path is accessible.
///
/// This function handles the case where `Path::exists()` returns false for mapped network drives
/// when running in an elevated process.
/// On Windows, network drive mappings are per-session and per-elevation level,
/// so an admin process won't see drives mapped in the non-elevated user session.
///
/// For drive letter paths, we attempt to read the directory to verify accessibility
/// rather than relying solely on `exists()`.
pub fn is_path_accessible(path: &Path) -> bool {
    // First try the simple exists check
    if path.exists() {
        return true;
    }

    // For drive letter paths, try to actually access the drive
    // This can succeed even when exists() returns false for network drives
    if is_drive_letter_path(path) {
        // Normalize to root if it's just "X:" without trailing backslash
        let root_path = if path.to_string_lossy().len() == 2 {
            PathBuf::from(format!("{}\\", path.display()))
        } else {
            path.to_path_buf()
        };

        // Try to read the directory - this is more reliable than exists()
        if std::fs::read_dir(&root_path).is_ok() {
            return true;
        }
    }

    false
}

/// Whether the local directory `path` on a drive is reached through a junction, a symbolic link, a mount point,
/// or a short name, so the MFT of the drive lists its content under another path or not at all.
///
/// `resolve` returns the path that the content is stored under.
/// A directory that cannot be resolved counts as a plain one.
pub fn is_linked_directory(path: &Path, resolve: impl Fn(&Path) -> std::io::Result<PathBuf>) -> bool {
    // Equal for every spelling of the same names.
    let folded = |path: &Path| PathBuf::from(path.to_string_lossy().replace('/', "\\").to_lowercase());

    extract_drive_letter(path).is_some()
        && classify_path(path) == PathType::LocalDirectory
        && resolve(path).is_ok_and(|resolved| folded(&without_verbatim_prefix(&resolved)) != folded(path))
}

/// The path that the content of a directory is stored under.
pub fn resolve_directory(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path)
}

/// Scan all configured paths or auto-detected NTFS volumes and report unavailable roots separately from task failures.
///
/// With `chosen_roots` only those of the configured paths are scanned.
async fn scan_configured_paths_outcome(
    database: &mut Database,
    config: &Config,
    chosen_roots: Option<&[String]>,
) -> Result<ConfiguredScanOutcome> {
    let (categorized, coverage_context) = select_roots(config, chosen_roots)?;
    let clean_scan = should_clean_scan(database, config)?;
    let total_start = Instant::now();

    let inaccessible_paths = categorized.inaccessible_paths.clone();

    let total_tasks = categorized.task_count();
    if total_tasks == 1 {
        info!("Scanning 1 path...");
    } else {
        info!("Scanning {} paths...", total_tasks);
    }

    let scope = Arc::new(IndexScope::from_daemon_config(&config.daemon));

    // Track which volumes need pruning (non-NTFS volumes in incremental mode)
    let mut non_ntfs_volume_ids: Vec<i64> = Vec::new();
    let tasks = spawn_scan_tasks(categorized, &scope);

    // Capture the maximum file ID before processing any results.
    // This allows the pruner to skip entries that are inserted during this scan.
    let max_id_before_scan = max_file_id_before_scan(database);

    // The indexes cover every volume, so dropping them pays off only when all of them are written again.
    let rebuild_indexes = clean_scan && chosen_roots.is_none() && drop_indexes_for_clean_scan(database);

    // Process results as they complete using FuturesUnordered
    let mut futures: FuturesUnordered<_> = tasks.into_iter().collect();
    let mut total_entries = 0usize;
    let mut failed_tasks = 0usize;

    while let Some(result) = futures.next().await {
        match result {
            Ok(scan_results) => {
                let partial = scan_results
                    .iter()
                    .any(|result| matches!(result, ScanResult::Failed { .. }));
                for mut scan_result in scan_results {
                    let coverage = coverage_context.coverage_for(&scan_result, partial);
                    if chosen_roots.is_some() && matches!(coverage, ScanCoverage::Subtrees(_)) {
                        keep_last_scan_time(database, &mut scan_result);
                    }
                    let non_ntfs_serial = match &scan_result {
                        ScanResult::Success {
                            volume_info,
                            current_usn: None,
                            ..
                        } if !clean_scan && !partial && matches!(coverage, ScanCoverage::VolumeComplete) => {
                            Some(volume_info.serial_number.clone())
                        }
                        _ => None,
                    };
                    match process_scan_result_with_coverage(
                        database,
                        scan_result,
                        clean_scan && !partial,
                        &coverage,
                        read_stale_references_usn,
                    ) {
                        Ok(count) => {
                            total_entries += count;
                            if let Some(serial) = non_ntfs_serial {
                                match database.get_volume_by_serial(&serial) {
                                    Ok(Some(volume)) => non_ntfs_volume_ids.extend(volume.id),
                                    Ok(None) => {}
                                    Err(error) => warn!("Could not identify volume to prune {serial}: {error}"),
                                }
                            }
                        }
                        Err(error) => {
                            warn!("Scan result could not be indexed: {error:#}");
                            failed_tasks += 1;
                        }
                    }
                }
            }
            Err(error) => {
                warn!("Scan task failed: {error}");
                failed_tasks += 1;
            }
        }
    }

    if rebuild_indexes {
        rebuild_secondary_indexes(database);
    }

    // For incremental scan, prune non-NTFS volumes that don't have USN support
    // Only check entries that existed before this scan started (id <= max_id_before_scan)
    if !clean_scan && !non_ntfs_volume_ids.is_empty() {
        info!("Pruning {} non-NTFS volume(s)...", non_ntfs_volume_ids.len());
        prune_non_ntfs_volumes(
            database,
            &non_ntfs_volume_ids,
            max_id_before_scan,
            config.daemon.verbose,
        );
    }

    info!(
        "Scan complete: {} entries in {:.2}s",
        format_number(total_entries as u64),
        total_start.elapsed().as_secs_f64()
    );
    Ok(ConfiguredScanOutcome {
        total_entries,
        inaccessible_paths,
        failed_tasks,
    })
}

/// Scan a directory using the shared [`IndexScope`] and store entries in the database.
async fn scan_directory_to_db_with_scope(
    database: &mut Database,
    path: &Path,
    scope: &IndexScope,
    clean_scan: bool,
) -> Result<usize> {
    let volume_info = create_directory_volume_info(path);
    let volume_id = database.upsert_volume(&volume_info)?;
    let max_id_before_scan = max_file_id_before_scan(database);

    let walk_report = scan_directory_report_with_scope(path, scope).await?;
    apply_directory_walk_report(database, volume_id, path, walk_report, clean_scan, max_id_before_scan)
}

/// Apply one walked directory [`WalkReport`] to `database`,
/// pruning vanished entries on incremental scans only within successfully enumerated coverage
/// and never removing entries inserted after scan start.
fn apply_directory_walk_report(
    database: &mut Database,
    volume_id: i64,
    path: &Path,
    walk_report: WalkReport,
    clean_scan: bool,
    max_id_before_scan: i64,
) -> Result<usize> {
    // Delete existing entries for this volume if doing a clean scan
    if clean_scan {
        let deleted = database.delete_files_for_volume(volume_id)?;
        if deleted > 0 {
            debug!(
                "Deleted {} existing entries for {} before scan",
                deleted,
                path.display()
            );
        }
    }

    let file_entries: Vec<_> = walk_report
        .entries
        .into_iter()
        .map(|entry| entry.into_file_entry(volume_id))
        .collect();
    let count = file_entries.len();

    let seen_paths: HashSet<String> = if clean_scan {
        HashSet::new()
    } else {
        file_entries.iter().map(|entry| entry.full_path.clone()).collect()
    };
    database.insert_files_batch(&file_entries)?;

    if !clean_scan && max_id_before_scan > 0 {
        let incomplete_dirs: Vec<String> = walk_report
            .incomplete_directories
            .iter()
            .filter_map(|directory| directory.to_str().map(ToOwned::to_owned))
            .collect();
        let existing = database.get_file_summaries(Some(volume_id), Some(max_id_before_scan))?;
        let stale_paths: Vec<String> = existing
            .into_iter()
            .filter(|entry| {
                !seen_paths.contains(&entry.full_path)
                    && !incomplete_dirs
                        .iter()
                        .any(|incomplete| is_path_within_root(&entry.full_path, incomplete))
            })
            .map(|entry| entry.full_path)
            .collect();
        if !stale_paths.is_empty() {
            let deleted = database.delete_files_by_paths(&stale_paths)?;
            debug!(
                "Pruned {} stale entries for {} after incremental scan",
                deleted,
                path.display()
            );
        }
    }

    Ok(count)
}

/// Scan local directories on `drive_letter`, preferring NTFS MFT scanning and falling back to directory walks.
async fn scan_local_directories(drive_letter: char, paths: Vec<String>, scope: Arc<IndexScope>) -> Vec<ScanResult> {
    let label = format!("{drive_letter}:");
    let start = Instant::now();

    // Try MFT scan first
    let mft_paths = paths.clone();
    let mft_scope = Arc::clone(&scope);
    let mft_result = tokio::task::spawn_blocking(move || scan_ntfs_volume_sync(drive_letter, &mft_paths, &mft_scope))
        .await
        .map_err(|error| anyhow::anyhow!("MFT scan task failed: {error}"))
        .and_then(|result| result);
    match mft_result {
        Ok(output) => {
            vec![ScanResult::Success {
                label,
                volume_info: output.volume_info,
                entries: output.entries,
                elapsed: start.elapsed(),
                current_usn: output.current_usn,
            }]
        }
        Err(mft_error) => {
            // Fallback to directory walking for each path
            debug!(
                "{}: MFT scan failed ({}), falling back to directory scan",
                label, mft_error
            );

            let mut results = Vec::with_capacity(paths.len());
            for path_str in paths {
                let scan_path = PathBuf::from(&path_str);
                results.push(match scan_directory_with_scope(&scan_path, &scope).await {
                    Ok(scan_entries) => {
                        let entries = filter_entries_owned_by_root(
                            scan_entries.into_iter().map(|entry| entry.into_file_entry(0)).collect(),
                            &path_str,
                            &scope,
                        );
                        ScanResult::Success {
                            label: path_str,
                            volume_info: create_directory_volume_info(&scan_path),
                            entries,
                            elapsed: start.elapsed(),
                            current_usn: None,
                        }
                    }
                    Err(error) => ScanResult::Failed {
                        label: path_str,
                        error: error.to_string(),
                    },
                });
            }
            results
        }
    }
}

/// Try MFT scan, falling back to directory scan on failure.
async fn try_mft_with_fallback(
    database: &mut Database,
    drive_letter: char,
    path_filters: &[String],
    scan_path: &Path,
    scope: &IndexScope,
    clean_scan: bool,
) -> Result<usize> {
    let start = Instant::now();
    match scan_ntfs_volume_sync(drive_letter, path_filters, scope) {
        Ok(output) => {
            let coverage = if path_filters.is_empty() {
                ScanCoverage::VolumeComplete
            } else {
                ScanCoverage::Subtrees(path_filters.to_vec())
            };
            apply_mft_scan_output_with_coverage(
                database,
                output,
                scan_path.to_string_lossy().into_owned(),
                start.elapsed(),
                scope,
                clean_scan,
                &coverage,
                read_stale_references_usn,
            )
        }
        Err(err) => {
            debug!("MFT scan failed: {}, falling back to directory scan", err);
            scan_directory_to_db_with_scope(database, scan_path, scope, clean_scan).await
        }
    }
}

/// Filter an MFT scan output through `scope` and ingest it into `database`, honoring `clean_scan`.
///
/// Infers subtree coverage whenever `scope.roots` narrows the scan to subdirectories below the volume root.
#[cfg(test)]
fn apply_mft_scan_output(
    database: &mut Database,
    output: NtfsScanOutput,
    label: String,
    elapsed: std::time::Duration,
    scope: &IndexScope,
    clean_scan: bool,
    read_stale_references: impl FnOnce(char, i64, Option<i64>) -> Result<Vec<u64>>,
) -> Result<usize> {
    let coverage = infer_scope_coverage(scope);
    apply_mft_scan_output_with_coverage(
        database,
        output,
        label,
        elapsed,
        scope,
        clean_scan,
        &coverage,
        read_stale_references,
    )
}

/// Filter an MFT scan output through `scope` and ingest it into `database` under explicit `coverage`.
#[expect(
    clippy::too_many_arguments,
    reason = "MFT ingestion threads database, scan output, scope, coverage, and a testable journal reader"
)]
fn apply_mft_scan_output_with_coverage(
    database: &mut Database,
    output: NtfsScanOutput,
    label: String,
    elapsed: std::time::Duration,
    scope: &IndexScope,
    clean_scan: bool,
    coverage: &ScanCoverage,
    read_stale_references: impl FnOnce(char, i64, Option<i64>) -> Result<Vec<u64>>,
) -> Result<usize> {
    let volume_mount = output.volume_info.mount_point.clone();
    let entries = filter_included_entries(output.entries, scope, Some(&volume_mount));
    let result = ScanResult::Success {
        label,
        volume_info: output.volume_info,
        entries,
        elapsed,
        current_usn: output.current_usn,
    };
    log_finished_scan(&result);
    process_scan_result_with_coverage(database, result, clean_scan, coverage, read_stale_references)
}

/// Derive scan coverage from `scope.roots` when no explicit coverage was supplied.
#[cfg(test)]
fn infer_scope_coverage(scope: &IndexScope) -> ScanCoverage {
    if scope.roots.is_empty()
        || scope
            .roots
            .iter()
            .any(|root| filefind_common::is_drive_root(Path::new(root)))
    {
        ScanCoverage::VolumeComplete
    } else {
        ScanCoverage::Subtrees(scope.roots.clone())
    }
}

/// Scan a path using directory walking.
async fn scan_path_directory(scan_path: PathBuf, label: String, scope: Arc<IndexScope>) -> ScanResult {
    let start = Instant::now();
    match scan_directory_with_scope(&scan_path, &scope).await {
        Ok(scan_entries) => {
            let volume_info = create_directory_volume_info(&scan_path);
            let entries = filter_entries_owned_by_root(
                scan_entries.into_iter().map(|entry| entry.into_file_entry(0)).collect(),
                &volume_info.mount_point,
                &scope,
            );
            ScanResult::Success {
                label,
                volume_info,
                entries,
                elapsed: start.elapsed(),
                current_usn: None,
            }
        }
        Err(error) => ScanResult::Failed {
            label,
            error: error.to_string(),
        },
    }
}

/// Determine if we should do a clean scan based on config and database state.
///
/// Returns `true` if:
/// - `force_clean_scan` is set in config, or
/// - The database is empty (no files or directories)
fn should_clean_scan(database: &Database, config: &Config) -> Result<bool> {
    let stats = database.get_stats()?;
    let is_empty_db = stats.total_files == 0 && stats.total_directories == 0;
    let clean_scan = config.daemon.force_clean_scan || is_empty_db;

    if clean_scan {
        if config.daemon.force_clean_scan {
            info!("Performing clean scan");
        } else {
            info!("Performing clean scan for empty database");
        }
    } else {
        debug!("Performing incremental scan");
    }

    Ok(clean_scan)
}

/// Collect paths to scan from config or auto-detect NTFS volumes.
///
/// Returns `None` if no valid paths are found.
fn collect_paths_to_scan(config: &Config) -> Option<CategorizedPaths> {
    let paths_to_scan: Vec<String> = if config.daemon.paths.is_empty() {
        // Auto-detect NTFS volumes when no paths are configured
        let ntfs_drives = detect_ntfs_volumes();

        if ntfs_drives.is_empty() {
            warn!("No NTFS volumes detected. Configure paths in the config file.");
            return None;
        }

        ntfs_drives.iter().map(|drive| format!("{drive}:")).collect()
    } else {
        config.daemon.paths.clone()
    };

    let categorized = categorize_paths(paths_to_scan);

    if categorized.task_count() == 0 {
        warn!("No valid paths to scan");
        return None;
    }

    Some(categorized)
}

/// Categorize the roots to scan, all configured ones or only `chosen_roots`, with what they cover of each drive.
fn select_roots(config: &Config, chosen_roots: Option<&[String]>) -> Result<(CategorizedPaths, DriveCoverageContext)> {
    let (categorized, other_roots) = if let Some(roots) = chosen_roots {
        let other_roots = roots_outside(config, roots)?;
        let categorized = categorize_paths(roots.to_vec());
        ((categorized.task_count() > 0).then_some(categorized), other_roots)
    } else {
        validate_configured_roots(config)?;
        (collect_paths_to_scan(config), Vec::new())
    };
    let Some(categorized) = categorized else {
        anyhow::bail!(
            "No accessible index paths found. Check [daemon].paths in {}",
            Config::expected_config_path().display()
        );
    };
    let coverage_context = DriveCoverageContext::from_categorized(&categorized, &other_roots);
    Ok((categorized, coverage_context))
}

/// The configured roots that are not among `chosen_roots`.
fn roots_outside(config: &Config, chosen_roots: &[String]) -> Result<Vec<String>> {
    let configured = if config.daemon.paths.is_empty() {
        detect_ntfs_volumes().iter().map(|drive| format!("{drive}:")).collect()
    } else {
        config.daemon.paths.clone()
    };
    if let Some(unknown) = chosen_roots.iter().find(|root| !configured.contains(root)) {
        anyhow::bail!("{unknown} is not a configured path");
    }
    Ok(configured
        .into_iter()
        .filter(|root| !chosen_roots.contains(root))
        .collect())
}

/// Keep the stored scan time of the volume of `result`, since the scan reads only a part of its roots.
fn keep_last_scan_time(database: &Database, result: &mut ScanResult) {
    if let ScanResult::Success { volume_info, .. } = result
        && let Ok(Some(stored)) = database.get_volume_by_serial(&volume_info.serial_number)
    {
        volume_info.last_scan_time = stored.last_scan_time;
    }
}

/// Check if a path looks like a drive letter path (e.g., "X:", "X:\", "X:\Data").
fn is_drive_letter_path(path: &Path) -> bool {
    extract_drive_letter(path).is_some()
}

/// Create volume info for a directory-based scan.
fn create_directory_volume_info(path: &Path) -> IndexedVolume {
    if is_linked_directory(path, resolve_directory) {
        return IndexedVolume::new_linked(&path.to_string_lossy());
    }
    let volume_type = if is_network_path(path) {
        VolumeType::Network
    } else {
        VolumeType::Local
    };
    IndexedVolume::new_walked(&path.to_string_lossy(), volume_type)
}

/// Categorize paths by type for scanning.
fn categorize_paths(paths_to_scan: Vec<String>) -> CategorizedPaths {
    categorize_paths_with(paths_to_scan, is_path_accessible, resolve_directory)
}

/// Categorize paths by type using a caller-supplied accessibility check,
/// and `resolve` to find the linked directories.
fn categorize_paths_with(
    paths_to_scan: Vec<String>,
    is_accessible: impl Fn(&Path) -> bool,
    resolve: impl Fn(&Path) -> std::io::Result<PathBuf>,
) -> CategorizedPaths {
    let mut ntfs_drive_roots: Vec<char> = Vec::new();
    let mut local_paths_by_drive: HashMap<char, Vec<String>> = HashMap::new();
    let mut mapped_network_drives: Vec<PathBuf> = Vec::new();
    let mut unc_paths: Vec<PathBuf> = Vec::new();
    let mut plain_directories: Vec<PathBuf> = Vec::new();
    let mut inaccessible_paths: Vec<String> = Vec::new();

    for path_str in paths_to_scan {
        let scan_path = PathBuf::from(&path_str);

        if !is_accessible(&scan_path) {
            log_inaccessible_scan_path(&scan_path);
            inaccessible_paths.push(path_str);
            continue;
        }

        match classify_path(&scan_path) {
            PathType::NtfsDriveRoot => {
                if let Some(drive_letter) = extract_drive_letter(&scan_path)
                    && !ntfs_drive_roots.contains(&drive_letter)
                {
                    ntfs_drive_roots.push(drive_letter);
                }
            }
            PathType::LocalDirectory => {
                if let Some(drive_letter) = extract_drive_letter(&scan_path)
                    && !is_linked_directory(&scan_path, &resolve)
                {
                    local_paths_by_drive.entry(drive_letter).or_default().push(path_str);
                } else {
                    // No drive letter (Unix path) or a linked directory: scan with directory walking
                    plain_directories.push(scan_path);
                }
            }
            PathType::MappedNetworkDrive => {
                mapped_network_drives.push(scan_path);
            }
            PathType::UncPath => {
                unc_paths.push(scan_path);
            }
        }
    }

    // Remove local paths if we're scanning the whole drive
    for drive_letter in &ntfs_drive_roots {
        local_paths_by_drive.remove(drive_letter);
    }

    CategorizedPaths {
        ntfs_drive_roots,
        local_paths_by_drive,
        mapped_network_drives,
        unc_paths,
        plain_directories,
        inaccessible_paths,
    }
}

/// Log a descriptive warning for a scan path that could not be accessed.
///
/// Distinguishes between UNC network paths, mapped network drives (including offline persistent mappings),
/// and regular local paths so the user gets an actionable message instead of a generic "inaccessible" warning.
fn log_inaccessible_scan_path(path: &Path) {
    if is_unc_path(path) {
        warn!(
            "Network path is not reachable (host may be offline), skipping: {}",
            path.display()
        );
        return;
    }

    if let Some(drive_letter) = extract_drive_letter(path)
        && let Some(remote_path) = get_persistent_drive_mapping(drive_letter)
    {
        warn!(
            "Mapped network drive is offline ({}: -> {}), skipping: {}",
            drive_letter,
            remote_path,
            path.display()
        );
        return;
    }

    if is_drive_letter_path(path) {
        warn!(
            "Skipping inaccessible path: {} (if this is a mapped network drive, try using a UNC path instead)",
            path.display()
        );
    } else {
        warn!("Skipping inaccessible path: {}", path.display());
    }
}

/// Spawn one async or blocking scan task per categorized root.
fn spawn_scan_tasks(
    categorized: CategorizedPaths,
    scope: &Arc<IndexScope>,
) -> Vec<tokio::task::JoinHandle<Vec<ScanResult>>> {
    let mut tasks: Vec<tokio::task::JoinHandle<Vec<ScanResult>>> = Vec::with_capacity(categorized.task_count());

    for drive_letter in categorized.ntfs_drive_roots {
        let scope = Arc::clone(scope);
        tasks.push(tokio::spawn(async move {
            log_finished_scans(vec![scan_drive_root(drive_letter, scope).await])
        }));
    }

    for (drive_letter, paths) in categorized.local_paths_by_drive {
        let scope = Arc::clone(scope);
        tasks.push(tokio::spawn(async move {
            log_finished_scans(scan_local_directories(drive_letter, paths, scope).await)
        }));
    }

    let walked = categorized
        .mapped_network_drives
        .into_iter()
        .chain(categorized.unc_paths)
        .chain(categorized.plain_directories);
    for scan_path in walked {
        let label = scan_path.to_string_lossy().into_owned();
        let scope = Arc::clone(scope);
        tasks.push(tokio::spawn(async move {
            log_finished_scans(vec![scan_path_directory(scan_path, label, scope).await])
        }));
    }

    tasks
}

/// Scan a configured drive root through the MFT, falling back to directory walking for non-NTFS volumes.
async fn scan_drive_root(drive_letter: char, scope: Arc<IndexScope>) -> ScanResult {
    let walk_path = filefind_common::normalize_drive_root(Path::new(&format!("{drive_letter}:")));
    let start = Instant::now();
    let mft_scope = Arc::clone(&scope);
    let mft_result = tokio::task::spawn_blocking(move || scan_ntfs_volume_sync(drive_letter, &[], &mft_scope))
        .await
        .map_err(|error| anyhow::anyhow!("MFT scan task failed: {error}"))
        .and_then(|result| result);
    scan_drive_root_with(drive_letter, walk_path, scope, start, |_| mft_result).await
}

/// Scan a drive root through the MFT, falling back to walking `walk_path` if the volume is not NTFS.
///
/// `start` is when the scan began, which may be before `mft_scan` runs when the MFT was read in advance.
async fn scan_drive_root_with(
    drive_letter: char,
    walk_path: PathBuf,
    scope: Arc<IndexScope>,
    start: Instant,
    mft_scan: impl FnOnce(char) -> Result<NtfsScanOutput>,
) -> ScanResult {
    let label = format!("{drive_letter}:");
    match mft_scan(drive_letter) {
        Ok(output) => {
            let volume_mount = output.volume_info.mount_point.clone();
            ScanResult::Success {
                label,
                volume_info: output.volume_info,
                entries: filter_included_entries(output.entries, &scope, Some(&volume_mount)),
                elapsed: start.elapsed(),
                current_usn: output.current_usn,
            }
        }
        Err(mft_error) => {
            debug!(
                "{label}: MFT scan failed ({mft_error}), falling back to directory scan of {}",
                walk_path.display()
            );
            match scan_directory_with_scope(&walk_path, &scope).await {
                Ok(scan_entries) => {
                    let volume_info = create_directory_volume_info(&walk_path);
                    let volume_mount = volume_info.mount_point.clone();
                    let entries = filter_included_entries(
                        scan_entries.into_iter().map(|entry| entry.into_file_entry(0)).collect(),
                        &scope,
                        Some(&volume_mount),
                    );
                    ScanResult::Success {
                        label,
                        volume_info,
                        entries,
                        elapsed: start.elapsed(),
                        current_usn: None,
                    }
                }
                Err(walk_error) => ScanResult::Failed {
                    label,
                    error: format!("MFT scan failed ({mft_error}); directory scan failed: {walk_error}"),
                },
            }
        }
    }
}

/// Keep only entries accepted by the shared [`IndexScope`], enforcing both configured roots and exclusion rules.
fn filter_included_entries(entries: Vec<FileEntry>, scope: &IndexScope, volume_mount: Option<&str>) -> Vec<FileEntry> {
    entries
        .into_iter()
        .filter(|entry| scope.is_included(&entry.full_path, volume_mount))
        .collect()
}

/// Keep only entries owned by `root`, preventing parallel scans of overlapping roots from racing on `volume_id`.
fn filter_entries_owned_by_root(entries: Vec<FileEntry>, root: &str, scope: &IndexScope) -> Vec<FileEntry> {
    if scope.roots.len() <= 1 {
        return entries;
    }
    entries
        .into_iter()
        .filter(|entry| {
            scope
                .most_specific_root(&entry.full_path)
                .is_none_or(|owner| owner == root)
        })
        .collect()
}

/// Process a single scan result and write it to the database assuming complete volume coverage.
#[cfg(test)]
fn process_scan_result(database: &mut Database, result: ScanResult, clean_scan: bool) -> Result<usize> {
    process_scan_result_with_coverage(
        database,
        result,
        clean_scan,
        &ScanCoverage::VolumeComplete,
        read_stale_references_usn,
    )
}

/// Process a scan result assuming complete volume coverage, using `read_stale_references` for journal cleanup.
#[cfg(test)]
fn process_scan_result_with(
    database: &mut Database,
    result: ScanResult,
    clean_scan: bool,
    read_stale_references: impl FnOnce(char, i64) -> Result<Vec<u64>>,
) -> Result<usize> {
    process_scan_result_with_coverage(
        database,
        result,
        clean_scan,
        &ScanCoverage::VolumeComplete,
        |drive_letter, last_usn, _| read_stale_references(drive_letter, last_usn),
    )
}

/// Process a scan result under explicit `coverage`, finding entries deleted
/// before `current_usn` with `read_stale_references` when the scan owns the volume bookmark.
fn process_scan_result_with_coverage(
    database: &mut Database,
    result: ScanResult,
    clean_scan: bool,
    coverage: &ScanCoverage,
    read_stale_references: impl FnOnce(char, i64, Option<i64>) -> Result<Vec<u64>>,
) -> Result<usize> {
    match result {
        ScanResult::Success {
            label,
            volume_info,
            mut entries,
            elapsed: _,
            current_usn,
        } => {
            let write_start = Instant::now();
            // Read the previous USN by volume serial before upserting volume metadata.
            let previous_usn = database
                .get_volume_by_serial(&volume_info.serial_number)?
                .and_then(|volume| volume.last_usn);

            let volume_id = database.upsert_volume(&volume_info)?;

            for entry in &mut entries {
                entry.volume_id = volume_id;
            }
            let count = entries.len();

            if let ScanCoverage::Subtrees(subtrees) = coverage {
                // Reconcile only the targeted component-bounded subtrees without touching sibling folders
                // or advancing the volume-wide USN bookmark.
                for subtree in subtrees {
                    let trimmed = trim_subtree_trailing_separators(subtree);
                    let deleted = database.delete_files_under_path(trimmed)?;
                    if deleted > 0 {
                        debug!("{label} - Reconciled subtree {trimmed}: replaced {deleted} existing entries");
                    }
                }
                database.insert_files_batch(&entries)?;
                info!("{}", progress_message(&label, INDEXED, count, write_start.elapsed()));
                return Ok(count);
            }

            if clean_scan {
                // Clean scan: delete all existing entries first
                let deleted = database.delete_files_for_volume(volume_id)?;
                if deleted > 0 {
                    debug!("{} - Clean scan: deleted {} existing entries", label, deleted);
                }
            }
            // For non-NTFS without USN, pruning will be done after all scans complete

            database.insert_files_batch(&entries)?;

            if !clean_scan {
                if entries.iter().any(|entry| entry.mft_reference.is_some()) {
                    let stale_paths_removed = database.delete_stale_mft_paths(volume_id, &entries)?;
                    if stale_paths_removed > 0 {
                        debug!(
                            "{} - Removed {} stale MFT paths from offline renames or slot reuse",
                            label, stale_paths_removed
                        );
                    }
                }

                if let (Some(prev_usn), Some(_)) = (previous_usn, current_usn) {
                    let drive_letter = volume_info.mount_point.chars().next().unwrap_or('C');
                    match read_stale_references(drive_letter, prev_usn, current_usn) {
                        Ok(stale_references) => {
                            let stale_removed =
                                evict_absent_stale_references(database, volume_id, &entries, stale_references)?;
                            if stale_removed > 0 {
                                debug!("{} - Removed {} stale entries via USN journal", label, stale_removed);
                            }
                        }
                        Err(error) => {
                            // The journal no longer holds every change since the previous scan, for example
                            // after the daemon was stopped longer than the journal keeps changes,
                            // so the new scan replaces every entry of the volume.
                            warn!("{label} - Replacing the indexed entries, the USN journal is unusable: {error:#}");
                            database.delete_files_for_volume(volume_id)?;
                            database.insert_files_batch(&entries)?;
                        }
                    }
                }
            }

            // Store the current USN for future incremental updates
            if let Some(usn) = current_usn {
                database.update_volume_usn(volume_id, usn)?;
                debug!("{} - Stored USN {} for future updates", label, usn);
            }

            info!("{}", progress_message(&label, INDEXED, count, write_start.elapsed()));
            Ok(count)
        }
        ScanResult::Failed { label, error } => {
            anyhow::bail!("{label} - Scan failed: {error}")
        }
    }
}

/// Largest file row ID before a scan writes, or 0 when it cannot be read so the pruner checks every entry.
fn max_file_id_before_scan(database: &Database) -> i64 {
    let max_id = database.get_max_file_id().unwrap_or_else(|error| {
        warn!("Failed to get max file ID, pruner will check all entries: {}", error);
        0
    });
    if max_id > 0 {
        debug!("Max file ID before scan: {}", max_id);
    }
    max_id
}

/// Drop the secondary file indexes so a clean scan writes its rows
/// without updating them, returning whether they were dropped.
///
/// When dropping fails, the indexes are restored and the scan writes with them in place.
fn drop_indexes_for_clean_scan(database: &Database) -> bool {
    match database.drop_secondary_file_indexes() {
        Ok(()) => true,
        Err(error) => {
            warn!("Writing the clean scan with the search indexes in place, dropping them failed: {error:#}");
            if let Err(error) = database.create_secondary_file_indexes() {
                warn!("Could not restore the search indexes: {error:#}");
            }
            false
        }
    }
}

/// Recreate the secondary file indexes after a clean scan has written its rows.
///
/// A failure leaves searches correct but slower until the next database open creates the missing indexes.
fn rebuild_secondary_indexes(database: &Database) {
    let start = Instant::now();
    match database.create_secondary_file_indexes() {
        Ok(()) => info!("Rebuilt search indexes in {:.2}s", start.elapsed().as_secs_f64()),
        Err(error) => warn!("Could not rebuild the search indexes, they are created on the next start: {error:#}"),
    }
}

/// Log every successful scan in `results` as soon as its task finishes, before it waits for the database write.
fn log_finished_scans(results: Vec<ScanResult>) -> Vec<ScanResult> {
    for result in &results {
        log_finished_scan(result);
    }
    results
}

/// Log a successful scan with its entry count and scan time. Failures are reported when the result is processed.
fn log_finished_scan(result: &ScanResult) {
    if let ScanResult::Success {
        label,
        entries,
        elapsed,
        ..
    } = result
    {
        info!("{}", progress_message(label, SCANNED, entries.len(), *elapsed));
    }
}

/// Format a per-root progress line such as "C: Scanned 1,234 entries in 0.52s".
fn progress_message(label: &str, stage: &str, count: usize, elapsed: Duration) -> String {
    format!(
        "{label} {stage} {} entries in {:.2}s",
        format_number(count as u64),
        elapsed.as_secs_f64()
    )
}

/// Strip trailing path separators from a subtree root without truncating bare filesystem roots.
fn trim_subtree_trailing_separators(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() { path } else { trimmed }
}

/// Remove stale MFT references from `volume_id` that did not appear in the current scan's `entries`.
///
/// Any directory still indexed under an absent stale reference has its subtree removed as well,
/// so directories moved out of scope offline do not leave orphaned descendant rows behind.
fn evict_absent_stale_references(
    database: &Database,
    volume_id: i64,
    entries: &[FileEntry],
    stale_references: Vec<u64>,
) -> Result<usize> {
    if stale_references.is_empty() {
        return Ok(0);
    }

    let present_references: HashSet<u64> = entries.iter().filter_map(|entry| entry.mft_reference).collect();
    let absent_references: Vec<u64> = stale_references
        .into_iter()
        .filter(|reference| !present_references.contains(reference))
        .collect();
    if absent_references.is_empty() {
        return Ok(0);
    }

    let mut total_removed = 0usize;
    for &reference in &absent_references {
        if let Some(old_path) = database.get_path_by_mft_reference(volume_id, reference)?
            && let Some(old_entry) = database.get_file_by_path(&old_path)?
            && old_entry.is_directory
            && old_entry.mft_reference == Some(reference)
        {
            total_removed += database.delete_files_under_path(&old_path)?;
        }
    }
    total_removed += database.delete_files_by_mft_references(volume_id, &absent_references)?;
    Ok(total_removed)
}

/// Collect MFT references whose indexed path may have been removed or moved since the last scan,
/// optionally bounding cleanup to records strictly before `max_usn` so post-snapshot events remain for live replay.
fn stale_candidate_references_before(changes: &[UsnChange], max_usn: Option<i64>) -> Vec<u64> {
    let mut candidates = HashSet::new();
    for change in changes {
        if max_usn.is_some_and(|limit| change.usn >= limit) {
            continue;
        }
        if change.is_delete() || change.is_rename_old() {
            candidates.insert(change.file_reference);
        }
    }
    candidates.into_iter().collect()
}

/// Collect MFT references whose indexed path may have been removed or moved since the last scan.
///
/// Any reference with a delete or old-name rename record is included even if a later create
/// or new-name rename reused or moved it, because the destination may lie outside the current scope.
#[cfg(test)]
fn stale_candidate_references(changes: &[UsnChange]) -> Vec<u64> {
    stale_candidate_references_before(changes, None)
}

/// Read the MFT references that may have become stale
/// since `last_usn` and before `max_usn` from the USN journal of `drive_letter`.
///
/// Fails when the journal cannot be opened or read, including when `last_usn` was already purged.
fn read_stale_references_usn(drive_letter: char, last_usn: i64, max_usn: Option<i64>) -> Result<Vec<u64>> {
    let mut usn_monitor = UsnMonitor::new(drive_letter, last_usn)?;
    let (changes, _new_usn) = usn_monitor.read_all_changes()?;
    let stale_references = stale_candidate_references_before(&changes, max_usn);
    debug!(
        "{}: Found {} stale entries from USN journal ({} total changes)",
        drive_letter,
        stale_references.len(),
        changes.len()
    );
    Ok(stale_references)
}

/// Run volume pruning for non-NTFS volumes after incremental scan.
///
/// This is called after scanning to clean up stale entries for volumes that don't support USN journal.
/// Uses parallel filesystem checks across all volumes for maximum I/O throughput.
fn prune_non_ntfs_volumes(database: &Database, volume_ids_to_prune: &[i64], max_id: i64, verbose: bool) {
    if volume_ids_to_prune.is_empty() {
        return;
    }

    debug!(
        "Running parallel pruning for {} non-NTFS volume(s) (entries with id <= {})",
        volume_ids_to_prune.len(),
        max_id
    );

    match prune_multiple_volumes(database, volume_ids_to_prune, Some(max_id), verbose) {
        Ok(stats) => {
            if stats.files_removed > 0 || stats.directories_removed > 0 {
                info!(
                    "Non-NTFS volumes pruned: {} files, {} directories removed",
                    stats.files_removed, stats.directories_removed
                );
            }
        }
        Err(error) => {
            warn!("Failed to prune non-NTFS volumes: {}", error);
        }
    }
}

/// Synchronous NTFS volume scan that returns volume info, entries, and current USN.
///
/// Only entries that `scope` includes are returned, and no file outside it is read.
fn scan_ntfs_volume_sync(drive_letter: char, path_filters: &[String], scope: &IndexScope) -> Result<NtfsScanOutput> {
    let scanner = MftScanner::new(drive_letter)?;
    let volume_info = scanner.get_volume_info()?;
    let current_usn = UsnMonitor::new(drive_letter, 0)
        .ok()
        .and_then(|monitor| monitor.query_journal().ok())
        .map(|info| info.next_usn);
    let entries = scanner.scan_filtered(path_filters, |path| {
        scope.is_included(path, Some(&volume_info.mount_point))
    })?;

    Ok(NtfsScanOutput {
        volume_info,
        entries,
        current_usn,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires elevated access to a disposable NTFS scan directory"]
    async fn test_live_scan_with_concurrent_file_creation() {
        let temp = tempdir().expect("create disposable directory");
        let drive = extract_drive_letter(temp.path()).expect("drive letter");
        let filter = temp.path().to_string_lossy().into_owned();
        let writer_path = temp.path().to_path_buf();
        let writer = std::thread::spawn(move || {
            for index in 0..16 {
                fs::write(
                    writer_path.join(format!("filefind-concurrent-{index}.txt")),
                    b"disposable",
                )
                .expect("write temporary file");
            }
        });

        let mut database = Database::open_in_memory().expect("open database");
        scan_ntfs_volume_filtered(&mut database, drive, std::slice::from_ref(&filter)).expect("scan NTFS directory");
        writer.join().expect("writer thread");
        scan_ntfs_volume_filtered(&mut database, drive, &[filter]).expect("reconcile concurrent files");

        assert_eq!(
            database
                .search_by_name("filefind-concurrent-", 32)
                .expect("search files")
                .len(),
            16
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires elevated access to a disposable NTFS scan directory"]
    async fn test_live_targeted_scan_preserves_sibling_folder_bookmark() {
        let temp = tempdir().expect("create disposable directory");
        let photos = temp.path().join("Photos");
        let other = temp.path().join("Other");
        fs::create_dir(&photos).expect("create photos");
        fs::create_dir(&other).expect("create other");
        fs::write(photos.join("photo.jpg"), b"photo").expect("write photo");
        fs::write(other.join("existing.txt"), b"existing").expect("write existing");

        let drive = extract_drive_letter(temp.path()).expect("drive letter");
        let mut config = Config::default();
        config.daemon.paths = vec![
            photos.to_string_lossy().into_owned(),
            other.to_string_lossy().into_owned(),
        ];

        let mut database = Database::open_in_memory().expect("open database");
        scan_configured_paths(&mut database, &config)
            .await
            .expect("initial configured scan");
        let bookmark_before = database.get_volume_last_usn(drive).expect("read bookmark");
        assert!(bookmark_before.is_some());

        // Create a file in sibling Other while daemon is stopped, then run targeted scan on Photos.
        fs::write(other.join("created_offline.txt"), b"offline").expect("write sibling file");
        scan_single_path(&mut database, &photos, &config)
            .await
            .expect("targeted scan of Photos");

        assert_eq!(
            database
                .get_volume_last_usn(drive)
                .expect("read bookmark after targeted scan"),
            bookmark_before,
            "targeted scan of Photos must not advance the drive-wide USN bookmark past Other's offline create"
        );
        assert!(
            database
                .get_file_by_path(&other.join("existing.txt").to_string_lossy())
                .expect("query sibling")
                .is_some()
        );
    }

    #[test]
    fn test_deleted_references_respects_later_creates() {
        let mut change = UsnChange {
            usn: 10,
            file_reference: 42,
            parent_reference: 5,
            name: "old.txt".into(),
            reason: 0x0000_0200,
            attributes: 0,
            is_directory: false,
        };
        let deleted = change.clone();
        change.usn = 11;
        change.name = "new.txt".into();
        change.reason = 0x0000_0100;
        assert_eq!(deleted_references(&[deleted.clone(), change.clone()]), [] as [u64; 0]);
        assert_eq!(deleted_references(&[change, deleted]), vec![42]);
    }

    #[test]
    fn test_filter_excluded_entries_matches_watcher_rules() {
        let entries = [
            "C:\\Docs\\keep.txt",
            "C:\\Docs\\scratch.tmp",
            "C:\\Cache\\nested.txt",
            "C:\\Cached\\keep.txt",
        ]
        .into_iter()
        .map(|path| FileEntry::new(1, "file".into(), path.into(), false))
        .collect();
        let scope = IndexScope::new(Vec::new(), vec!["Cache".into()], vec!["*.tmp".into()]);
        let filtered = filter_included_entries(entries, &scope, Some("C:"));

        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].full_path, "C:\\Docs\\keep.txt");
        assert_eq!(filtered[1].full_path, "C:\\Cached\\keep.txt");
    }

    #[tokio::test]
    async fn test_local_directory_fallback_rejects_partial_scan() {
        let temp = tempdir().expect("create test directory");
        let valid_path = temp.path().to_string_lossy().into_owned();
        let missing_path = temp.path().join("missing").to_string_lossy().into_owned();

        let result = scan_local_directories('?', vec![valid_path, missing_path], Arc::new(IndexScope::default())).await;

        assert_eq!(result.len(), 2);
        assert!(matches!(result[0], ScanResult::Success { .. }));
        assert!(matches!(result[1], ScanResult::Failed { .. }));
    }

    #[tokio::test]
    async fn test_failed_clean_directory_scan_preserves_existing_index() {
        let temp = tempdir().expect("create temporary directory");
        let missing = temp.path().join("missing");
        let mut database = Database::open_in_memory().expect("open database");
        let volume_id = database
            .upsert_volume(&create_directory_volume_info(&missing))
            .expect("index volume");
        let path = missing.join("previous.txt").to_string_lossy().into_owned();
        database
            .insert_file(&FileEntry::new(volume_id, "previous.txt".into(), path.clone(), false))
            .expect("index file");

        assert!(scan_directory_to_db(&mut database, &missing, &[], true).await.is_err());
        assert_eq!(
            database.search_by_path(&path, 1).expect("search previous file").len(),
            1
        );
    }

    #[tokio::test]
    async fn test_scan_directory_to_db() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("scan_test");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");

        // Create some test files
        fs::write(scan_dir.join("file1.txt"), "content1").expect("Failed to write file1");
        fs::write(scan_dir.join("file2.txt"), "content2").expect("Failed to write file2");

        // Create a subdirectory with files
        let sub_dir = scan_dir.join("subdir");
        fs::create_dir(&sub_dir).expect("Failed to create subdirectory");
        fs::write(sub_dir.join("file3.txt"), "content3").expect("Failed to write file3");

        // Open database and scan
        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        let count = scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("Scan failed");

        // Should have: scan_dir, file1.txt, file2.txt, subdir, file3.txt = 5 entries
        assert_eq!(
            count, 5,
            "Expected 5 entries (1 root dir + 2 files + 1 subdir + 1 file)"
        );

        // Verify we can search for the files
        let results = database.search_by_name("file1", 10).expect("Search failed");
        assert_eq!(results.len(), 1, "Should find file1.txt");
        assert_eq!(results[0].name, "file1.txt");
    }

    #[tokio::test]
    async fn test_scan_directory_to_db_with_exclusions() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("scan_exclude_test");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");

        fs::write(scan_dir.join("keep.txt"), "keep").expect("Failed to write keep.txt");
        fs::write(scan_dir.join("skip.tmp"), "skip").expect("Failed to write skip.tmp");

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        let count = scan_directory_to_db(&mut database, &scan_dir, &["*.tmp".to_string()], true)
            .await
            .expect("Scan failed");

        // Should have: scan_dir + keep.txt = 2 entries (skip.tmp excluded)
        assert_eq!(count, 2, "Expected 2 entries (tmp file should be excluded)");
    }

    #[tokio::test]
    async fn test_scan_directory_to_db_empty_directory() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("empty_test");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        let count = scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("Scan failed");

        // Should have just the root directory
        assert_eq!(count, 1, "Expected 1 entry (just the root directory)");
    }

    #[tokio::test]
    async fn test_scan_directory_to_db_creates_volume() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("volume_test");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("Scan failed");

        // Check that a volume was created
        let stats = database.get_stats().expect("Failed to get stats");
        assert_eq!(stats.volume_count, 1, "Should have created one volume");
    }

    #[tokio::test]
    async fn test_scan_directory_to_db_file_sizes() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("size_test");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");

        // Create files with known sizes
        fs::write(scan_dir.join("small.txt"), "hello").expect("Failed to write small.txt"); // 5 bytes
        fs::write(scan_dir.join("medium.txt"), "hello world!").expect("Failed to write medium.txt"); // 12 bytes

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("Scan failed");

        let results = database.search_by_name("small", 10).expect("Search failed");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].size, 5, "small.txt should be 5 bytes");

        let results = database.search_by_name("medium", 10).expect("Search failed");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].size, 12, "medium.txt should be 12 bytes");
    }

    #[tokio::test]
    async fn test_scan_directory_to_db_directories_have_zero_size() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("dir_size_test");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");
        fs::create_dir(scan_dir.join("subdir")).expect("Failed to create subdir");

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("Scan failed");

        let results = database.search_by_name("subdir", 10).expect("Search failed");
        assert_eq!(results.len(), 1);
        assert!(results[0].is_directory, "subdir should be a directory");
        assert_eq!(results[0].size, 0, "Directories should have size 0");
    }

    #[tokio::test]
    async fn test_scan_directory_to_db_nested_structure() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("nested_test");
        fs::create_dir_all(scan_dir.join("a").join("b").join("c")).expect("Failed to create nested dirs");
        fs::write(scan_dir.join("a").join("b").join("c").join("deep.txt"), "deep").expect("Failed to write deep.txt");

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("Scan failed");

        let results = database.search_by_name("deep", 10).expect("Search failed");
        assert_eq!(results.len(), 1);
        assert!(results[0].full_path.contains("deep.txt"));
    }

    #[test]
    fn test_is_drive_letter_path() {
        assert!(is_drive_letter_path(Path::new("C:")));
        assert!(is_drive_letter_path(Path::new("C:\\")));
        assert!(is_drive_letter_path(Path::new("D:\\Users")));
        assert!(is_drive_letter_path(Path::new("Z:\\Network\\Share")));

        assert!(!is_drive_letter_path(Path::new("\\\\server\\share")));
        assert!(!is_drive_letter_path(Path::new("/unix/path")));
        assert!(!is_drive_letter_path(Path::new("relative\\path")));
    }

    #[test]
    fn test_extract_drive_letter() {
        assert_eq!(extract_drive_letter(Path::new("C:")), Some('C'));
        assert_eq!(extract_drive_letter(Path::new("c:\\")), Some('C'));
        assert_eq!(extract_drive_letter(Path::new("D:\\Users")), Some('D'));

        assert_eq!(extract_drive_letter(Path::new("\\\\server\\share")), None);
        assert_eq!(extract_drive_letter(Path::new("/unix")), None);
    }

    #[test]
    fn test_is_path_accessible_existing_directory() {
        let temp = tempdir().expect("Failed to create temp directory");
        assert!(is_path_accessible(temp.path()));

        // Create a subdirectory and test it
        let sub_dir = temp.path().join("subdir");
        fs::create_dir(&sub_dir).expect("Failed to create subdirectory");
        assert!(is_path_accessible(&sub_dir));
    }

    #[test]
    fn test_is_path_accessible_non_existent() {
        let temp = tempdir().expect("Failed to create temp directory");
        let missing_path = temp.path().join("missing_path_that_should_not_exist");
        assert!(!is_path_accessible(&missing_path));
    }

    #[test]
    fn test_is_path_accessible_existing_file() {
        let temp = tempdir().expect("Failed to create temp directory");
        let file_path = temp.path().join("test.txt");
        fs::write(&file_path, "test").expect("Failed to write test file");

        // Files should also be accessible
        assert!(is_path_accessible(&file_path));
    }

    #[test]
    fn test_create_directory_volume_info() {
        let path = Path::new("C:\\Users\\Test");
        let volume = create_directory_volume_info(path);

        assert_eq!(volume.serial_number, "path:C:\\Users\\Test");
        assert_eq!(volume.mount_point, "C:\\Users\\Test");
    }

    #[test]
    fn test_create_directory_volume_info_network_path() {
        let path = Path::new("\\\\server\\share");
        let volume = create_directory_volume_info(path);

        assert_eq!(volume.volume_type, VolumeType::Network);
    }

    // ── CategorizedPaths::task_count ──────────────────────────────

    #[test]
    fn test_task_count_empty() {
        let paths = CategorizedPaths {
            ntfs_drive_roots: Vec::new(),
            local_paths_by_drive: HashMap::new(),
            mapped_network_drives: Vec::new(),
            unc_paths: Vec::new(),
            plain_directories: Vec::new(),
            inaccessible_paths: Vec::new(),
        };
        assert_eq!(paths.task_count(), 0);
    }

    #[test]
    fn test_task_count_ntfs_only() {
        let paths = CategorizedPaths {
            ntfs_drive_roots: vec!['C', 'D'],
            local_paths_by_drive: HashMap::new(),
            mapped_network_drives: Vec::new(),
            unc_paths: Vec::new(),
            plain_directories: Vec::new(),
            inaccessible_paths: Vec::new(),
        };
        assert_eq!(paths.task_count(), 2);
    }

    #[test]
    fn test_task_count_mixed() {
        let mut local = HashMap::new();
        local.insert('E', vec!["E:\\Data".to_string()]);
        let paths = CategorizedPaths {
            ntfs_drive_roots: vec!['C'],
            local_paths_by_drive: local,
            mapped_network_drives: vec![PathBuf::from("Z:\\")],
            unc_paths: vec![PathBuf::from("\\\\server\\share")],
            plain_directories: Vec::new(),
            inaccessible_paths: Vec::new(),
        };
        assert_eq!(paths.task_count(), 4);
    }

    #[test]
    fn test_task_count_local_paths_grouped_by_drive() {
        let mut local = HashMap::new();
        // Two paths on the same drive count as one task
        local.insert('E', vec!["E:\\Data".to_string(), "E:\\Users".to_string()]);
        local.insert('F', vec!["F:\\Backup".to_string()]);
        let paths = CategorizedPaths {
            ntfs_drive_roots: Vec::new(),
            local_paths_by_drive: local,
            mapped_network_drives: Vec::new(),
            unc_paths: Vec::new(),
            plain_directories: Vec::new(),
            inaccessible_paths: Vec::new(),
        };
        assert_eq!(paths.task_count(), 2);
    }

    // ── categorize_paths ──────────────────────────────────────────

    #[test]
    fn test_categorize_paths_empty() {
        let categorized = categorize_paths(Vec::new());
        assert_eq!(categorized.task_count(), 0);
        assert_eq!(categorized.ntfs_drive_roots, [] as [char; 0]);
        assert!(categorized.local_paths_by_drive.is_empty());
        assert_eq!(categorized.mapped_network_drives, [] as [PathBuf; 0]);
        assert_eq!(categorized.unc_paths, [] as [std::path::PathBuf; 0]);
    }

    #[test]
    fn test_categorize_paths_inaccessible_skipped() {
        // Non-existent local paths should be skipped entirely.
        let temp = tempdir().expect("Failed to create temp directory");
        let missing_path_one = temp.path().join("missing_one").to_string_lossy().to_string();
        let missing_path_two = temp.path().join("missing_two").to_string_lossy().to_string();
        let categorized = categorize_paths(vec![missing_path_one, missing_path_two]);
        assert_eq!(categorized.task_count(), 0, "Inaccessible paths should produce 0 tasks");
        assert!(
            categorized.ntfs_drive_roots.is_empty(),
            "No NTFS roots from inaccessible paths"
        );
        assert!(
            categorized.local_paths_by_drive.is_empty(),
            "No local paths from inaccessible paths"
        );
        assert!(
            categorized.mapped_network_drives.is_empty(),
            "No mapped drives from inaccessible paths"
        );
        assert!(categorized.unc_paths.is_empty(), "No UNC paths from inaccessible paths");
    }

    #[test]
    fn test_categorize_paths_unc_path_inaccessible() {
        // Use an invalid UNC-like path so the check fails immediately
        // without depending on network name resolution timing.
        let categorized = categorize_paths(vec![r"\\invalid|server\share".to_string()]);
        assert!(
            categorized.unc_paths.is_empty(),
            "Inaccessible UNC path should be skipped"
        );
        assert_eq!(categorized.task_count(), 0, "Inaccessible UNC should produce 0 tasks");
        // It should not end up in any other category either
        assert_eq!(categorized.ntfs_drive_roots, [] as [char; 0]);
        assert!(categorized.local_paths_by_drive.is_empty());
        assert_eq!(categorized.mapped_network_drives, [] as [PathBuf; 0]);
    }

    #[test]
    fn test_categorize_paths_accessible_temp_dir() {
        let temp = tempdir().expect("Failed to create temp directory");
        let temp_path = temp.path().to_string_lossy().to_string();
        let drive_letter = extract_drive_letter(temp.path());
        let categorized = categorize_paths(vec![temp_path.clone()]);
        // Temp dir has a drive letter, so it should be categorized as a local directory
        assert_eq!(
            categorized.task_count(),
            1,
            "Single accessible temp dir should produce exactly 1 task"
        );
        assert!(categorized.ntfs_drive_roots.is_empty(), "Temp dir is not a drive root");
        assert!(categorized.unc_paths.is_empty(), "Temp dir is not a UNC path");
        assert!(
            categorized.mapped_network_drives.is_empty(),
            "Temp dir is not a mapped network drive"
        );
        if let Some(letter) = drive_letter {
            let paths = categorized
                .local_paths_by_drive
                .get(&letter)
                .expect("Temp dir should be under its drive letter in local_paths_by_drive");
            assert_eq!(paths.len(), 1, "Should have exactly one path for this drive");
            assert_eq!(paths[0], temp_path, "The stored path should match the input");
        }
    }

    #[test]
    fn test_categorize_paths_drive_root_removes_local_duplicates() {
        // When we scan a full drive root, local subdirectory paths on
        // that same drive should be removed to avoid double-scanning.
        // We can only test the logic with accessible paths, so use the temp dir drive.
        let temp = tempdir().expect("Failed to create temp directory");
        let sub_path = temp.path().join("subdir");
        fs::create_dir(&sub_path).expect("Failed to create subdirectory");

        // Extract the drive letter from the temp path
        let drive_letter = extract_drive_letter(temp.path());
        if let Some(letter) = drive_letter {
            let drive_root = format!("{letter}:");
            let sub_str = sub_path.to_string_lossy().to_string();

            let categorized = categorize_paths(vec![drive_root, sub_str]);

            // The drive root is present as an NTFS root,
            // so local paths on the same drive must be removed to prevent double-scanning
            if categorized.ntfs_drive_roots.contains(&letter) {
                assert!(
                    !categorized.local_paths_by_drive.contains_key(&letter),
                    "Local paths on drive {letter}: should be removed when the full drive root is scanned"
                );
            }
            // Regardless of how the drive root was categorized,
            // the subdirectory should never appear as a separate task alongside the root
            let local_count = categorized.local_paths_by_drive.get(&letter).map_or(0, Vec::len);
            let root_present = categorized.ntfs_drive_roots.contains(&letter);
            assert!(
                !root_present || local_count == 0,
                "Drive root and local paths on the same drive should not coexist: root={root_present}, local_paths={local_count}"
            );
        }
    }

    #[test]
    fn test_categorize_paths_two_dirs_on_same_drive_grouped() {
        let temp1 = tempdir().expect("Failed to create temp directory 1");
        let temp2 = tempdir().expect("Failed to create temp directory 2");

        let drive1 = extract_drive_letter(temp1.path());
        let drive2 = extract_drive_letter(temp2.path());

        // This test is only meaningful if both temps are on the same drive
        if drive1 == drive2
            && let Some(letter) = drive1
        {
            let path1 = temp1.path().to_string_lossy().to_string();
            let path2 = temp2.path().to_string_lossy().to_string();

            let categorized = categorize_paths(vec![path1.clone(), path2.clone()]);

            // Two dirs on the same drive should be grouped into one entry
            assert_eq!(
                categorized.local_paths_by_drive.len(),
                1,
                "Two dirs on the same drive should produce one drive group"
            );
            let paths = categorized
                .local_paths_by_drive
                .get(&letter)
                .expect("Should have an entry for the drive letter");
            assert_eq!(paths.len(), 2, "Both paths should be stored under the drive");
            assert!(paths.contains(&path1), "First path should be in the group");
            assert!(paths.contains(&path2), "Second path should be in the group");
            assert_eq!(categorized.task_count(), 1, "Grouped paths count as 1 task");
        }
    }

    // ── should_clean_scan ─────────────────────────────────────────

    #[test]
    fn test_should_clean_scan_empty_db() {
        let config = Config::default();
        let temp = tempdir().expect("Failed to create temp directory");
        let db_path = temp.path().join("test.db");
        let database = Database::open(&db_path).expect("Failed to open database");

        let result = should_clean_scan(&database, &config).expect("should_clean_scan failed");
        assert!(result, "Empty database should trigger clean scan");
    }

    #[test]
    fn test_should_clean_scan_force_flag() {
        let mut config = Config::default();
        config.daemon.force_clean_scan = true;
        let database = Database::open_in_memory().expect("Failed to open in-memory database");

        let result = should_clean_scan(&database, &config).expect("should_clean_scan failed");
        assert!(result, "force_clean_scan config should trigger clean scan");
    }

    #[test]
    fn test_should_clean_scan_populated_db_no_force() {
        let config = Config::default();
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");

        // Insert some data so the database is not empty
        let volume = IndexedVolume::new("serial1".to_string(), "C:".to_string(), VolumeType::Ntfs);
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        let file = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "test.txt".to_string(),
            full_path: "C:\\test.txt".to_string(),
            is_directory: false,
            size: 100,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database.insert_files_batch(&[file]).expect("Failed to insert file");

        let result = should_clean_scan(&database, &config).expect("should_clean_scan failed");
        assert!(
            !result,
            "Populated database without force flag should do incremental scan"
        );
    }

    #[test]
    fn test_should_clean_scan_populated_db_with_force() {
        let mut config = Config::default();
        config.daemon.force_clean_scan = true;
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");

        // Insert some data
        let volume = IndexedVolume::new("serial2".to_string(), "D:".to_string(), VolumeType::Ntfs);
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        let file = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "data.bin".to_string(),
            full_path: "D:\\data.bin".to_string(),
            is_directory: false,
            size: 500,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database.insert_files_batch(&[file]).expect("Failed to insert file");

        let result = should_clean_scan(&database, &config).expect("should_clean_scan failed");
        assert!(
            result,
            "force_clean_scan should trigger clean scan even with populated database"
        );
    }

    #[test]
    fn test_should_clean_scan_only_directories_no_files() {
        let config = Config::default();
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");

        let volume = IndexedVolume::new("serial3".to_string(), "E:".to_string(), VolumeType::Ntfs);
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        let dir = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "folder".to_string(),
            full_path: "E:\\folder".to_string(),
            is_directory: true,
            size: 0,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database.insert_files_batch(&[dir]).expect("Failed to insert directory");

        let result = should_clean_scan(&database, &config).expect("should_clean_scan failed");
        assert!(
            !result,
            "Database with directories (but no files) should do incremental scan"
        );
    }

    // ── ScanResult variants ───────────────────────────────────────

    #[test]
    fn test_scan_result_success_variant() {
        let result = ScanResult::Success {
            label: "C:".to_string(),
            volume_info: IndexedVolume::new("serial_test".to_string(), "C:".to_string(), VolumeType::Ntfs),
            entries: vec![FileEntry {
                id: None,
                volume_id: 1,
                parent_id: None,
                name: "file.txt".to_string(),
                full_path: "C:\\file.txt".to_string(),
                is_directory: false,
                size: 42,
                created_time: None,
                modified_time: None,
                mft_reference: None,
            }],
            elapsed: std::time::Duration::from_millis(100),
            current_usn: Some(12345),
        };
        match result {
            ScanResult::Success {
                label,
                entries,
                current_usn,
                ..
            } => {
                assert_eq!(label, "C:");
                assert_eq!(entries.len(), 1);
                assert_eq!(current_usn, Some(12345));
            }
            ScanResult::Failed { .. } => panic!("Expected Success variant"),
        }
    }

    #[test]
    fn test_scan_result_success_no_usn() {
        let result = ScanResult::Success {
            label: "Z:".to_string(),
            volume_info: IndexedVolume::new("net_serial".to_string(), "Z:".to_string(), VolumeType::Network),
            entries: Vec::new(),
            elapsed: std::time::Duration::from_secs(1),
            current_usn: None,
        };
        match result {
            ScanResult::Success {
                current_usn, entries, ..
            } => {
                assert!(current_usn.is_none());
                assert_eq!(entries, [] as [filefind_common::FileEntry; 0]);
            }
            ScanResult::Failed { .. } => panic!("Expected Success variant"),
        }
    }

    #[test]
    fn test_scan_result_failed_variant() {
        let result = ScanResult::Failed {
            label: "X:".to_string(),
            error: "Access denied".to_string(),
        };
        match result {
            ScanResult::Failed { label, error } => {
                assert_eq!(label, "X:");
                assert_eq!(error, "Access denied");
            }
            ScanResult::Success { .. } => panic!("Expected Failed variant"),
        }
    }

    // ── collect_paths_to_scan ─────────────────────────────────────

    #[test]
    fn test_collect_paths_to_scan_all_inaccessible_returns_none() {
        let mut config = Config::default();
        let temp = tempdir().expect("Failed to create temp directory");
        config.daemon.paths = vec![
            temp.path().join("missing_one").to_string_lossy().to_string(),
            temp.path().join("missing_two").to_string_lossy().to_string(),
        ];
        let result = collect_paths_to_scan(&config);
        assert!(
            result.is_none(),
            "All inaccessible paths should return None, got Some with {} tasks",
            result.map_or(0, |task_set| task_set.task_count())
        );
    }

    #[test]
    fn test_collect_paths_to_scan_with_accessible_temp() {
        let temp = tempdir().expect("Failed to create temp directory");
        let temp_path = temp.path().to_string_lossy().to_string();
        let mut config = Config::default();
        config.daemon.paths = vec![temp_path];
        let result = collect_paths_to_scan(&config);
        let categorized = result.expect("Accessible path should return Some(CategorizedPaths)");
        assert_eq!(
            categorized.task_count(),
            1,
            "Single accessible path should produce exactly 1 task"
        );
        // A temp dir is a local directory, not a drive root or UNC
        assert!(
            categorized.ntfs_drive_roots.is_empty(),
            "Temp dir should not be categorized as NTFS drive root"
        );
        assert!(
            categorized.unc_paths.is_empty(),
            "Temp dir should not be categorized as UNC path"
        );
        assert!(
            categorized.mapped_network_drives.is_empty(),
            "Temp dir should not be categorized as mapped network drive"
        );
        let local_directory_count = categorized.local_paths_by_drive.len() + categorized.plain_directories.len();
        assert_eq!(
            local_directory_count, 1,
            "Temp dir should be categorized as a local directory path"
        );
    }

    #[test]
    fn test_collect_paths_to_scan_mixed_accessible_and_not() {
        let temp = tempdir().expect("Failed to create temp directory");
        let temp_path = temp.path().to_string_lossy().to_string();
        let mut config = Config::default();
        config.daemon.paths = vec![
            temp_path,
            temp.path()
                .join("missing_inaccessible_path")
                .to_string_lossy()
                .to_string(),
        ];
        let categorized =
            collect_paths_to_scan(&config).expect("Should return Some when at least one path is accessible");
        assert_eq!(
            categorized.task_count(),
            1,
            "Only the accessible path should produce a task; inaccessible path should be skipped"
        );
    }

    #[test]
    fn test_collect_paths_to_scan_multiple_accessible_temps() {
        let temp1 = tempdir().expect("Failed to create temp directory 1");
        let temp2 = tempdir().expect("Failed to create temp directory 2");
        let drive1 = extract_drive_letter(temp1.path());
        let drive2 = extract_drive_letter(temp2.path());

        let mut config = Config::default();
        config.daemon.paths = vec![
            temp1.path().to_string_lossy().to_string(),
            temp2.path().to_string_lossy().to_string(),
        ];
        let categorized = collect_paths_to_scan(&config).expect("Two accessible paths should return Some");

        if drive1.is_none() && drive2.is_none() {
            // No drive letters (Unix): each path is a separate directory-walk task
            assert_eq!(
                categorized.plain_directories.len(),
                2,
                "Both paths should be categorized as plain directories"
            );
            assert_eq!(categorized.task_count(), 2, "Each plain directory is its own task");
        } else if drive1 == drive2 {
            // Same drive: both paths grouped under one drive entry = 1 task
            assert_eq!(
                categorized.task_count(),
                1,
                "Two paths on the same drive should be grouped into 1 task"
            );
            let drive = drive1.expect("Should have a drive letter");
            let paths = categorized
                .local_paths_by_drive
                .get(&drive)
                .expect("Should have entry for the drive");
            assert_eq!(paths.len(), 2, "Both paths should be listed under the same drive");
        } else {
            // Different drives: 2 tasks
            assert_eq!(
                categorized.task_count(),
                2,
                "Two paths on different drives should produce 2 tasks"
            );
        }
    }

    // ── scan_directory_to_db additional tests ─────────────────────

    #[tokio::test]
    async fn test_scan_directory_to_db_clean_vs_incremental() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("clean_test");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");
        fs::write(scan_dir.join("file1.txt"), "content1").expect("Failed to write file1");

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        // First scan (clean)
        let count1 = scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("First scan failed");
        assert_eq!(count1, 2); // scan_dir + file1.txt

        // Add another file
        fs::write(scan_dir.join("file2.txt"), "content2").expect("Failed to write file2");

        // Second scan (incremental - should upsert)
        let count2 = scan_directory_to_db(&mut database, &scan_dir, &[], false)
            .await
            .expect("Second scan failed");
        assert_eq!(count2, 3); // scan_dir + file1.txt + file2.txt
    }

    #[tokio::test]
    async fn test_scan_directory_to_db_exclusion_pattern_glob() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("exclude_glob");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");
        fs::write(scan_dir.join("keep.rs"), "fn main() {}").expect("Failed to write keep.rs");
        fs::write(scan_dir.join("skip1.log"), "log1").expect("Failed to write skip1.log");
        fs::write(scan_dir.join("skip2.log"), "log2").expect("Failed to write skip2.log");

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        let count = scan_directory_to_db(&mut database, &scan_dir, &["*.log".to_string()], true)
            .await
            .expect("Scan failed");

        // Should have: scan_dir + keep.rs = 2 (skip1.log and skip2.log excluded)
        assert_eq!(count, 2, "Expected 2 entries (dir + keep.rs), log files excluded");
    }

    // ── process_scan_result ───────────────────────────────────────

    #[test]
    fn test_process_scan_result_failed_returns_error() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");
        let result = ScanResult::Failed {
            label: "X:".to_string(),
            error: "Drive not found".to_string(),
        };
        let error = process_scan_result(&mut database, result, false).expect_err("Failed scan must propagate");
        assert!(error.to_string().contains("Drive not found"));
    }

    #[test]
    fn test_process_scan_result_success_inserts_entries() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");
        let volume_info = IndexedVolume::new("serial_proc".to_string(), "C:".to_string(), VolumeType::Local);
        let entries = vec![
            FileEntry {
                id: None,
                volume_id: 0,
                parent_id: None,
                name: "hello.txt".to_string(),
                full_path: "C:\\hello.txt".to_string(),
                is_directory: false,
                size: 10,
                created_time: None,
                modified_time: None,
                mft_reference: None,
            },
            FileEntry {
                id: None,
                volume_id: 0,
                parent_id: None,
                name: "world.txt".to_string(),
                full_path: "C:\\world.txt".to_string(),
                is_directory: false,
                size: 20,
                created_time: None,
                modified_time: None,
                mft_reference: None,
            },
        ];
        let result = ScanResult::Success {
            label: "C:".to_string(),
            volume_info,
            entries,
            elapsed: std::time::Duration::from_millis(50),
            current_usn: None,
        };
        let count = process_scan_result(&mut database, result, false).expect("process_scan_result failed");
        assert_eq!(count, 2, "Should insert 2 entries");

        let found = database.search_by_name("hello", 10).expect("Search failed");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "hello.txt");
    }

    #[test]
    fn test_process_scan_result_clean_scan_deletes_existing() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");

        // First, insert some entries under a volume
        let volume = IndexedVolume::new("serial_clean".to_string(), "D:".to_string(), VolumeType::Local);
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");
        let old_file = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "old_file.txt".to_string(),
            full_path: "D:\\old_file.txt".to_string(),
            is_directory: false,
            size: 100,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database
            .insert_files_batch(&[old_file])
            .expect("Failed to insert old file");

        // Verify old file exists
        let found = database.search_by_name("old_file", 10).expect("Search failed");
        assert_eq!(found.len(), 1, "Old file should exist before clean scan");

        // Now process a clean scan result with new entries only
        let volume_info = IndexedVolume::new("serial_clean".to_string(), "D:".to_string(), VolumeType::Local);
        let new_entries = vec![FileEntry {
            id: None,
            volume_id: 0,
            parent_id: None,
            name: "new_file.txt".to_string(),
            full_path: "D:\\new_file.txt".to_string(),
            is_directory: false,
            size: 200,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        }];
        let result = ScanResult::Success {
            label: "D:".to_string(),
            volume_info,
            entries: new_entries,
            elapsed: std::time::Duration::from_millis(30),
            current_usn: None,
        };
        let count = process_scan_result(&mut database, result, true).expect("process_scan_result failed");
        assert_eq!(count, 1, "Should insert 1 new entry");

        // Old file should be gone after clean scan
        let found_old = database.search_by_name("old_file", 10).expect("Search failed");
        assert!(found_old.is_empty(), "Old file should be deleted by clean scan");

        // New file should exist
        let found_new = database.search_by_name("new_file", 10).expect("Search failed");
        assert_eq!(found_new.len(), 1, "New file should be present after clean scan");
    }

    #[test]
    fn test_process_scan_result_incremental_no_usn_no_cleanup() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");

        // Insert an existing entry
        let volume = IndexedVolume::new("serial_inc".to_string(), "E:".to_string(), VolumeType::Local);
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");
        let existing = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "existing.txt".to_string(),
            full_path: "E:\\existing.txt".to_string(),
            is_directory: false,
            size: 50,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database
            .insert_files_batch(&[existing])
            .expect("Failed to insert existing file");

        // Process incremental scan (no USN = no USN-based cleanup)
        let volume_info = IndexedVolume::new("serial_inc".to_string(), "E:".to_string(), VolumeType::Local);
        let new_entries = vec![FileEntry {
            id: None,
            volume_id: 0,
            parent_id: None,
            name: "added.txt".to_string(),
            full_path: "E:\\added.txt".to_string(),
            is_directory: false,
            size: 75,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        }];
        let result = ScanResult::Success {
            label: "E:".to_string(),
            volume_info,
            entries: new_entries,
            elapsed: std::time::Duration::from_millis(25),
            current_usn: None,
        };
        let count = process_scan_result(&mut database, result, false).expect("process_scan_result failed");
        assert_eq!(count, 1, "Should insert 1 new entry");

        // Both old and new files should exist (incremental, no cleanup)
        let found_existing = database.search_by_name("existing", 10).expect("Search failed");
        assert_eq!(
            found_existing.len(),
            1,
            "Existing file should remain in incremental mode"
        );

        let found_added = database.search_by_name("added", 10).expect("Search failed");
        assert_eq!(found_added.len(), 1, "New file should be added");
    }

    #[test]
    fn test_process_scan_result_creates_volume() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");

        let volume_info = IndexedVolume::new("new_vol_serial".to_string(), "F:".to_string(), VolumeType::Ntfs);
        let result = ScanResult::Success {
            label: "F:".to_string(),
            volume_info,
            entries: Vec::new(),
            elapsed: std::time::Duration::from_millis(5),
            current_usn: None,
        };
        process_scan_result(&mut database, result, false).expect("process_scan_result failed");

        let stats = database.get_stats().expect("Failed to get stats");
        assert_eq!(stats.volume_count, 1, "Volume should be created by process_scan_result");
    }

    #[test]
    fn test_process_scan_result_stores_usn() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");

        let volume_info = IndexedVolume::new("usn_serial".to_string(), "G:".to_string(), VolumeType::Ntfs);
        let result = ScanResult::Success {
            label: "G:".to_string(),
            volume_info,
            entries: Vec::new(),
            elapsed: std::time::Duration::from_millis(10),
            current_usn: Some(99999),
        };
        process_scan_result(&mut database, result, false).expect("process_scan_result failed");

        let usn = database.get_volume_last_usn('G').expect("Failed to get USN");
        assert_eq!(usn, Some(99999), "USN should be stored after scan");
    }

    #[test]
    fn test_process_scan_result_sets_volume_id_on_entries() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");

        let volume_info = IndexedVolume::new("vid_serial".to_string(), "H:".to_string(), VolumeType::Local);
        let entries = vec![FileEntry {
            id: None,
            volume_id: 0, // Will be overwritten
            parent_id: None,
            name: "assigned.txt".to_string(),
            full_path: "H:\\assigned.txt".to_string(),
            is_directory: false,
            size: 42,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        }];
        let result = ScanResult::Success {
            label: "H:".to_string(),
            volume_info,
            entries,
            elapsed: std::time::Duration::from_millis(5),
            current_usn: None,
        };
        let count = process_scan_result(&mut database, result, false).expect("process_scan_result failed");
        assert_eq!(count, 1);

        // The entry should be searchable, which means volume_id was set correctly
        let found = database.search_by_name("assigned", 10).expect("Search failed");
        assert_eq!(found.len(), 1, "Entry should be findable after volume_id assignment");
    }

    #[test]
    fn test_process_scan_result_empty_entries() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");

        let volume_info = IndexedVolume::new("empty_serial".to_string(), "I:".to_string(), VolumeType::Ntfs);
        let result = ScanResult::Success {
            label: "I:".to_string(),
            volume_info,
            entries: Vec::new(),
            elapsed: std::time::Duration::from_millis(1),
            current_usn: Some(500),
        };
        let count = process_scan_result(&mut database, result, true).expect("process_scan_result failed");
        assert_eq!(count, 0, "Empty entries should return 0 count");
    }

    // ── scan_path_directory ───────────────────────────────────────

    #[tokio::test]
    async fn test_scan_path_directory_success() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("scan_path_test");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");
        fs::write(scan_dir.join("doc.txt"), "hello").expect("Failed to write doc.txt");
        fs::write(scan_dir.join("image.png"), "fake png").expect("Failed to write image.png");

        let label = scan_dir.to_string_lossy().into_owned();
        let scope = Arc::new(IndexScope::default());

        let result = scan_path_directory(scan_dir.clone(), label.clone(), scope).await;
        match result {
            ScanResult::Success {
                label: result_label,
                volume_info,
                entries,
                current_usn,
                ..
            } => {
                assert_eq!(result_label, label);
                assert!(current_usn.is_none(), "Directory scan should have no USN");
                // scan_dir + doc.txt + image.png = 3 entries
                assert_eq!(entries.len(), 3, "Should have 3 entries (1 dir + 2 files)");
                assert_eq!(volume_info.volume_type, VolumeType::Local);
            }
            ScanResult::Failed { error, .. } => panic!("Expected Success, got Failed: {error}"),
        }
    }

    #[tokio::test]
    async fn test_scan_path_directory_with_exclusions() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("scan_path_exclude");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");
        fs::write(scan_dir.join("keep.txt"), "keep").expect("Failed to write keep.txt");
        fs::write(scan_dir.join("skip.bak"), "skip").expect("Failed to write skip.bak");

        let label = scan_dir.to_string_lossy().into_owned();
        let scope = Arc::new(IndexScope::new(Vec::new(), Vec::new(), vec!["*.bak".to_string()]));

        let result = scan_path_directory(scan_dir, label, scope).await;
        match result {
            ScanResult::Success { entries, .. } => {
                // scan_dir + keep.txt = 2 entries (skip.bak excluded)
                assert_eq!(entries.len(), 2, "Should have 2 entries (.bak excluded)");
                let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
                assert!(names.contains(&"keep.txt"), "keep.txt should be present");
                assert!(!names.contains(&"skip.bak"), "skip.bak should be excluded");
            }
            ScanResult::Failed { error, .. } => panic!("Expected Success, got Failed: {error}"),
        }
    }

    #[tokio::test]
    async fn test_scan_path_directory_nonexistent_path() {
        let temp = tempdir().expect("Failed to create temp directory");
        let path = temp.path().join("missing_directory_for_testing");
        let label = path.to_string_lossy().into_owned();
        let scope = Arc::new(IndexScope::default());

        let result = scan_path_directory(path, label, scope).await;
        match result {
            ScanResult::Failed { label, error } => {
                assert!(!label.is_empty(), "Label should be preserved in failed result");
                assert!(!error.is_empty(), "Error message should describe the failure");
            }
            ScanResult::Success { entries, .. } => {
                // On some platforms scan_directory may succeed with an empty result
                // instead of returning an error for nonexistent paths.
                assert!(
                    entries.is_empty(),
                    "Nonexistent path should produce no entries if it does not error"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_scan_path_directory_empty_dir() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("empty_scan");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");

        let label = scan_dir.to_string_lossy().into_owned();
        let scope = Arc::new(IndexScope::default());

        let result = scan_path_directory(scan_dir, label, scope).await;
        match result {
            ScanResult::Success { entries, .. } => {
                // Just the root directory
                assert_eq!(entries.len(), 1, "Empty dir should have 1 entry (itself)");
                assert!(entries[0].is_directory, "Single entry should be the directory");
            }
            ScanResult::Failed { error, .. } => panic!("Expected Success, got Failed: {error}"),
        }
    }

    // ── prune_non_ntfs_volumes ────────────────────────────────────

    #[test]
    fn test_prune_non_ntfs_volumes_empty_list() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        // Should return immediately without error
        prune_non_ntfs_volumes(&database, &[], 0, false);
    }

    #[test]
    fn test_prune_non_ntfs_volumes_nonexistent_volume_ids() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        // Volume IDs that don't exist - should not panic
        prune_non_ntfs_volumes(&database, &[999, 1000], 0, false);
    }

    // ── extract_drive_letter edge cases ───────────────────────────

    #[test]
    fn test_extract_drive_letter_empty_path() {
        assert_eq!(extract_drive_letter(Path::new("")), None);
    }

    #[test]
    fn test_extract_drive_letter_single_char() {
        assert_eq!(extract_drive_letter(Path::new("C")), None);
    }

    #[test]
    fn test_extract_drive_letter_numeric_prefix() {
        assert_eq!(
            extract_drive_letter(Path::new("1:")),
            None,
            "Numeric prefix should not be a valid drive letter"
        );
    }

    #[test]
    fn test_extract_drive_letter_lowercase_normalized() {
        assert_eq!(
            extract_drive_letter(Path::new("d:\\Users")),
            Some('D'),
            "Lowercase drive letters should be uppercased"
        );
    }

    #[test]
    fn test_extract_drive_letter_just_colon() {
        assert_eq!(extract_drive_letter(Path::new(":")), None);
    }

    // ── is_drive_letter_path edge cases ───────────────────────────

    #[test]
    fn test_is_drive_letter_path_empty() {
        assert!(!is_drive_letter_path(Path::new("")));
    }

    #[test]
    fn test_is_drive_letter_path_dot() {
        assert!(!is_drive_letter_path(Path::new(".")));
    }

    #[test]
    fn test_is_drive_letter_path_just_letter() {
        assert!(!is_drive_letter_path(Path::new("C")));
    }

    // ── is_path_accessible edge cases ─────────────────────────────

    #[test]
    fn test_is_path_accessible_empty_path() {
        assert!(!is_path_accessible(Path::new("")));
    }

    #[test]
    fn test_is_path_accessible_relative_nonexistent() {
        assert!(!is_path_accessible(Path::new("definitely_not_a_real_path_xyz123")));
    }

    #[test]
    fn test_is_path_accessible_drive_letter_fallback_inaccessible() {
        // A drive letter path that doesn't exist should exercise the read_dir fallback
        assert!(!is_path_accessible(Path::new("Q:\\")));
    }

    // ── create_directory_volume_info edge cases ───────────────────

    #[test]
    fn test_create_directory_volume_info_local_type() {
        let path = Path::new("D:\\Projects\\MyApp");
        let volume = create_directory_volume_info(path);

        assert_eq!(volume.volume_type, VolumeType::Local);
        assert_eq!(volume.serial_number, "path:D:\\Projects\\MyApp");
        assert_eq!(volume.mount_point, "D:\\Projects\\MyApp");
        assert!(volume.is_online);
        assert!(volume.id.is_none());
        assert!(volume.last_usn.is_none());
    }

    #[test]
    fn test_create_directory_volume_info_unc_is_network() {
        let path = Path::new("\\\\nas\\share\\docs");
        let volume = create_directory_volume_info(path);

        assert_eq!(volume.volume_type, VolumeType::Network);
        assert_eq!(volume.serial_number, "path:\\\\nas\\share\\docs");
        assert_eq!(volume.mount_point, "\\\\nas\\share\\docs");
    }

    // ── scan_directory_to_db additional edge cases ────────────────

    #[tokio::test]
    async fn test_scan_directory_to_db_clean_scan_removes_deleted_files() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("clean_delete_test");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        // First scan with two files
        fs::write(scan_dir.join("keep.txt"), "keep").expect("Failed to write keep.txt");
        fs::write(scan_dir.join("remove.txt"), "remove").expect("Failed to write remove.txt");
        let count1 = scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("First scan failed");
        assert_eq!(count1, 3, "Expected 3 entries (dir + 2 files)");

        // Delete one file from disk
        fs::remove_file(scan_dir.join("remove.txt")).expect("Failed to remove file");

        // Clean scan should reflect the deletion
        let count2 = scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("Second scan failed");
        assert_eq!(count2, 2, "Expected 2 entries after deleting one file");

        // Verify the removed file is no longer in the database
        let found = database.search_by_name("remove", 10).expect("Search failed");
        assert!(
            found.is_empty(),
            "Deleted file should not be in database after clean scan"
        );
    }

    #[tokio::test]
    async fn test_scan_directory_to_db_incremental_scan_removes_vanished_entries() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("incremental_delete_test");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        fs::write(scan_dir.join("old.txt"), "old").expect("Failed to write old.txt");
        scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("Initial scan failed");

        fs::rename(scan_dir.join("old.txt"), scan_dir.join("new.txt")).expect("Failed to rename");

        // Incremental explicit directory rescan must remove old.txt and index new.txt.
        scan_directory_to_db(&mut database, &scan_dir, &[], false)
            .await
            .expect("Incremental rescan failed");

        assert!(
            database.search_by_name("old.txt", 10).unwrap().is_empty(),
            "vanished file must be removed by explicit incremental rescan"
        );
        assert_eq!(database.search_by_name("new.txt", 10).unwrap().len(), 1);
    }

    #[test]
    fn incremental_walk_reconcile_preserves_unreadable_subtrees_siblings_and_concurrent_inserts() {
        struct FailingChildReader {
            blocked_dir: PathBuf,
        }

        impl filefind_common::walk::DirectoryReader for FailingChildReader {
            fn read_directory(
                &self,
                directory: &Path,
                include: &(dyn Fn(&Path) -> bool + Sync),
            ) -> std::io::Result<Vec<std::io::Result<filefind_common::walk::DirectoryItem>>> {
                if directory == self.blocked_dir {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "simulated unreadable subdirectory",
                    ));
                }
                filefind_common::walk::FileSystemReader.read_directory(directory, include)
            }
        }

        let temp = tempdir().unwrap();
        let scan_dir = temp.path().join("root");
        let sibling_dir = temp.path().join("sibling");
        let readable_sub = scan_dir.join("readable");
        let restricted_sub = scan_dir.join("restricted");
        fs::create_dir_all(&readable_sub).unwrap();
        fs::create_dir_all(&restricted_sub).unwrap();
        fs::create_dir_all(&sibling_dir).unwrap();

        fs::write(readable_sub.join("vanished.txt"), "old").unwrap();
        fs::write(readable_sub.join("kept.txt"), "stay").unwrap();
        fs::write(restricted_sub.join("secret.txt"), "locked").unwrap();
        fs::write(sibling_dir.join("other.txt"), "sibling").unwrap();

        let mut database = Database::open_in_memory().unwrap();
        let scope = IndexScope::default();

        // Seed both roots with clean scans.
        let root_vol = database
            .upsert_volume(&create_directory_volume_info(&scan_dir))
            .unwrap();
        let sibling_vol = database
            .upsert_volume(&create_directory_volume_info(&sibling_dir))
            .unwrap();
        let initial_root = filefind_common::walk::walk_directory_report(&scan_dir, &scope).unwrap();
        apply_directory_walk_report(&mut database, root_vol, &scan_dir, initial_root, true, 0).unwrap();
        let initial_sibling = filefind_common::walk::walk_directory_report(&sibling_dir, &scope).unwrap();
        apply_directory_walk_report(&mut database, sibling_vol, &sibling_dir, initial_sibling, true, 0).unwrap();

        // Capture max_id before rescan, remove readable/vanished.txt, and simulate a concurrent insert.
        let max_id_before_scan = max_file_id_before_scan(&database);
        fs::remove_file(readable_sub.join("vanished.txt")).unwrap();
        let concurrent_path = readable_sub.join("concurrent.txt");
        database
            .insert_file(&FileEntry::new(
                root_vol,
                "concurrent.txt".to_string(),
                concurrent_path.to_string_lossy().into_owned(),
                false,
            ))
            .unwrap();

        // Walk with `restricted` unreadable, then reconcile incrementally.
        let reader = FailingChildReader {
            blocked_dir: restricted_sub.clone(),
        };
        let walk_report = filefind_common::walk::walk_directory_report_with(&scan_dir, &scope, &reader, 2).unwrap();
        assert_eq!(walk_report.incomplete_directories, vec![restricted_sub]);
        apply_directory_walk_report(
            &mut database,
            root_vol,
            &scan_dir,
            walk_report,
            false,
            max_id_before_scan,
        )
        .unwrap();

        assert_eq!(
            database.search_by_name("vanished.txt", 10).unwrap(),
            Vec::<FileEntry>::new()
        );
        assert_eq!(database.search_by_name("kept.txt", 10).unwrap().len(), 1);
        assert_eq!(
            database.search_by_name("secret.txt", 10).unwrap().len(),
            1,
            "entries inside an unreadable child directory must not be pruned"
        );
        assert_eq!(
            database.search_by_name("concurrent.txt", 10).unwrap().len(),
            1,
            "entries inserted after scan start must not be pruned"
        );
        assert_eq!(
            database.search_by_name("other.txt", 10).unwrap().len(),
            1,
            "sibling root entries must stay untouched"
        );
    }

    #[tokio::test]
    async fn test_scan_directory_to_db_multiple_exclusion_patterns() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("multi_exclude");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");

        fs::write(scan_dir.join("code.rs"), "fn main() {}").expect("Failed to write code.rs");
        fs::write(scan_dir.join("notes.tmp"), "temp").expect("Failed to write notes.tmp");
        fs::write(scan_dir.join("debug.log"), "log entry").expect("Failed to write debug.log");
        fs::write(scan_dir.join("data.bak"), "backup").expect("Failed to write data.bak");

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        let exclusions = vec!["*.tmp".to_string(), "*.log".to_string(), "*.bak".to_string()];
        let count = scan_directory_to_db(&mut database, &scan_dir, &exclusions, true)
            .await
            .expect("Scan failed");

        // Should have: scan_dir + code.rs = 2
        assert_eq!(
            count, 2,
            "Only code.rs and dir should remain after multi-pattern exclusion"
        );

        let found = database.search_by_name("code", 10).expect("Search failed");
        assert_eq!(found.len(), 1, "code.rs should be present");
    }

    #[tokio::test]
    async fn test_scan_directory_to_db_preserves_directory_flag() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("dir_flag_test");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");
        fs::create_dir(scan_dir.join("child_dir")).expect("Failed to create child_dir");
        fs::write(scan_dir.join("file.txt"), "content").expect("Failed to write file.txt");

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("Scan failed");

        let dirs = database.search_by_name("child_dir", 10).expect("Search failed");
        assert_eq!(dirs.len(), 1);
        assert!(dirs[0].is_directory, "child_dir should be marked as directory");

        let files = database.search_by_name("file.txt", 10).expect("Search failed");
        assert_eq!(files.len(), 1);
        assert!(!files[0].is_directory, "file.txt should not be marked as directory");
    }

    #[tokio::test]
    async fn test_scan_directory_to_db_unicode_filenames() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("unicode_test");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");
        fs::write(scan_dir.join("日本語.txt"), "japanese").expect("Failed to write unicode file");
        fs::write(scan_dir.join("café.txt"), "french").expect("Failed to write accented file");

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        let count = scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("Scan failed");
        assert_eq!(count, 3, "Expected dir + 2 unicode files");

        let found = database.search_by_name("日本語", 10).expect("Search failed");
        assert_eq!(found.len(), 1, "Should find Japanese filename");

        let found = database.search_by_name("café", 10).expect("Search failed");
        assert_eq!(found.len(), 1, "Should find accented filename");
    }

    #[tokio::test]
    async fn test_scan_directory_to_db_deeply_nested() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("deep_nest");
        let deep = scan_dir.join("l1").join("l2").join("l3").join("l4").join("l5");
        fs::create_dir_all(&deep).expect("Failed to create deeply nested dirs");
        fs::write(deep.join("leaf.txt"), "leaf").expect("Failed to write leaf.txt");

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        let count = scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("Scan failed");
        // scan_dir + l1 + l2 + l3 + l4 + l5 + leaf.txt = 7
        assert_eq!(count, 7, "Expected 6 directories + 1 file");

        let found = database.search_by_name("leaf", 10).expect("Search failed");
        assert_eq!(found.len(), 1);
        assert!(
            found[0].full_path.contains("l5"),
            "Leaf file path should contain deepest dir"
        );
    }

    #[tokio::test]
    async fn test_scan_directory_to_db_repeated_scans_idempotent_count() {
        let temp = tempdir().expect("Failed to create temp directory");
        let scan_dir = temp.path().join("idempotent_test");
        fs::create_dir(&scan_dir).expect("Failed to create scan directory");
        fs::write(scan_dir.join("stable.txt"), "stable").expect("Failed to write stable.txt");

        let db_path = temp.path().join("test.db");
        let mut database = Database::open(&db_path).expect("Failed to open database");

        let count1 = scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("First scan failed");
        let count2 = scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("Second scan failed");
        let count3 = scan_directory_to_db(&mut database, &scan_dir, &[], true)
            .await
            .expect("Third scan failed");

        assert_eq!(count1, count2, "Repeated clean scans should return same count");
        assert_eq!(count2, count3, "Repeated clean scans should return same count");
    }

    // ── collect_paths_to_scan edge cases ──────────────────────────

    #[test]
    fn test_collect_paths_to_scan_empty_config_paths() {
        let mut config = Config::default();
        config.daemon.paths = Vec::new();
        // With empty paths, it auto-detects NTFS volumes.
        // We can't predict the result, but it should not panic.
        let _result = collect_paths_to_scan(&config);
    }

    #[test]
    fn test_collect_paths_to_scan_single_nonexistent() {
        let mut config = Config::default();
        let temp = tempdir().expect("Failed to create temp directory");
        config.daemon.paths = vec![temp.path().join("missing_single_path").to_string_lossy().to_string()];
        let result = collect_paths_to_scan(&config);
        assert!(result.is_none(), "Single nonexistent path should return None");
    }

    // ── categorize_paths edge cases ───────────────────────────────

    #[test]
    fn test_categorize_paths_single_accessible_dir() {
        let temp = tempdir().expect("Failed to create temp directory");
        let temp_path = temp.path().to_string_lossy().to_string();
        let categorized = categorize_paths(vec![temp_path]);
        assert_eq!(categorized.task_count(), 1);
        assert_eq!(categorized.ntfs_drive_roots, [] as [char; 0]);
        assert_eq!(categorized.unc_paths, [] as [std::path::PathBuf; 0]);
        assert_eq!(categorized.mapped_network_drives, [] as [PathBuf; 0]);
    }

    #[test]
    fn test_categorize_paths_all_nonexistent() {
        let temp = tempdir().expect("Failed to create temp directory");
        let categorized = categorize_paths(vec![
            temp.path().join("fake_path_one").to_string_lossy().to_string(),
            temp.path().join("fake_path_two").to_string_lossy().to_string(),
            temp.path().join("fake_path_three").to_string_lossy().to_string(),
        ]);
        assert_eq!(categorized.task_count(), 0);
        assert_eq!(categorized.ntfs_drive_roots, [] as [char; 0]);
        assert!(categorized.local_paths_by_drive.is_empty());
        assert_eq!(categorized.mapped_network_drives, [] as [PathBuf; 0]);
        assert_eq!(categorized.unc_paths, [] as [std::path::PathBuf; 0]);
    }

    #[test]
    fn test_categorize_paths_duplicate_paths() {
        let temp = tempdir().expect("Failed to create temp directory");
        let temp_path = temp.path().to_string_lossy().to_string();
        let categorized = categorize_paths(vec![temp_path.clone(), temp_path]);

        // Both paths are on the same drive, so they get grouped together
        let drive_letter = extract_drive_letter(temp.path());
        if let Some(letter) = drive_letter {
            let paths = categorized
                .local_paths_by_drive
                .get(&letter)
                .expect("Should have paths for this drive");
            assert_eq!(
                paths.len(),
                2,
                "Duplicate paths are both stored (dedup is caller's job)"
            );
        }
    }

    // ── should_clean_scan edge cases ──────────────────────────────

    #[test]
    fn test_should_clean_scan_with_volumes_only() {
        let config = Config::default();
        let database = Database::open_in_memory().expect("Failed to open in-memory database");

        // Create a volume but insert no files or directories
        let volume = IndexedVolume::new("vol_only".to_string(), "V:".to_string(), VolumeType::Ntfs);
        database.upsert_volume(&volume).expect("Failed to upsert volume");

        let result = should_clean_scan(&database, &config).expect("should_clean_scan failed");
        assert!(
            result,
            "Database with volumes but no files or directories should trigger clean scan"
        );
    }

    #[test]
    fn test_should_clean_scan_default_config_empty_db() {
        let config = Config::default();
        assert!(
            !config.daemon.force_clean_scan,
            "Default config should not force clean scan"
        );
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let result = should_clean_scan(&database, &config).expect("should_clean_scan failed");
        assert!(result, "Empty database always triggers clean scan");
    }

    // ── CategorizedPaths::task_count edge cases ───────────────────

    #[test]
    fn test_task_count_all_categories_populated() {
        let mut local = HashMap::new();
        local.insert('C', vec!["C:\\Data".to_string()]);
        local.insert('D', vec!["D:\\Stuff".to_string(), "D:\\More".to_string()]);
        let paths = CategorizedPaths {
            ntfs_drive_roots: vec!['E', 'F', 'G'],
            local_paths_by_drive: local,
            mapped_network_drives: vec![PathBuf::from("X:\\"), PathBuf::from("Y:\\")],
            unc_paths: vec![
                PathBuf::from("\\\\server1\\share"),
                PathBuf::from("\\\\server2\\share"),
                PathBuf::from("\\\\server3\\share"),
            ],
            plain_directories: Vec::new(),
            inaccessible_paths: Vec::new(),
        };
        // 3 NTFS roots + 2 local drive groups + 2 mapped drives + 3 UNC = 10
        assert_eq!(paths.task_count(), 10);
    }

    #[test]
    fn test_task_count_only_unc() {
        let paths = CategorizedPaths {
            ntfs_drive_roots: Vec::new(),
            local_paths_by_drive: HashMap::new(),
            mapped_network_drives: Vec::new(),
            unc_paths: vec![PathBuf::from("\\\\server\\share")],
            plain_directories: Vec::new(),
            inaccessible_paths: Vec::new(),
        };
        assert_eq!(paths.task_count(), 1);
    }

    #[test]
    fn test_task_count_only_mapped() {
        let paths = CategorizedPaths {
            ntfs_drive_roots: Vec::new(),
            local_paths_by_drive: HashMap::new(),
            mapped_network_drives: vec![PathBuf::from("Z:\\")],
            unc_paths: Vec::new(),
            plain_directories: Vec::new(),
            inaccessible_paths: Vec::new(),
        };
        assert_eq!(paths.task_count(), 1);
    }
}

#[cfg(test)]
#[cfg(not(windows))]
mod test_unix_root_validation {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn empty_config_fails_with_config_path_and_example() {
        let error = validate_configured_roots(&Config::default()).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("No index paths configured"), "{message}");
        assert!(message.contains("[daemon]"), "{message}");
        assert!(message.contains("paths ="), "{message}");
    }

    #[test]
    fn relative_path_is_rejected_on_unix() {
        let mut config = Config::default();
        config.daemon.paths = vec!["relative/dir".to_string()];
        let error = validate_configured_roots(&config).unwrap_err();
        assert!(error.to_string().contains("absolute"), "{error:#}");
    }

    #[tokio::test]
    async fn missing_explicit_scan_path_returns_error() {
        let temp = tempdir().unwrap();
        let mut database = Database::open_in_memory().unwrap();
        let missing = temp.path().join("does-not-exist");

        let result = scan_single_path(&mut database, &missing, &Config::default()).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn partial_inaccessible_root_still_indexes_readable_root_and_reports_error() {
        let temp = tempdir().unwrap();
        let readable = temp.path().join("readable");
        let missing = temp.path().join("missing");
        fs::create_dir(&readable).unwrap();
        fs::write(readable.join("found.txt"), "hello").unwrap();

        let mut config = Config::default();
        config.daemon.paths = vec![
            readable.to_string_lossy().into_owned(),
            missing.to_string_lossy().into_owned(),
        ];

        let mut database = Database::open_in_memory().unwrap();
        let result = scan_configured_paths(&mut database, &config).await;
        assert!(result.is_err(), "missing configured root should report partial failure");
        assert!(
            database
                .get_file_by_path(&readable.join("found.txt").to_string_lossy())
                .unwrap()
                .is_some(),
            "readable root must still be indexed"
        );
    }
}

#[cfg(test)]
mod test_stale_entry_cleanup {
    use std::cell::Cell;

    use super::*;

    /// USN stored by the previous scan of the photo drive.
    const PREVIOUS_USN: i64 = 100;

    /// USN at the start of the new scan.
    const CURRENT_USN: i64 = 900;

    /// A photo drive index from a previous scan, holding a deleted and a kept video.
    fn previous_index() -> Database {
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("PHOTO-DRIVE".into(), "G:".into(), VolumeType::Ntfs))
            .unwrap();
        database.update_volume_usn(volume_id, PREVIOUS_USN).unwrap();
        for (path, reference) in [("G:\\Data\\deleted.mkv", 10), ("G:\\Data\\kept.mkv", 11)] {
            let mut entry = FileEntry::new(volume_id, path.rsplit('\\').next().unwrap().into(), path.into(), false);
            entry.mft_reference = Some(reference);
            database.insert_file(&entry).unwrap();
        }
        database
    }

    /// The new scan of the photo drive, which no longer finds the deleted video.
    fn new_scan() -> ScanResult {
        let entries = [("G:\\Data\\kept.mkv", 11), ("G:\\Data\\added.mkv", 12)]
            .map(|(path, reference)| {
                let mut entry = FileEntry::new(0, path.rsplit('\\').next().unwrap().into(), path.into(), false);
                entry.mft_reference = Some(reference);
                entry
            })
            .to_vec();
        ScanResult::Success {
            label: "G:\\Data".into(),
            volume_info: IndexedVolume::new("PHOTO-DRIVE".into(), "G:".into(), VolumeType::Ntfs),
            entries,
            elapsed: std::time::Duration::from_millis(5),
            current_usn: Some(CURRENT_USN),
        }
    }

    /// Every indexed path, sorted.
    fn indexed_paths(database: &Database) -> Vec<String> {
        database
            .search_by_path("", 100)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect()
    }

    #[test]
    fn deleted_references_from_the_journal_remove_stale_entries() {
        let mut database = previous_index();
        let read_cursor = Cell::new(None);
        let count = process_scan_result_with(&mut database, new_scan(), false, |drive_letter, last_usn| {
            read_cursor.set(Some((drive_letter, last_usn)));
            Ok(vec![10])
        })
        .unwrap();

        assert_eq!(count, 2);
        assert_eq!(read_cursor.get(), Some(('G', PREVIOUS_USN)));
        assert_eq!(indexed_paths(&database), ["G:\\Data\\added.mkv", "G:\\Data\\kept.mkv"]);
        assert_eq!(database.get_volume_last_usn('G').unwrap(), Some(CURRENT_USN));
    }

    #[test]
    fn unreadable_journal_replaces_the_volume_entries_with_the_new_scan() {
        let mut database = previous_index();
        let count = process_scan_result_with(&mut database, new_scan(), false, |_, _| {
            anyhow::bail!("Failed to read USN Journal for G: full rescan required")
        })
        .unwrap();

        assert_eq!(count, 2);
        assert_eq!(indexed_paths(&database), ["G:\\Data\\added.mkv", "G:\\Data\\kept.mkv"]);
        assert_eq!(database.get_volume_last_usn('G').unwrap(), Some(CURRENT_USN));
    }
}

#[cfg(test)]
mod test_incremental_ntfs_reconciliation {
    use super::*;

    const PREVIOUS_USN: i64 = 1_000;
    const CURRENT_USN: i64 = 2_000;
    const REASON_CREATE: u32 = 0x0000_0100;
    const REASON_DELETE: u32 = 0x0000_0200;
    const REASON_RENAME_OLD: u32 = 0x0000_1000;
    const REASON_RENAME_NEW: u32 = 0x0000_2000;

    fn make_entry(volume_id: i64, path: &str, reference: u64, is_directory: bool) -> FileEntry {
        let name = path.rsplit('\\').next().unwrap().to_string();
        let mut entry = FileEntry::new(volume_id, name, path.to_string(), is_directory);
        entry.mft_reference = Some(reference);
        entry
    }

    fn make_change(usn: i64, reference: u64, name: &str, reason: u32, is_directory: bool) -> UsnChange {
        UsnChange {
            usn,
            file_reference: reference,
            parent_reference: 5,
            name: name.to_string(),
            reason,
            attributes: if is_directory { 0x10 } else { 0x20 },
            is_directory,
        }
    }

    fn seed_volume(entries: &[(&str, u64, bool)]) -> Database {
        let mut database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("NTFS-VOL".into(), "G:".into(), VolumeType::Ntfs))
            .unwrap();
        database.update_volume_usn(volume_id, PREVIOUS_USN).unwrap();
        let file_entries: Vec<FileEntry> = entries
            .iter()
            .map(|&(path, reference, is_directory)| make_entry(volume_id, path, reference, is_directory))
            .collect();
        database.insert_files_batch(&file_entries).unwrap();
        database
    }

    fn scan_result(entries: &[(&str, u64, bool)]) -> ScanResult {
        let file_entries = entries
            .iter()
            .map(|&(path, reference, is_directory)| make_entry(0, path, reference, is_directory))
            .collect();
        ScanResult::Success {
            label: "G:".into(),
            volume_info: IndexedVolume::new("NTFS-VOL".into(), "G:".into(), VolumeType::Ntfs),
            entries: file_entries,
            elapsed: std::time::Duration::from_millis(5),
            current_usn: Some(CURRENT_USN),
        }
    }

    fn indexed_paths(database: &Database) -> Vec<String> {
        let mut paths: Vec<String> = database
            .search_by_path("", 100)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn incremental_scan_evicts_old_path_of_offline_renamed_file_within_scope() {
        let mut database = seed_volume(&[("G:\\Data\\old.mkv", 10, false), ("G:\\Data\\kept.mkv", 11, false)]);
        let result = scan_result(&[("G:\\Data\\renamed.mkv", 10, false), ("G:\\Data\\kept.mkv", 11, false)]);

        process_scan_result_with(&mut database, result, false, |_, _| Ok(Vec::new())).unwrap();

        assert_eq!(
            indexed_paths(&database),
            vec!["G:\\Data\\kept.mkv", "G:\\Data\\renamed.mkv"]
        );
    }

    #[test]
    fn incremental_scan_evicts_old_path_when_mft_slot_reused_in_scope() {
        let mut database = seed_volume(&[("G:\\Data\\deleted.mkv", 10, false), ("G:\\Data\\kept.mkv", 11, false)]);
        let result = scan_result(&[("G:\\Data\\reused.mkv", 10, false), ("G:\\Data\\kept.mkv", 11, false)]);
        let changes = [
            make_change(1_010, 10, "deleted.mkv", REASON_DELETE, false),
            make_change(1_020, 10, "reused.mkv", REASON_CREATE, false),
        ];

        process_scan_result_with(&mut database, result, false, |_, _| {
            Ok(stale_candidate_references(&changes))
        })
        .unwrap();

        assert_eq!(
            indexed_paths(&database),
            vec!["G:\\Data\\kept.mkv", "G:\\Data\\reused.mkv"]
        );
    }

    #[test]
    fn incremental_scan_evicts_offline_rename_and_slot_reuse_outside_scope() {
        let mut database = seed_volume(&[
            ("G:\\Data\\moved_out.mkv", 10, false),
            ("G:\\Data\\reused_outside.mkv", 20, false),
            ("G:\\Data\\kept.mkv", 11, false),
        ]);
        let result = scan_result(&[("G:\\Data\\kept.mkv", 11, false)]);
        let changes = [
            make_change(1_010, 10, "moved_out.mkv", REASON_RENAME_OLD, false),
            make_change(1_020, 10, "moved_out.mkv", REASON_RENAME_NEW, false),
            make_change(1_030, 20, "reused_outside.mkv", REASON_DELETE, false),
            make_change(1_040, 20, "excluded.tmp", REASON_CREATE, false),
        ];

        process_scan_result_with(&mut database, result, false, |_, _| {
            Ok(stale_candidate_references(&changes))
        })
        .unwrap();

        assert_eq!(indexed_paths(&database), vec!["G:\\Data\\kept.mkv"]);
    }

    #[test]
    fn incremental_scan_evicts_subtree_of_directory_renamed_outside_scope() {
        let mut database = seed_volume(&[
            ("G:\\Data\\Album", 100, true),
            ("G:\\Data\\Album\\photo.jpg", 101, false),
            ("G:\\Data\\kept.mkv", 11, false),
        ]);
        let result = scan_result(&[("G:\\Data\\kept.mkv", 11, false)]);
        let changes = [
            make_change(1_010, 100, "Album", REASON_RENAME_OLD, true),
            make_change(1_020, 100, "Album", REASON_RENAME_NEW, true),
        ];

        process_scan_result_with(&mut database, result, false, |_, _| {
            Ok(stale_candidate_references(&changes))
        })
        .unwrap();

        assert_eq!(indexed_paths(&database), vec!["G:\\Data\\kept.mkv"]);
    }

    #[test]
    fn filter_entries_enforces_configured_root_scope() {
        let entries = [
            "C:\\Docs\\keep.txt",
            "C:\\DocsBackup\\outside.txt",
            "C:\\Docs\\skip.tmp",
        ]
        .into_iter()
        .map(|path| FileEntry::new(1, "file".into(), path.into(), false))
        .collect();
        let scope = IndexScope::new(vec!["C:\\Docs".into()], Vec::new(), vec!["*.tmp".into()]);

        let filtered = filter_included_entries(entries, &scope, Some("C:"));
        let paths: Vec<&str> = filtered.iter().map(|entry| entry.full_path.as_str()).collect();
        assert_eq!(paths, vec!["C:\\Docs\\keep.txt"]);
    }

    #[test]
    fn apply_mft_scan_output_honors_clean_scan_and_scope_inclusion() {
        let mut database = seed_volume(&[("G:\\Data\\stale.mkv", 10, false), ("G:\\Data\\kept.mkv", 11, false)]);
        let output = NtfsScanOutput {
            volume_info: IndexedVolume::new("NTFS-VOL".into(), "G:".into(), VolumeType::Ntfs),
            entries: vec![
                make_entry(0, "G:\\Data\\kept.mkv", 11, false),
                make_entry(0, "G:\\Data\\ignored.tmp", 12, false),
                make_entry(0, "G:\\DataBackup\\outside.mkv", 13, false),
            ],
            current_usn: Some(CURRENT_USN),
        };
        let scope = IndexScope::new(vec!["G:\\Data".into()], Vec::new(), vec!["*.tmp".into()]);

        let count = apply_mft_scan_output(
            &mut database,
            output,
            "G:\\Data".into(),
            std::time::Duration::from_millis(5),
            &scope,
            true,
            |_, _, _| Ok(Vec::new()),
        )
        .unwrap();

        assert_eq!(count, 1);
        assert_eq!(indexed_paths(&database), vec!["G:\\Data\\kept.mkv"]);
    }

    #[test]
    fn targeted_subtree_scan_preserves_sibling_rows_and_volume_usn_bookmark() {
        let mut database = seed_volume(&[
            ("G:\\Data\\stale.mkv", 10, false),
            ("G:\\Data\\kept.mkv", 11, false),
            ("G:\\DataBackup\\neighbor.mkv", 20, false),
            ("G:\\Other\\sibling.mkv", 30, false),
        ]);
        let output = NtfsScanOutput {
            volume_info: IndexedVolume::new("NTFS-VOL".into(), "G:".into(), VolumeType::Ntfs),
            entries: vec![
                make_entry(0, "G:\\Data\\kept.mkv", 11, false),
                make_entry(0, "G:\\Data\\added.mkv", 12, false),
            ],
            current_usn: Some(CURRENT_USN),
        };
        let scope = IndexScope::new(vec!["G:\\Data".into()], Vec::new(), Vec::new());

        let count = apply_mft_scan_output(
            &mut database,
            output,
            "G:\\Data".into(),
            std::time::Duration::from_millis(5),
            &scope,
            false,
            |_, _, _| anyhow::bail!("journal expired"),
        )
        .unwrap();

        assert_eq!(count, 2);
        assert_eq!(
            indexed_paths(&database),
            vec![
                "G:\\DataBackup\\neighbor.mkv",
                "G:\\Data\\added.mkv",
                "G:\\Data\\kept.mkv",
                "G:\\Other\\sibling.mkv",
            ]
        );
        assert_eq!(
            database.get_volume_last_usn('G').unwrap(),
            Some(PREVIOUS_USN),
            "targeted subtree scan must not advance the drive-wide USN bookmark"
        );
    }

    #[test]
    fn targeted_clean_scan_preserves_sibling_folders_and_volume_usn_bookmark() {
        let mut database = seed_volume(&[
            ("G:\\Data\\stale.mkv", 10, false),
            ("G:\\Data\\kept.mkv", 11, false),
            ("G:\\DataBackup\\neighbor.mkv", 20, false),
            ("G:\\Other\\sibling.mkv", 30, false),
        ]);
        let output = NtfsScanOutput {
            volume_info: IndexedVolume::new("NTFS-VOL".into(), "G:".into(), VolumeType::Ntfs),
            entries: vec![make_entry(0, "G:\\Data\\kept.mkv", 11, false)],
            current_usn: Some(CURRENT_USN),
        };
        let scope = IndexScope::new(vec!["G:\\Data".into()], Vec::new(), Vec::new());

        let count = apply_mft_scan_output(
            &mut database,
            output,
            "G:\\Data".into(),
            std::time::Duration::from_millis(5),
            &scope,
            true,
            |_, _, _| Ok(vec![30]),
        )
        .unwrap();

        assert_eq!(count, 1);
        assert_eq!(
            indexed_paths(&database),
            vec![
                "G:\\DataBackup\\neighbor.mkv",
                "G:\\Data\\kept.mkv",
                "G:\\Other\\sibling.mkv",
            ]
        );
        assert_eq!(
            database.get_volume_last_usn('G').unwrap(),
            Some(PREVIOUS_USN),
            "targeted clean scan must not advance the drive-wide USN bookmark"
        );
    }

    #[test]
    fn complete_volume_coverage_evicts_pre_scan_stale_rows_and_advances_bookmark() {
        let mut database = seed_volume(&[
            ("G:\\Data\\deleted_before.mkv", 10, false),
            ("G:\\Data\\kept.mkv", 11, false),
            ("G:\\Other\\deleted_after_snapshot.mkv", 12, false),
        ]);
        let output = NtfsScanOutput {
            volume_info: IndexedVolume::new("NTFS-VOL".into(), "G:".into(), VolumeType::Ntfs),
            entries: vec![
                make_entry(0, "G:\\Data\\kept.mkv", 11, false),
                make_entry(0, "G:\\Other\\deleted_after_snapshot.mkv", 12, false),
            ],
            current_usn: Some(CURRENT_USN),
        };
        let changes = [
            make_change(1_500, 10, "deleted_before.mkv", REASON_DELETE, false),
            make_change(CURRENT_USN, 12, "deleted_after_snapshot.mkv", REASON_DELETE, false),
            make_change(CURRENT_USN + 10, 99, "later.mkv", REASON_DELETE, false),
        ];
        let scope = IndexScope::new(vec!["G:".into()], Vec::new(), Vec::new());

        let count = apply_mft_scan_output_with_coverage(
            &mut database,
            output,
            "G:".into(),
            std::time::Duration::from_millis(5),
            &scope,
            false,
            &ScanCoverage::VolumeComplete,
            |_, _, max_usn| {
                assert_eq!(max_usn, Some(CURRENT_USN));
                Ok(stale_candidate_references_before(&changes, max_usn))
            },
        )
        .unwrap();

        assert_eq!(count, 2);
        assert_eq!(
            indexed_paths(&database),
            vec!["G:\\Data\\kept.mkv", "G:\\Other\\deleted_after_snapshot.mkv"]
        );
        assert_eq!(database.get_volume_last_usn('G').unwrap(), Some(CURRENT_USN));
    }

    #[test]
    fn configured_scan_coverage_marks_drive_with_inaccessible_sibling_as_subtree_only() {
        let result = scan_result(&[("G:\\Photos\\a.jpg", 1, false)]);
        let partial_context = DriveCoverageContext {
            uncovered_drives: HashSet::from(['G']),
            full_drive_roots: HashSet::new(),
            covered_local_paths_by_drive: HashMap::from([('G', vec!["G:\\Photos".to_string()])]),
        };
        assert_eq!(
            partial_context.coverage_for(&result, false),
            ScanCoverage::Subtrees(vec!["G:\\Photos".to_string()])
        );

        let complete_context = DriveCoverageContext {
            uncovered_drives: HashSet::new(),
            full_drive_roots: HashSet::new(),
            covered_local_paths_by_drive: HashMap::from([('G', vec!["G:\\Photos".to_string()])]),
        };
        assert_eq!(
            complete_context.coverage_for(&result, false),
            ScanCoverage::VolumeComplete
        );
    }

    #[test]
    fn partial_ntfs_clean_scan_without_usn_cursor_preserves_inaccessible_sibling_root() {
        let mut database = seed_volume(&[("G:\\Photos\\old.jpg", 1, false), ("G:\\Offline\\keep.mkv", 2, false)]);
        let result_without_usn = ScanResult::Success {
            label: "G:".into(),
            volume_info: IndexedVolume::new("NTFS-VOL".into(), "G:".into(), VolumeType::Ntfs),
            entries: vec![make_entry(0, "G:\\Photos\\fresh.jpg", 3, false)],
            elapsed: std::time::Duration::from_millis(5),
            current_usn: None,
        };
        let partial_context = DriveCoverageContext {
            uncovered_drives: HashSet::from(['G']),
            full_drive_roots: HashSet::new(),
            covered_local_paths_by_drive: HashMap::from([('G', vec!["G:\\Photos".to_string()])]),
        };

        let coverage = partial_context.coverage_for(&result_without_usn, false);
        assert_eq!(coverage, ScanCoverage::Subtrees(vec!["G:\\Photos".to_string()]));

        process_scan_result_with_coverage(&mut database, result_without_usn, true, &coverage, |_, _, _| {
            Ok(Vec::new())
        })
        .unwrap();

        assert_eq!(
            indexed_paths(&database),
            vec!["G:\\Offline\\keep.mkv", "G:\\Photos\\fresh.jpg"],
            "inaccessible sibling root must survive a partial clean scan without a USN cursor"
        );
        assert_eq!(
            database.get_volume_last_usn('G').unwrap(),
            Some(PREVIOUS_USN),
            "incomplete scan must not advance or clear the volume-wide USN bookmark"
        );

        // Full-drive root control still gets VolumeComplete even without a USN cursor.
        let full_drive_context = DriveCoverageContext {
            uncovered_drives: HashSet::from(['G']),
            full_drive_roots: HashSet::from(['G']),
            covered_local_paths_by_drive: HashMap::from([('G', vec!["G:\\Photos".to_string()])]),
        };
        let full_result = ScanResult::Success {
            label: "G:".into(),
            volume_info: IndexedVolume::new("NTFS-VOL".into(), "G:".into(), VolumeType::Ntfs),
            entries: Vec::new(),
            elapsed: std::time::Duration::from_millis(5),
            current_usn: None,
        };
        assert_eq!(
            full_drive_context.coverage_for(&full_result, false),
            ScanCoverage::VolumeComplete
        );
    }
}

#[cfg(test)]
mod test_drive_root_fallback {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    #[tokio::test]
    async fn configured_drive_root_falls_back_to_directory_walk_on_mft_rejection() {
        let tree = TempTree::new();
        tree.file_with("docs/report.txt", "hello");
        tree.file_with("docs/skip.tmp", "ignored");
        let root_str = tree.path().to_string_lossy().into_owned();
        let child_str = tree.join("docs").to_string_lossy().into_owned();
        let scope = Arc::new(IndexScope::new(
            vec![root_str, child_str],
            Vec::new(),
            vec!["*.tmp".to_string()],
        ));

        let result = scan_drive_root_with('E', tree.path().to_path_buf(), scope, Instant::now(), |drive| {
            anyhow::bail!("Volume {drive}:\\ is not a local NTFS volume")
        })
        .await;

        match result {
            ScanResult::Success {
                entries, current_usn, ..
            } => {
                assert_eq!(current_usn, None, "walked non-NTFS drive must not store a USN bookmark");
                let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
                assert!(
                    names.contains(&"report.txt"),
                    "walked fallback should index files under overlapping child roots: {names:?}"
                );
                assert!(!names.contains(&"skip.tmp"), "exclude_patterns must still apply");
            }
            ScanResult::Failed { error, .. } => {
                panic!("configured drive root should fall back to directory walking on MFT rejection: {error}");
            }
        }
    }

    #[tokio::test]
    async fn configured_drive_root_keeps_mft_result_when_mft_succeeds() {
        let scope = Arc::new(IndexScope::new(
            vec!["E:".to_string()],
            Vec::new(),
            vec!["*.tmp".to_string()],
        ));
        let result = scan_drive_root_with('E', PathBuf::from("E:\\"), scope, Instant::now(), |_| {
            let mut kept = FileEntry::new(0, "keep.txt".to_string(), "E:\\keep.txt".to_string(), false);
            kept.mft_reference = Some(7);
            let ignored = FileEntry::new(0, "skip.tmp".to_string(), "E:\\skip.tmp".to_string(), false);
            Ok(NtfsScanOutput {
                volume_info: IndexedVolume::new("NTFS-E".to_string(), "E:".to_string(), VolumeType::Ntfs),
                entries: vec![kept, ignored],
                current_usn: Some(500),
            })
        })
        .await;

        match result {
            ScanResult::Success {
                entries, current_usn, ..
            } => {
                assert_eq!(current_usn, Some(500));
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].full_path, "E:\\keep.txt");
            }
            ScanResult::Failed { error, .. } => panic!("expected MFT success: {error}"),
        }
    }

    #[tokio::test]
    async fn drive_root_elapsed_includes_the_mft_read_before_the_call() {
        let scope = Arc::new(IndexScope::new(vec!["E:".to_string()], Vec::new(), Vec::new()));
        let mft_read_time = Duration::from_millis(200);
        let start = Instant::now().checked_sub(mft_read_time).unwrap();

        let result = scan_drive_root_with('E', PathBuf::from("E:\\"), scope, start, |_| {
            Ok(NtfsScanOutput {
                volume_info: IndexedVolume::new("NTFS-E".to_string(), "E:".to_string(), VolumeType::Ntfs),
                entries: Vec::new(),
                current_usn: Some(1),
            })
        })
        .await;

        match result {
            ScanResult::Success { elapsed, .. } => assert!(
                elapsed >= mft_read_time,
                "elapsed {elapsed:?} must include the MFT read of {mft_read_time:?}"
            ),
            ScanResult::Failed { error, .. } => panic!("expected MFT success: {error}"),
        }
    }

    #[test]
    fn categorize_paths_deduplicates_same_drive_root_and_drops_overlapping_child_roots() {
        let categorized = categorize_paths_with(
            vec!["e:".to_string(), "E:\\".to_string(), "E:\\Photos".to_string()],
            |_| true,
            |path| Ok(path.to_path_buf()),
        );
        assert_eq!(categorized.ntfs_drive_roots, vec!['E']);
        assert!(categorized.local_paths_by_drive.is_empty());
    }
}

#[cfg(test)]
mod test_progress_message {
    use super::*;

    #[test]
    fn formats_label_stage_grouped_count_and_seconds() {
        assert_eq!(
            progress_message("C:", SCANNED, 1_234_567, Duration::from_millis(1_520)),
            "C: Scanned 1,234,567 entries in 1.52s"
        );
    }

    #[test]
    fn keeps_a_directory_label_as_written() {
        assert_eq!(
            progress_message(r"Z:\DATA", INDEXED, 0, Duration::ZERO),
            r"Z:\DATA Indexed 0 entries in 0.00s"
        );
    }
}

#[cfg(test)]
mod test_clean_scan_indexes {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    #[tokio::test]
    async fn clean_scan_rebuilds_every_index_and_finds_the_scanned_files() {
        let tree = TempTree::new();
        tree.file_with("docs/report.txt", "hello");
        let report = tree.path().join("docs").join("report.txt");
        tree.file_with("photos/holiday.jpg", "jpeg");
        let mut config = Config::default();
        config.daemon.paths = vec![tree.path().to_string_lossy().into_owned()];
        config.daemon.force_clean_scan = true;
        let mut database = Database::open_in_memory().unwrap();

        let outcome = scan_configured_paths_outcome(&mut database, &config, None)
            .await
            .unwrap();

        assert!(!outcome.has_failures(), "{outcome:?}");
        assert_eq!(database.missing_secondary_file_indexes().unwrap(), Vec::<&str>::new());
        let indexed = database.get_file_by_path(&report.to_string_lossy()).unwrap();
        assert!(indexed.is_some(), "report.txt should be indexed");
        let found = database.search_by_name("holiday", 10).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
    }
}

#[cfg(test)]
mod test_chosen_roots {
    use std::time::{Duration, SystemTime};

    use super::*;

    const SERIAL: &str = "NTFS-VOL";

    fn categorized(paths: &[&str]) -> CategorizedPaths {
        let mut local_paths_by_drive: HashMap<char, Vec<String>> = HashMap::new();
        for path in paths {
            let drive = extract_drive_letter(Path::new(path)).unwrap();
            local_paths_by_drive.entry(drive).or_default().push((*path).into());
        }
        CategorizedPaths {
            ntfs_drive_roots: Vec::new(),
            local_paths_by_drive,
            mapped_network_drives: Vec::new(),
            unc_paths: Vec::new(),
            plain_directories: Vec::new(),
            inaccessible_paths: Vec::new(),
        }
    }

    /// An index of "G:" with one file below each of two roots, a bookmark, and a scan time.
    fn seeded_index(scan_time: SystemTime) -> Database {
        let database = Database::open_in_memory().unwrap();
        let mut volume = IndexedVolume::new(SERIAL.into(), "G:".into(), VolumeType::Ntfs);
        volume.last_scan_time = Some(scan_time);
        let volume_id = database.upsert_volume(&volume).unwrap();
        for path in ["G:\\Data\\gone.txt", "G:\\Other\\gone.txt"] {
            let entry = FileEntry::new(volume_id, "gone.txt".into(), path.into(), false);
            database.insert_file(&entry).unwrap();
        }
        // Writing the bookmark also sets the scan time, so the volume is stored again after it.
        database.update_volume_usn(volume_id, 100).unwrap();
        database.upsert_volume(&volume).unwrap();
        database
    }

    fn scan_of_data() -> ScanResult {
        ScanResult::Success {
            label: "G:".into(),
            volume_info: IndexedVolume {
                last_scan_time: Some(SystemTime::now()),
                ..IndexedVolume::new(SERIAL.into(), "G:".into(), VolumeType::Ntfs)
            },
            entries: vec![FileEntry::new(0, "new.txt".into(), "G:\\Data\\new.txt".into(), false)],
            elapsed: Duration::ZERO,
            current_usn: Some(900),
        }
    }

    fn indexed_paths(database: &Database) -> Vec<String> {
        let mut paths: Vec<String> = database
            .get_all_files()
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn scan_of_one_root_leaves_the_other_root_and_the_volume_alone() {
        let scan_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let mut database = seeded_index(scan_time);
        let context = DriveCoverageContext::from_categorized(&categorized(&["G:\\Data"]), &["G:\\Other".into()]);
        let mut result = scan_of_data();
        let coverage = context.coverage_for(&result, false);

        keep_last_scan_time(&database, &mut result);
        process_scan_result_with_coverage(&mut database, result, false, &coverage, |_, _, _| {
            panic!("a scan of a part of the volume must not evict by the journal")
        })
        .unwrap();

        assert_eq!(indexed_paths(&database), ["G:\\Data\\new.txt", "G:\\Other\\gone.txt"]);
        let volume = database.get_volume_by_serial(SERIAL).unwrap().unwrap();
        assert_eq!(volume.last_usn, Some(100));
        assert_eq!(volume.last_scan_time, Some(scan_time));
    }

    #[test]
    fn scan_of_the_only_root_of_a_volume_covers_it() {
        let context = DriveCoverageContext::from_categorized(&categorized(&["G:\\Data"]), &["H:\\Other".into()]);

        assert_eq!(
            context.coverage_for(&scan_of_data(), false),
            ScanCoverage::VolumeComplete
        );
    }

    #[test]
    fn chosen_roots_must_be_configured() {
        let mut config = Config::default();
        config.daemon.paths = vec!["G:\\Data".into(), "G:\\Other".into(), "//server/share".into()];

        assert_eq!(
            roots_outside(&config, &["G:\\Other".into()]).unwrap(),
            ["G:\\Data", "//server/share"]
        );
        let error = roots_outside(&config, &["G:\\Data\\Sub".into()]).unwrap_err();
        assert_eq!(error.to_string(), "G:\\Data\\Sub is not a configured path");
    }
}

#[cfg(test)]
mod test_linked_directories {
    use super::*;

    /// A resolver for a drive on which "Q:\\Link" is a junction to "R:\\Media".
    #[expect(clippy::unnecessary_wraps, reason = "the signature of a resolver")]
    fn resolve(path: &Path) -> std::io::Result<PathBuf> {
        let path = path.to_string_lossy().replace('/', r"\");
        Ok(PathBuf::from(format!(r"\\?\{}", path.replace(r"Q:\Link", r"R:\Media"))))
    }

    #[test]
    fn directory_that_resolves_to_another_path_is_linked() {
        assert!(is_linked_directory(Path::new(r"Q:\Link"), resolve));
        assert!(is_linked_directory(Path::new(r"Q:\Link\Shows"), resolve));
        assert!(!is_linked_directory(Path::new("/srv/media"), |_| Ok(
            "/mnt/media".into()
        )));
    }

    #[cfg(windows)]
    #[test]
    fn other_spellings_of_the_same_path_are_not_linked() {
        for path in [r"Q:\Media", r"Q:\Media\", "Q:/Media/Shows"] {
            assert!(!is_linked_directory(Path::new(path), resolve), "{path}");
        }
        let stored_spelling = |_: &Path| Ok(PathBuf::from(r"\\?\Q:\Media"));
        assert!(!is_linked_directory(Path::new(r"q:\MEDIA"), stored_spelling));
        let missing = |_: &Path| Err(std::io::ErrorKind::NotFound.into());
        assert!(!is_linked_directory(Path::new(r"Q:\Link"), missing));
    }

    #[cfg(windows)]
    #[test]
    fn linked_directory_is_walked_and_a_plain_one_keeps_the_mft_scan() {
        let paths = vec![r"Q:\Link".to_string(), r"Q:\Media".to_string()];

        let categorized = categorize_paths_with(paths, |_| true, resolve);

        assert_eq!(categorized.plain_directories, [PathBuf::from(r"Q:\Link")]);
        assert_eq!(
            categorized.local_paths_by_drive,
            HashMap::from([('Q', vec![r"Q:\Media".to_string()])])
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn junction_root_is_indexed_under_its_own_path() {
        use cli_tools_common::test_support::{TempTree, create_junction};

        let tree = TempTree::new();
        tree.file_with("real/shows/episode.mkv", "video");
        let link = tree.join("link");
        create_junction(&tree.join("real"), &link);
        let root = link.to_string_lossy().into_owned();
        let mut config = Config::default();
        config.daemon.paths = vec![root.clone()];
        let mut database = Database::open_in_memory().unwrap();

        let outcome = scan_configured_paths_outcome(&mut database, &config, None)
            .await
            .unwrap();

        assert!(!outcome.has_failures(), "{outcome:?}");
        let episode = link.join("shows").join("episode.mkv");
        let entry = database.get_file_by_path(&episode.to_string_lossy()).unwrap().unwrap();
        let volume = database.get_volume_by_serial(&format!("link:{root}")).unwrap().unwrap();
        assert_eq!(Some(entry.volume_id), volume.id);
    }
}

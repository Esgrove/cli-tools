//! Parallel cache size and age scanner for `xtask clean`.
//!
//! Walks discovered targets concurrently with `rayon` without following symbolic links,
//! computes total and reclaimable byte counts according to each target's [`CleanGranularity`],
//! filters by age (`days`) and minimum size (`min_size`), and evaluates warning thresholds
//! (`warn_size` and `warn_target_size`).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use cli_tools_common::{format_size, is_read_only_filesystem};
use rayon::prelude::*;
use walkdir::WalkDir;

use super::config::{CleanGranularity, CleanOptions, CleanTarget};
use super::detectors::{SkipReason, SkippedTarget};

/// Seconds in one calendar day for age cutoff calculations.
const SECONDS_PER_DAY: u64 = 86_400;

/// One concrete child directory or file scheduled for deletion within a `Children` or `Files` target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReclaimableEntry {
    /// Absolute path of the entry to remove.
    pub path: PathBuf,
    /// Size of the entry or subtree in bytes.
    pub bytes: u64,
    /// Whether the entry is a real directory (as opposed to a file or symlink).
    pub is_dir: bool,
}

/// Measured size, age, and reclaimable breakdown for a single target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScannedTarget {
    /// Target metadata and configuration.
    pub target: CleanTarget,
    /// Total bytes currently stored under the target directory.
    pub total_bytes: u64,
    /// Bytes eligible for deletion under the configured age and size filters.
    pub reclaimable_bytes: u64,
    /// Total file entries found under the target directory.
    pub total_files: u64,
    /// Number of files eligible for deletion.
    pub reclaimable_files: u64,
    /// Newest modification time observed inside the target directory.
    pub newest_modified: Option<SystemTime>,
    /// Concrete entries to remove for `Children` and `Files` granularities.
    /// Empty for `Whole`.
    pub reclaimable_entries: Vec<ReclaimableEntry>,
    /// Whether this target passed all filters and can be cleaned.
    pub actionable: bool,
    /// Reason the target is not actionable, when `actionable` is `false`.
    pub skip_reason: Option<SkipReason>,
}

/// Threshold warning raised when reclaimable cache size exceeds a configured limit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CacheWarning {
    /// Human-readable warning message suitable for terminal or task summary output.
    pub message: String,
    /// Target ID for single-target warnings, or `None` for the aggregate threshold warning.
    pub target_id: Option<String>,
    /// Measured reclaimable size in bytes.
    pub bytes: u64,
    /// Configured warning threshold in bytes.
    pub threshold: u64,
}

/// Complete scan output across all discovered targets.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScanReport {
    /// Actionable targets sorted by reclaimable bytes descending, then path ascending.
    pub entries: Vec<ScannedTarget>,
    /// Targets skipped during discovery or scanning (shown with `--verbose`).
    pub skipped: Vec<SkippedTarget>,
    /// Warnings raised because `warn_size` or `warn_target_size` was exceeded.
    pub warnings: Vec<CacheWarning>,
    /// Total bytes measured across all scanned targets (actionable and skipped).
    pub total_bytes: u64,
    /// Total bytes eligible for cleanup across actionable targets.
    pub reclaimable_bytes: u64,
}

/// Measurement of one directory subtree used by `Whole` and `Children` scanning.
#[derive(Default)]
struct SubtreeStats {
    bytes: u64,
    files: u64,
    newest_modified: Option<SystemTime>,
}

/// Resolved age filter threshold for one scan target.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AgeCutoff {
    /// Age filtering is disabled (`days == 0`).
    Disabled,
    /// Entries modified at or before this timestamp are eligible for cleanup.
    At(SystemTime),
    /// The requested age window underflowed representable timestamps, so all entries are kept.
    BeforeEpoch,
}

impl AgeCutoff {
    /// Return whether an entry with modification time `modified` is eligible for cleanup.
    fn is_stale(self, modified: Option<SystemTime>) -> bool {
        match self {
            Self::Disabled => true,
            Self::At(cutoff) => modified.is_none_or(|timestamp| timestamp <= cutoff),
            Self::BeforeEpoch => false,
        }
    }
}

/// Scan `targets` in parallel using `rayon`, applying `days`, `min_size`, and warning thresholds.
#[must_use]
pub fn scan_targets(
    targets: Vec<CleanTarget>,
    mut skipped: Vec<SkippedTarget>,
    options: &CleanOptions,
    now: SystemTime,
) -> ScanReport {
    let scanned: Vec<ScannedTarget> = targets
        .into_par_iter()
        .map(|target| scan_single_target(target, options.min_size, now))
        .collect();

    let mut entries = Vec::new();
    let mut total_bytes = 0_u64;
    let mut reclaimable_bytes = 0_u64;

    for result in scanned {
        total_bytes = total_bytes.saturating_add(result.total_bytes);
        if result.actionable {
            reclaimable_bytes = reclaimable_bytes.saturating_add(result.reclaimable_bytes);
            entries.push(result);
        } else if let Some(reason) = result.skip_reason {
            skipped.push(SkippedTarget {
                label: result.target.label,
                path: result.target.path,
                reason,
            });
        }
    }

    entries.sort_by(|left, right| {
        right
            .reclaimable_bytes
            .cmp(&left.reclaimable_bytes)
            .then_with(|| left.target.path.cmp(&right.target.path))
    });

    let warnings = evaluate_warnings(&entries, reclaimable_bytes, options);

    ScanReport {
        entries,
        skipped,
        warnings,
        total_bytes,
        reclaimable_bytes,
    }
}

/// Scan one [`CleanTarget`] according to its [`CleanGranularity`].
fn scan_single_target(target: CleanTarget, min_size: u64, now: SystemTime) -> ScannedTarget {
    let metadata = match fs::symlink_metadata(&target.path) {
        Ok(metadata) => metadata,
        Err(error) => {
            return skipped_scan(target, 0, 0, None, SkipReason::Unreadable(error.to_string()));
        }
    };
    if !metadata.file_type().is_dir() {
        return skipped_scan(
            target,
            0,
            0,
            None,
            SkipReason::Unreadable("target is not a real directory".to_owned()),
        );
    }

    match is_read_only_filesystem(&target.path) {
        Ok(true) => return skipped_scan(target, 0, 0, None, SkipReason::ReadOnlyFilesystem),
        Err(error) => {
            return skipped_scan(target, 0, 0, None, SkipReason::Unreadable(error.to_string()));
        }
        Ok(false) => {}
    }

    let cutoff = age_cutoff(target.days, now);
    match target.granularity {
        CleanGranularity::Whole => scan_whole_target(target, min_size, cutoff),
        CleanGranularity::Children => scan_children_target(target, min_size, cutoff),
        CleanGranularity::Files => scan_files_target(target, min_size, cutoff),
    }
}

/// Measure a whole directory target and apply age and size filters to the entire directory.
fn scan_whole_target(target: CleanTarget, min_size: u64, cutoff: AgeCutoff) -> ScannedTarget {
    let stats = measure_subtree(&target.path);
    if stats.files == 0 && stats.bytes == 0 {
        return skipped_scan(target, 0, 0, stats.newest_modified, SkipReason::Empty);
    }
    if !cutoff.is_stale(stats.newest_modified) {
        let days = target.days;
        return skipped_scan(
            target,
            stats.bytes,
            stats.files,
            stats.newest_modified,
            SkipReason::NewerThanDays { days },
        );
    }
    if stats.bytes < min_size {
        return skipped_scan(
            target,
            stats.bytes,
            stats.files,
            stats.newest_modified,
            SkipReason::BelowMinSize {
                bytes: stats.bytes,
                min_size,
            },
        );
    }

    ScannedTarget {
        target,
        total_bytes: stats.bytes,
        reclaimable_bytes: stats.bytes,
        total_files: stats.files,
        reclaimable_files: stats.files,
        newest_modified: stats.newest_modified,
        reclaimable_entries: Vec::new(),
        actionable: true,
        skip_reason: None,
    }
}

/// Measure each immediate child of `target` independently so recent children stay intact.
fn scan_children_target(target: CleanTarget, min_size: u64, cutoff: AgeCutoff) -> ScannedTarget {
    let read_dir = match fs::read_dir(&target.path) {
        Ok(entries) => entries,
        Err(error) => {
            return skipped_scan(target, 0, 0, None, SkipReason::Unreadable(error.to_string()));
        }
    };

    let mut total_bytes = 0_u64;
    let mut total_files = 0_u64;
    let mut reclaimable_bytes = 0_u64;
    let mut reclaimable_files = 0_u64;
    let mut newest_modified: Option<SystemTime> = None;
    let mut reclaimable_entries = Vec::new();
    let mut saw_any_child = false;

    for child_result in read_dir {
        let Ok(child) = child_result else {
            continue;
        };
        let child_path = child.path();
        let Ok(meta) = fs::symlink_metadata(&child_path) else {
            continue;
        };
        saw_any_child = true;
        let is_dir = meta.file_type().is_dir();
        let child_stats = if is_dir {
            let mut stats = measure_subtree(&child_path);
            if stats.newest_modified.is_none() {
                stats.newest_modified = meta.modified().ok();
            }
            stats
        } else {
            SubtreeStats {
                bytes: meta.len(),
                files: 1,
                newest_modified: meta.modified().ok(),
            }
        };

        total_bytes = total_bytes.saturating_add(child_stats.bytes);
        total_files = total_files.saturating_add(child_stats.files);
        newest_modified = max_time(newest_modified, child_stats.newest_modified);

        if cutoff.is_stale(child_stats.newest_modified) {
            reclaimable_bytes = reclaimable_bytes.saturating_add(child_stats.bytes);
            reclaimable_files = reclaimable_files.saturating_add(child_stats.files);
            reclaimable_entries.push(ReclaimableEntry {
                path: child_path,
                bytes: child_stats.bytes,
                is_dir,
            });
        }
    }

    if !saw_any_child || (total_files == 0 && total_bytes == 0) {
        return skipped_scan(target, total_bytes, total_files, newest_modified, SkipReason::Empty);
    }
    if reclaimable_entries.is_empty() {
        let days = target.days;
        return skipped_scan(
            target,
            total_bytes,
            total_files,
            newest_modified,
            SkipReason::NewerThanDays { days },
        );
    }
    if reclaimable_bytes < min_size {
        return skipped_scan(
            target,
            total_bytes,
            total_files,
            newest_modified,
            SkipReason::BelowMinSize {
                bytes: reclaimable_bytes,
                min_size,
            },
        );
    }

    reclaimable_entries.sort_by(|left, right| right.bytes.cmp(&left.bytes).then_with(|| left.path.cmp(&right.path)));

    ScannedTarget {
        target,
        total_bytes,
        reclaimable_bytes,
        total_files,
        reclaimable_files,
        newest_modified,
        reclaimable_entries,
        actionable: true,
        skip_reason: None,
    }
}

/// Walk files inside sharded caches such as `go-build` or `ccache`, selecting files older than `cutoff`.
fn scan_files_target(target: CleanTarget, min_size: u64, cutoff: AgeCutoff) -> ScannedTarget {
    let mut total_bytes = 0_u64;
    let mut total_files = 0_u64;
    let mut reclaimable_bytes = 0_u64;
    let mut reclaimable_files = 0_u64;
    let mut newest_modified: Option<SystemTime> = None;
    let mut reclaimable_entries = Vec::new();

    for entry in WalkDir::new(&target.path)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        if entry.file_type().is_dir() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let bytes = meta.len();
        let modified = meta.modified().ok();

        total_bytes = total_bytes.saturating_add(bytes);
        total_files = total_files.saturating_add(1);
        newest_modified = max_time(newest_modified, modified);

        if cutoff.is_stale(modified) {
            reclaimable_bytes = reclaimable_bytes.saturating_add(bytes);
            reclaimable_files = reclaimable_files.saturating_add(1);
            reclaimable_entries.push(ReclaimableEntry {
                path: entry.into_path(),
                bytes,
                is_dir: false,
            });
        }
    }

    if total_files == 0 && total_bytes == 0 {
        return skipped_scan(target, 0, 0, newest_modified, SkipReason::Empty);
    }
    if reclaimable_entries.is_empty() {
        let days = target.days;
        return skipped_scan(
            target,
            total_bytes,
            total_files,
            newest_modified,
            SkipReason::NewerThanDays { days },
        );
    }
    if reclaimable_bytes < min_size {
        return skipped_scan(
            target,
            total_bytes,
            total_files,
            newest_modified,
            SkipReason::BelowMinSize {
                bytes: reclaimable_bytes,
                min_size,
            },
        );
    }

    ScannedTarget {
        target,
        total_bytes,
        reclaimable_bytes,
        total_files,
        reclaimable_files,
        newest_modified,
        reclaimable_entries,
        actionable: true,
        skip_reason: None,
    }
}

/// Walk `root` without following symlinks and aggregate file bytes, file count, and newest modification time.
fn measure_subtree(root: &Path) -> SubtreeStats {
    let mut stats = SubtreeStats::default();
    for entry in WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !entry.file_type().is_dir() {
            stats.bytes = stats.bytes.saturating_add(meta.len());
            stats.files = stats.files.saturating_add(1);
            stats.newest_modified = max_time(stats.newest_modified, meta.modified().ok());
        }
    }
    if stats.newest_modified.is_none() {
        stats.newest_modified = fs::symlink_metadata(root).ok().and_then(|meta| meta.modified().ok());
    }
    stats
}

/// Evaluate aggregate `warn_size` and per-target `warn_target_size` limits against the scan results.
fn evaluate_warnings(entries: &[ScannedTarget], reclaimable_bytes: u64, options: &CleanOptions) -> Vec<CacheWarning> {
    let mut warnings = Vec::new();
    if let Some(threshold) = options.warn_size
        && reclaimable_bytes >= threshold
    {
        warnings.push(CacheWarning {
            message: format!(
                "Reclaimable cache size is {} (threshold: {}). Run 'xtask clean' to reclaim space.",
                format_size(reclaimable_bytes),
                format_size(threshold)
            ),
            target_id: None,
            bytes: reclaimable_bytes,
            threshold,
        });
    }
    if let Some(threshold) = options.warn_target_size {
        for entry in entries {
            if entry.reclaimable_bytes >= threshold {
                warnings.push(CacheWarning {
                    message: format!(
                        "{} is {} (threshold: {}). Run 'xtask clean -t {}' to clean it.",
                        entry.target.label,
                        format_size(entry.reclaimable_bytes),
                        format_size(threshold),
                        entry.target.id
                    ),
                    target_id: Some(entry.target.id.clone()),
                    bytes: entry.reclaimable_bytes,
                    threshold,
                });
            }
        }
    }
    warnings
}

/// Compute the age cutoff for `days`, failing closed when subtracting the window underflows `SystemTime`.
fn age_cutoff(days: u64, now: SystemTime) -> AgeCutoff {
    if days == 0 {
        return AgeCutoff::Disabled;
    }
    let Some(seconds) = days.checked_mul(SECONDS_PER_DAY) else {
        return AgeCutoff::BeforeEpoch;
    };
    now.checked_sub(Duration::from_secs(seconds))
        .map_or(AgeCutoff::BeforeEpoch, AgeCutoff::At)
}

/// Return the later of two optional [`SystemTime`] values.
fn max_time(left: Option<SystemTime>, right: Option<SystemTime>) -> Option<SystemTime> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (None, None) => None,
    }
}

/// Construct a non-actionable [`ScannedTarget`] with `reason`.
const fn skipped_scan(
    target: CleanTarget,
    total_bytes: u64,
    total_files: u64,
    newest_modified: Option<SystemTime>,
    reason: SkipReason,
) -> ScannedTarget {
    ScannedTarget {
        target,
        total_bytes,
        reclaimable_bytes: 0,
        total_files,
        reclaimable_files: 0,
        newest_modified,
        reclaimable_entries: Vec::new(),
        actionable: false,
        skip_reason: Some(reason),
    }
}

#[cfg(test)]
mod test_scanner {
    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::clean::config::{CleanTargetCategory, CleanTargetScope, CliCleanOverrides, UserCleanConfig};

    fn make_target(path: PathBuf, granularity: CleanGranularity, days: u64) -> CleanTarget {
        CleanTarget {
            id: "sample".to_owned(),
            alias: None,
            label: "Sample cache".to_owned(),
            category: CleanTargetCategory::Custom,
            scope: CleanTargetScope::Global,
            path,
            project_root: None,
            granularity,
            days,
            keep_empty_dir: false,
        }
    }

    fn set_age_days(path: &Path, now: SystemTime, days_ago: u64) {
        let timestamp = now
            .checked_sub(Duration::from_secs(days_ago * SECONDS_PER_DAY))
            .unwrap();
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(timestamp).unwrap();
    }

    fn default_options(min_size: u64, warn_size: Option<u64>, warn_target_size: Option<u64>) -> CleanOptions {
        let mut options = CleanOptions::resolve(
            &CliCleanOverrides::default(),
            None,
            &UserCleanConfig::default(),
            None,
            "macos",
            false,
        )
        .unwrap();
        options.min_size = min_size;
        options.warn_size = warn_size;
        options.warn_target_size = warn_target_size;
        options
    }

    #[test]
    fn whole_granularity_filters_by_age_and_min_size() {
        let now = SystemTime::now();
        let tree = TempTree::new();
        let old_file = tree.file_with("old-target/debug/bin", vec![b'a'; 2000]);
        set_age_days(&old_file, now, 10);
        let new_file = tree.file_with("new-target/debug/bin", vec![b'b'; 2000]);
        set_age_days(&new_file, now, 1);
        let small_file = tree.file_with("small-target/debug/bin", vec![b'c'; 100]);
        set_age_days(&small_file, now, 10);

        let targets = vec![
            make_target(tree.join("old-target"), CleanGranularity::Whole, 7),
            make_target(tree.join("new-target"), CleanGranularity::Whole, 7),
            make_target(tree.join("small-target"), CleanGranularity::Whole, 7),
        ];
        let report = scan_targets(targets, Vec::new(), &default_options(500, Some(1000), Some(1500)), now);

        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].reclaimable_bytes, 2000);
        assert_eq!(report.total_bytes, 4100);
        assert_eq!(report.reclaimable_bytes, 2000);
        assert_eq!(report.warnings.len(), 2);
        assert!(
            report
                .skipped
                .iter()
                .any(|item| matches!(item.reason, SkipReason::NewerThanDays { days: 7 }))
        );
        assert!(report.skipped.iter().any(|item| matches!(
            item.reason,
            SkipReason::BelowMinSize {
                bytes: 100,
                min_size: 500
            }
        )));
    }

    #[test]
    fn children_granularity_reclaims_only_stale_children() {
        let now = SystemTime::now();
        let tree = TempTree::new();
        let stale_child_file = tree.file_with("derived/OldApp-abc/build.dat", vec![b'x'; 4096]);
        set_age_days(&stale_child_file, now, 15);
        let fresh_child_file = tree.file_with("derived/FreshApp-xyz/build.dat", vec![b'y'; 2048]);
        set_age_days(&fresh_child_file, now, 2);

        let target = make_target(tree.join("derived"), CleanGranularity::Children, 7);
        let report = scan_targets(vec![target], Vec::new(), &default_options(0, None, None), now);

        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].total_bytes, 6144);
        assert_eq!(report.entries[0].reclaimable_bytes, 4096);
        assert_eq!(report.entries[0].reclaimable_entries.len(), 1);
        assert_eq!(
            report.entries[0].reclaimable_entries[0].path,
            tree.join("derived/OldApp-abc")
        );
        assert!(report.entries[0].reclaimable_entries[0].is_dir);
    }

    #[test]
    fn files_granularity_selects_stale_files_inside_nested_shards() {
        let now = SystemTime::now();
        let tree = TempTree::new();
        let stale_one = tree.file_with("gocache/aa/old1", vec![b'1'; 1000]);
        let stale_two = tree.file_with("gocache/bb/old2", vec![b'2'; 500]);
        let fresh = tree.file_with("gocache/aa/recent", vec![b'3'; 800]);
        set_age_days(&stale_one, now, 20);
        set_age_days(&stale_two, now, 12);
        set_age_days(&fresh, now, 1);

        let target = make_target(tree.join("gocache"), CleanGranularity::Files, 7);
        let report = scan_targets(vec![target], Vec::new(), &default_options(0, None, None), now);

        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].total_bytes, 2300);
        assert_eq!(report.entries[0].reclaimable_bytes, 1500);
        assert_eq!(report.entries[0].reclaimable_entries.len(), 2);
        assert!(report.entries[0].reclaimable_entries.iter().all(|entry| !entry.is_dir));
    }

    #[cfg(unix)]
    #[test]
    fn scanner_does_not_follow_symlinks_when_measuring() {
        let now = SystemTime::now();
        let tree = TempTree::new();
        let external = tree.file_with("external/huge.bin", vec![b'z'; 10_000]);
        tree.file_with("cache/local.bin", vec![b'a'; 100]);
        assert!(cli_tools_common::test_support::create_symlink(
            &external,
            &tree.join("cache/link.bin")
        ));

        let target = make_target(tree.join("cache"), CleanGranularity::Whole, 0);
        let report = scan_targets(vec![target], Vec::new(), &default_options(0, None, None), now);

        assert_eq!(report.entries.len(), 1);
        assert!(report.entries[0].total_bytes < 1000);
    }

    #[test]
    fn huge_days_value_fails_closed_for_all_granularities() {
        let now = SystemTime::now();
        let tree = TempTree::new();
        tree.file_with("whole/debug/fresh.bin", vec![b'a'; 1024]);
        tree.file_with("children/entry/fresh.bin", vec![b'b'; 1024]);
        tree.file_with("files/aa/fresh.bin", vec![b'c'; 1024]);

        let targets = vec![
            make_target(tree.join("whole"), CleanGranularity::Whole, u64::MAX),
            make_target(tree.join("children"), CleanGranularity::Children, u64::MAX),
            make_target(tree.join("files"), CleanGranularity::Files, u64::MAX),
        ];
        let report = scan_targets(targets, Vec::new(), &default_options(0, None, None), now);

        assert_eq!(report.entries, [] as [ScannedTarget; 0]);
        assert_eq!(report.reclaimable_bytes, 0);
        assert_eq!(report.skipped.len(), 3);
        assert!(
            report
                .skipped
                .iter()
                .all(|item| matches!(item.reason, SkipReason::NewerThanDays { days: u64::MAX }))
        );
    }
}

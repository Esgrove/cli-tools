//! Metadata collection and exact content hash helpers for `dupefind`.
//!
//! This module owns ffprobe cache integration, the Ctrl+C handling and progress bar of the hash search,
//! and the cache selection for the library hash search that groups files with identical contents.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::sync::Once;
use std::sync::atomic::AtomicBool;
#[cfg(not(test))]
use std::sync::atomic::Ordering;

use anyhow::Result;
use colored::Colorize;
use indicatif::ProgressBar;
#[cfg(not(test))]
use indicatif::ProgressStyle;
use rayon::prelude::*;

use cli_tools_common::print_yellow;
pub use cli_tools_dupefind::hash::HashSearchOutcome;
use cli_tools_dupefind::hash::{HashProgressObserver, find_cached_hash_matches};
use cli_tools_dupefind::{DupeFileInfo, DuplicateGroup};
use cli_tools_media::file_hash::{FileFingerprint, fingerprint_file};
use cli_tools_media::scan_cache::ScanCache;
use cli_tools_media::video_info::VideoInfo;

#[cfg(not(test))]
pub const PROGRESS_BAR_CHARS: &str = "=>-";
#[cfg(not(test))]
pub const PROGRESS_BAR_TEMPLATE: &str = "[{elapsed_precise}] {bar:80.magenta/blue} {pos}/{len} {percent}%";
#[cfg(not(test))]
pub const HASH_PROGRESS_BAR_TEMPLATE: &str =
    "[{elapsed_precise}] {bar:60.magenta/blue} {bytes}/{total_bytes} {percent}% {msg}";
#[cfg(not(test))]
pub const SPINNER_TEMPLATE: &str = "[{elapsed_precise}] {spinner:.magenta} {msg} ({pos} files found)";
/// Set while exact content hashing is running so `Ctrl+C` triggers a clean checkpoint flush.
#[cfg(not(test))]
static HASHING_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Set by the `Ctrl+C` handler when the active hash pass should stop and flush computed hashes.
#[cfg(not(test))]
static HASH_ABORT_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Ensures the process `Ctrl+C` handler is registered only once.
#[cfg(not(test))]
static CTRLC_HANDLER_INSTALLED: Once = Once::new();

/// Cache-miss video file queued for parallel metadata probing.
struct ProbeCandidate {
    /// Path to the video file.
    path: PathBuf,
    /// File fingerprint captured before probing, when available.
    fingerprint: Option<FileFingerprint>,
}

/// Probed video metadata paired with its path and optional cache fingerprint.
struct ProbedMetadata {
    /// Path to the video file.
    path: PathBuf,
    /// Probed video metadata.
    info: VideoInfo,
    /// File fingerprint captured before probing, when available.
    fingerprint: Option<FileFingerprint>,
}

/// Hash progress observer that drives a byte progress bar and prints problems in yellow.
struct ProgressBarHashObserver {
    /// Bar showing hashed bytes, hidden in tests.
    progress_bar: ProgressBar,
    /// Whether to print the cache hit and miss counts.
    verbose: bool,
}

/// RAII guard that marks exact content hashing inactive when the hash pass exits.
#[cfg(not(test))]
struct HashingScopeGuard;

impl ProgressBarHashObserver {
    /// Create an observer whose bar is sized once hashing starts.
    fn new(verbose: bool) -> Self {
        #[cfg(test)]
        let progress_bar = ProgressBar::hidden();
        #[cfg(not(test))]
        let progress_bar = {
            let progress_bar = ProgressBar::new(0);
            progress_bar.set_style(
                ProgressStyle::default_bar()
                    .template(HASH_PROGRESS_BAR_TEMPLATE)
                    .expect("Failed to set hash progress bar template")
                    .progress_chars(PROGRESS_BAR_CHARS),
            );
            progress_bar
        };
        Self { progress_bar, verbose }
    }
}

impl HashProgressObserver for ProgressBarHashObserver {
    fn inspect_failed(&mut self, path: &Path, error: &anyhow::Error) {
        print_yellow!("Could not inspect {} for hashing: {error}", path.display());
    }

    fn cache_read_failed(&mut self, error: &anyhow::Error) {
        print_yellow!("Could not read hash cache: {error}");
    }

    fn cache_lookup_finished(&mut self, hits: usize, misses: usize) {
        if self.verbose {
            println!(
                "Hash cache: {}, {}",
                cli_tools_common::count_label(hits, "hit", "hits"),
                cli_tools_common::count_label(misses, "miss", "misses")
            );
        }
    }

    fn hashing_started(&mut self, _total_files: usize, total_bytes: u64) {
        self.progress_bar.set_length(total_bytes);
    }

    fn file_started(&mut self, position: usize, total_files: usize, path: &Path) {
        self.progress_bar.set_message(format!(
            "[{position}/{total_files}] {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
    }

    fn bytes_hashed(&mut self, bytes: u64) {
        self.progress_bar.inc(bytes);
    }

    fn hash_failed(&mut self, _path: &Path, error: &anyhow::Error) {
        print_yellow!("Could not hash file: {error:#}");
    }

    fn cache_write_failed(&mut self, error: &anyhow::Error) {
        print_yellow!("Failed to write hash cache: {error}");
    }

    fn interrupted(&mut self) {
        print_yellow!("Interrupted while hashing, flushing computed hashes to cache...");
    }

    fn hashing_finished(&mut self) {
        self.progress_bar.finish_and_clear();
    }
}

#[cfg(not(test))]
impl Drop for HashingScopeGuard {
    fn drop(&mut self) {
        HASHING_ACTIVE.store(false, Ordering::SeqCst);
    }
}

/// Remove stale scan and file-hash cache entries whose files no longer exist on mounted volumes.
///
/// # Errors
/// Returns an error if opening the cache database or removing stale entries fails.
pub fn clean_cache(verbose: bool) -> Result<()> {
    let mut cache = ScanCache::open()?;
    let stats = cache.cache_stats()?;
    if verbose {
        let display_path = cache.db_path().map_or_else(
            || {
                cli_tools_db::store::database_path()
                    .map_or_else(|_| "cli-tools.redb".to_string(), |path| path.display().to_string())
            },
            |path| path.display().to_string(),
        );
        println!("{}", format!("Database: {display_path}").bold());
    }
    if stats.scanned_files_count == 0 && stats.file_hashes_count == 0 {
        println!("Cache is empty");
        return Ok(());
    }
    println!(
        "Checking {} cached scan entries and {} file hashes...",
        stats.scanned_files_count, stats.file_hashes_count
    );
    let removed_scans = cache.remove_missing_scanned_files()?;
    let removed_hashes = cache.remove_missing_file_hashes()?;
    if removed_scans > 0 || removed_hashes > 0 {
        println!(
            "{}",
            format!("Removed {removed_scans} stale scan entries and {removed_hashes} stale hash entries").green()
        );
    } else {
        println!("{}", "All cached entries are up to date".green());
    }
    Ok(())
}

/// Collect metadata for all files in duplicate groups using the shared scan cache and parallel ffprobe.
pub fn collect_metadata_for_groups(groups: &[DuplicateGroup], use_cache: bool) -> HashMap<PathBuf, VideoInfo> {
    if groups.iter().all(|group| group.files.is_empty()) {
        return HashMap::new();
    }

    let scan_cache = if use_cache {
        match ScanCache::open() {
            Ok(cache) => Some(cache),
            Err(error) => {
                print_yellow!("Could not open scan cache: {error}");
                None
            }
        }
    } else {
        None
    };

    collect_metadata_for_groups_with_cache(groups, scan_cache)
}

/// Find groups of files with identical BLAKE3 hashes when hash comparison is enabled.
///
/// Returns [`HashSearchOutcome::Interrupted`] when `Ctrl+C` interrupts hashing after flushing computed hashes.
pub fn find_hash_matches(
    files: &[DupeFileInfo],
    hash_compare: bool,
    use_cache: bool,
    verbose: bool,
) -> HashSearchOutcome {
    #[cfg(not(test))]
    {
        HASH_ABORT_REQUESTED.store(false, Ordering::SeqCst);
        install_hashing_ctrlc_handler();
        HASHING_ACTIVE.store(true, Ordering::SeqCst);
        let _scope_guard = HashingScopeGuard;
        find_hash_matches_with_abort(files, hash_compare, use_cache, verbose, &HASH_ABORT_REQUESTED)
    }
    #[cfg(test)]
    {
        let abort_flag = AtomicBool::new(false);
        find_hash_matches_with_abort(files, hash_compare, use_cache, verbose, &abort_flag)
    }
}

/// Find groups of files with identical BLAKE3 hashes while observing `abort_flag` for interruption.
pub fn find_hash_matches_with_abort(
    files: &[DupeFileInfo],
    hash_compare: bool,
    use_cache: bool,
    verbose: bool,
    abort_flag: &AtomicBool,
) -> HashSearchOutcome {
    if !hash_compare {
        return HashSearchOutcome::Completed(Vec::new());
    }

    let mut hash_cache = if use_cache {
        match ScanCache::open() {
            Ok(cache) => Some(cache),
            Err(error) => {
                print_yellow!("Could not open hash cache: {error}");
                None
            }
        }
    } else {
        None
    };

    let mut observer = ProgressBarHashObserver::new(verbose);
    find_cached_hash_matches(files, hash_cache.as_mut(), abort_flag, &mut observer)
}

/// Install the process `Ctrl+C` handler once so hashing flushes its checkpoint on the first interrupt
/// and terminates immediately on repeated interrupts or outside hashing.
#[cfg(not(test))]
fn install_hashing_ctrlc_handler() {
    CTRLC_HANDLER_INSTALLED.call_once(|| {
        let _ = ctrlc::set_handler(|| {
            if HASHING_ACTIVE.load(Ordering::SeqCst) && !HASH_ABORT_REQUESTED.swap(true, Ordering::SeqCst) {
                return;
            }
            #[expect(
                clippy::exit,
                reason = "repeated or post-hash Ctrl+C terminates immediately like the default interrupt handler"
            )]
            std::process::exit(130);
        });
    });
}

/// Collect metadata for the grouped files, reading and updating the supplied cache when available.
fn collect_metadata_for_groups_with_cache(
    groups: &[DuplicateGroup],
    scan_cache: Option<ScanCache>,
) -> HashMap<PathBuf, VideoInfo> {
    let all_files: Vec<PathBuf> = groups
        .iter()
        .flat_map(|group| group.files.iter().map(|file| file.path.clone()))
        .collect();

    if all_files.is_empty() {
        return HashMap::new();
    }

    let cached_entries = scan_cache
        .as_ref()
        .and_then(|cache| cache.get_all().ok())
        .unwrap_or_default();

    let mut metadata: HashMap<PathBuf, VideoInfo> = HashMap::new();
    let mut cache_misses: Vec<ProbeCandidate> = Vec::new();

    for path in &all_files {
        let fingerprint = fingerprint_file(path).ok();
        if let Some(path_key) = path.to_str()
            && let Some(cached) = cached_entries.get(path_key)
            && fingerprint.is_some_and(|fingerprint| cached.is_current(&fingerprint))
        {
            metadata.insert(path.clone(), cached.to_video_info());
        } else {
            cache_misses.push(ProbeCandidate {
                path: path.clone(),
                fingerprint,
            });
        }
    }

    let cache_hit_count = metadata.len();
    if cache_hit_count > 0 {
        println!(
            "Scan cache: {}, {}",
            cli_tools_common::count_label(cache_hit_count, "hit", "hits"),
            cli_tools_common::count_label(cache_misses.len(), "miss", "misses")
        );
    }

    if !cache_misses.is_empty() {
        let probed = collect_metadata_parallel(cache_misses);

        if let Some(mut cache) = scan_cache {
            let entries: Vec<(&Path, &VideoInfo, FileFingerprint)> = probed
                .iter()
                .filter_map(|item| {
                    item.fingerprint
                        .map(|fingerprint| (item.path.as_path(), &item.info, fingerprint))
                })
                .collect();
            if let Err(error) = cache.batch_upsert_with_fingerprints(&entries) {
                print_yellow!("Failed to write scan cache: {error}");
            }
        }

        for item in probed {
            metadata.insert(item.path, item.info);
        }
    }

    metadata
}

/// Collect video metadata in parallel using Rayon.
fn collect_metadata_parallel(files: Vec<ProbeCandidate>) -> Vec<ProbedMetadata> {
    #[cfg(not(test))]
    let progress_bar = {
        let progress_bar = ProgressBar::new(files.len() as u64);
        progress_bar.set_style(
            ProgressStyle::default_bar()
                .template(PROGRESS_BAR_TEMPLATE)
                .expect("Failed to set progress bar template")
                .progress_chars(PROGRESS_BAR_CHARS),
        );
        progress_bar
    };
    #[cfg(test)]
    let progress_bar = ProgressBar::hidden();

    let results: Vec<ProbedMetadata> = files
        .into_par_iter()
        .filter_map(|candidate| {
            let result = VideoInfo::from_path(&candidate.path);
            progress_bar.inc(1);
            match result {
                Ok(info) => Some(ProbedMetadata {
                    path: candidate.path,
                    info,
                    fingerprint: candidate.fingerprint,
                }),
                Err(error) => {
                    eprintln!("Error: {error}");
                    None
                }
            }
        })
        .collect();

    progress_bar.finish_and_clear();
    results
}

#[cfg(test)]
mod test_video_info_resolution_string {
    use cli_tools_media::video_info::Resolution;

    use super::*;

    #[test]
    fn formats_resolution() {
        let info = VideoInfo {
            size_bytes: Some(1000),
            duration: Some(60.0),
            resolution: Some(Resolution::new(1920, 1080)),
            codec: Some("h264".to_string()),
            ..Default::default()
        };
        assert_eq!(info.resolution_string(), Some("1920x1080".to_string()));
    }

    #[test]
    fn returns_none_when_resolution_missing() {
        let info = VideoInfo {
            size_bytes: Some(1000),
            duration: Some(60.0),
            codec: Some("h264".to_string()),
            ..Default::default()
        };
        assert_eq!(info.resolution_string(), None);
    }
}

#[cfg(test)]
mod test_hash_matches {
    use std::fs;

    use super::*;

    #[test]
    fn disabled_hash_comparison_finds_nothing() {
        let files = vec![DupeFileInfo::new(PathBuf::from("missing.mp4"), "mp4".to_string())];

        assert_eq!(
            find_hash_matches(&files, false, false, true),
            HashSearchOutcome::Completed(Vec::new())
        );
    }

    #[test]
    fn hashing_without_cache_groups_identical_files() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let first_path = temp_directory.path().join("first.mp4");
        let second_path = temp_directory.path().join("second.mp4");
        fs::write(&first_path, b"same bytes").expect("should write first file");
        fs::write(&second_path, b"same bytes").expect("should write second file");
        let files = vec![
            DupeFileInfo::new(first_path, "mp4".to_string()),
            DupeFileInfo::new(second_path, "mp4".to_string()),
        ];

        assert_eq!(
            find_hash_matches(&files, true, false, true),
            HashSearchOutcome::Completed(vec![vec![0, 1]])
        );
    }
}

#[cfg(test)]
mod test_collect_metadata {
    use std::fs;

    use cli_tools_media::video_info::Resolution;

    use super::*;

    fn cached_info(size_bytes: u64) -> VideoInfo {
        VideoInfo {
            size_bytes: Some(size_bytes),
            duration: Some(90.0),
            resolution: Some(Resolution::new(1920, 1080)),
            codec: Some("hevc".to_string()),
            bitrate_kbps: Some(4_000),
            ..Default::default()
        }
    }

    #[test]
    fn no_groups_collect_nothing() {
        assert!(collect_metadata_for_groups(&[], false).is_empty());
        assert!(collect_metadata_for_groups_with_cache(&[], None).is_empty());
    }

    #[test]
    fn cached_entries_matching_the_file_size_are_used_without_probing() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let first_path = temp_directory.path().join("first.mp4");
        let second_path = temp_directory.path().join("second.mp4");
        fs::write(&first_path, b"first video").expect("should write first file");
        fs::write(&second_path, b"second video").expect("should write second file");
        let first_info = cached_info(11);
        let second_info = cached_info(12);
        let mut cache =
            ScanCache::open_at(&temp_directory.path().join("scan-cache.db")).expect("should open scan cache");
        cache
            .batch_upsert(&[(&first_path, &first_info), (&second_path, &second_info)])
            .expect("should write cache entries");
        let group = DuplicateGroup::new(
            "video".to_string(),
            vec![
                DupeFileInfo::new(first_path.clone(), "mp4".to_string()),
                DupeFileInfo::new(second_path.clone(), "mp4".to_string()),
            ],
        );

        let metadata = collect_metadata_for_groups_with_cache(&[group], Some(cache));

        assert_eq!(metadata.len(), 2);
        assert_eq!(metadata[&first_path].codec.as_deref(), Some("hevc"));
        assert_eq!(metadata[&second_path].size_bytes, Some(12));
    }

    #[test]
    fn cached_entry_with_a_different_size_is_not_used() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let path = temp_directory.path().join("not-a-video.mp4");
        fs::write(&path, b"not a video").expect("should write file");
        let stale_info = cached_info(1);
        let mut cache =
            ScanCache::open_at(&temp_directory.path().join("scan-cache.db")).expect("should open scan cache");
        cache
            .batch_upsert(&[(&path, &stale_info)])
            .expect("should write stale cache entry");
        let group = DuplicateGroup::new(
            "video".to_string(),
            vec![DupeFileInfo::new(path.clone(), "mp4".to_string())],
        );

        let metadata = collect_metadata_for_groups_with_cache(&[group], Some(cache));

        // Without ffprobe the file is left out, with it the file is probed again
        assert!(
            metadata
                .get(&path)
                .is_none_or(|info| info.codec.as_deref() != Some("hevc") && info.size_bytes == Some(11)),
            "a size mismatch should not use the cached entry"
        );
    }
}

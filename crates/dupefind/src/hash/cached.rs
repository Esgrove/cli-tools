//! Exact content duplicate search that reuses and fills the shared `cli-tools.redb` hash cache.
//!
//! `find_cached_hash_matches` hashes the files that share a size with another file,
//! takes current hashes from the `ScanCache`, writes new ones back in checkpoints so an interrupted run keeps them,
//! and reports its progress to a `HashProgressObserver` instead of printing.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use cli_tools_media::scan_cache::{CachedFileHash, ScanCache};

use super::{CalculatedFileHash, IndexedFileHash, calculate_file_hash_with_progress, collect_hash_candidates};
use super::{HashCandidate, group_hash_matches};
use crate::DupeFileInfo;

/// Flush newly computed hashes to the cache every this many files so interrupted runs keep progress.
pub const HASH_CHECKPOINT_INTERVAL: usize = 16;

/// Receives the progress and problems of a cached hash search.
///
/// Every method has an empty default, so an observer implements only what it shows.
pub trait HashProgressObserver {
    /// A file could not be inspected for hashing and is left out.
    fn inspect_failed(&mut self, _path: &Path, _error: &anyhow::Error) {}

    /// The cache could not be read, so every candidate is hashed.
    fn cache_read_failed(&mut self, _error: &anyhow::Error) {}

    /// The cache lookup finished with this many current hashes and files left to hash.
    fn cache_lookup_finished(&mut self, _hits: usize, _misses: usize) {}

    /// Hashing of the cache misses starts, with their total size in bytes.
    fn hashing_started(&mut self, _total_files: usize, _total_bytes: u64) {}

    /// Hashing of one file starts, at the one based `position` of `total_files`.
    fn file_started(&mut self, _position: usize, _total_files: usize, _path: &Path) {}

    /// This many more bytes of the current file were read.
    fn bytes_hashed(&mut self, _bytes: u64) {}

    /// The file at the zero based `index` of the cache misses was hashed.
    fn file_hashed(&mut self, _index: usize) {}

    /// A file could not be hashed and is left out.
    fn hash_failed(&mut self, _path: &Path, _error: &anyhow::Error) {}

    /// New hashes could not be written to the cache.
    fn cache_write_failed(&mut self, _error: &anyhow::Error) {}

    /// The abort flag stopped hashing, and computed hashes are being flushed.
    fn interrupted(&mut self) {}

    /// Hashing ended, whether it completed or was interrupted.
    fn hashing_finished(&mut self) {}
}

/// An observer that ignores every event.
#[derive(Debug, Default, Clone, Copy)]
pub struct SilentHashObserver;

/// Candidates split into those with a current cached hash and those that need hashing.
struct CacheLookup {
    /// Hashes taken from the cache.
    cached: Vec<IndexedFileHash>,
    /// Candidates without a current cached hash.
    misses: Vec<HashCandidate>,
}

/// Outcome of exact content hashing for duplicate detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HashSearchOutcome {
    /// Hashing completed and produced these exact content duplicate groups of file indices.
    Completed(Vec<Vec<usize>>),
    /// Hashing was interrupted after flushing computed hashes to the cache.
    Interrupted,
}

impl HashProgressObserver for SilentHashObserver {}

/// Group files with identical contents, reusing current cached hashes and caching new ones.
///
/// Only files sharing a size with another non-empty file are hashed.
/// A cached hash is used when its size and modification time match the file.
/// Cache lookups and writes need a lossless UTF-8 path, so other paths are always hashed and never cached.
/// New hashes are written every `HASH_CHECKPOINT_INTERVAL` files and at the end.
/// Setting `abort_flag` stops hashing before the next file and returns `HashSearchOutcome::Interrupted`
/// after the computed hashes are written.
/// The returned groups hold indices into `files`.
pub fn find_cached_hash_matches(
    files: &[DupeFileInfo],
    mut hash_cache: Option<&mut ScanCache>,
    abort_flag: &AtomicBool,
    observer: &mut impl HashProgressObserver,
) -> HashSearchOutcome {
    let collection = collect_hash_candidates(files);
    for (path, error) in &collection.errors {
        observer.inspect_failed(path, error);
    }
    if collection.candidates.is_empty() {
        return HashSearchOutcome::Completed(Vec::new());
    }

    let lookup = look_up_cached_hashes(collection.candidates, hash_cache.as_deref(), observer);
    let mut hash_values = lookup.cached;
    let cache_misses = lookup.misses;
    observer.cache_lookup_finished(hash_values.len(), cache_misses.len());

    let total_bytes = cache_misses
        .iter()
        .map(|candidate| candidate.fingerprint.size_bytes)
        .sum();
    observer.hashing_started(cache_misses.len(), total_bytes);

    let total_files = cache_misses.len();
    let mut pending_checkpoint: Vec<CalculatedFileHash> = Vec::with_capacity(HASH_CHECKPOINT_INTERVAL);
    let mut interrupted = false;
    for (index, candidate) in cache_misses.iter().enumerate() {
        if abort_flag.load(Ordering::SeqCst) {
            interrupted = true;
            break;
        }
        observer.file_started(index + 1, total_files, &candidate.path);
        match calculate_file_hash_with_progress(candidate, |bytes_read| observer.bytes_hashed(bytes_read)) {
            Ok(calculated) => {
                hash_values.push(calculated.indexed_hash());
                pending_checkpoint.push(calculated);
                if pending_checkpoint.len() >= HASH_CHECKPOINT_INTERVAL {
                    flush_hash_checkpoint(hash_cache.as_deref_mut(), &mut pending_checkpoint, observer);
                }
                observer.file_hashed(index);
            }
            Err(error) => observer.hash_failed(&candidate.path, &error),
        }
    }
    if !interrupted && abort_flag.load(Ordering::SeqCst) {
        interrupted = true;
    }
    if interrupted {
        observer.interrupted();
    }
    observer.hashing_finished();
    flush_hash_checkpoint(hash_cache, &mut pending_checkpoint, observer);

    if interrupted {
        HashSearchOutcome::Interrupted
    } else {
        HashSearchOutcome::Completed(group_hash_matches(&hash_values))
    }
}

/// Split candidates by whether the cache holds a current hash for them.
fn look_up_cached_hashes(
    candidates: Vec<HashCandidate>,
    hash_cache: Option<&ScanCache>,
    observer: &mut impl HashProgressObserver,
) -> CacheLookup {
    let cached_entries = hash_cache
        .map_or_else(|| Ok(HashMap::new()), ScanCache::get_all_hashes)
        .unwrap_or_else(|error| {
            observer.cache_read_failed(&error);
            HashMap::new()
        });

    let mut cached = Vec::with_capacity(candidates.len());
    let mut misses = Vec::new();
    for candidate in candidates {
        // Like cache writes, lookups require a lossless path key.
        if let Some(path_key) = candidate.path.to_str()
            && let Some(entry) = cached_entries.get(path_key)
            && entry.is_current(candidate.fingerprint.size_bytes, candidate.fingerprint.modified_time_ns)
        {
            cached.push(IndexedFileHash {
                index: candidate.index,
                size_bytes: entry.size_bytes,
                blake3_hash: entry.blake3_hash.clone(),
            });
        } else {
            misses.push(candidate);
        }
    }
    CacheLookup { cached, misses }
}

/// Flush accumulated calculated hashes into the shared `ScanCache` and clear the buffer.
fn flush_hash_checkpoint(
    hash_cache: Option<&mut ScanCache>,
    buffer: &mut Vec<CalculatedFileHash>,
    observer: &mut impl HashProgressObserver,
) {
    if buffer.is_empty() {
        return;
    }
    if let Some(cache) = hash_cache {
        let cache_values: Vec<CachedFileHash> = buffer
            .iter()
            .map(|calculated| CachedFileHash {
                size_bytes: calculated.fingerprint.size_bytes,
                modified_time_ns: calculated.fingerprint.modified_time_ns,
                blake3_hash: calculated.hash.to_string(),
            })
            .collect();
        let entries: Vec<(&Path, &CachedFileHash)> = buffer
            .iter()
            .zip(&cache_values)
            .map(|(calculated, cached)| (calculated.path.as_path(), cached))
            .collect();
        if let Err(error) = cache.batch_upsert_hashes(&entries) {
            observer.cache_write_failed(&error);
        }
    }
    buffer.clear();
}

#[cfg(test)]
mod test_cached_hash_matches {
    use std::fs;
    use std::path::PathBuf;

    use cli_tools_media::file_hash::fingerprint_file;

    use super::*;

    /// Observer that records the events the tests check.
    #[derive(Default)]
    struct RecordingObserver {
        cache_lookups: Vec<(usize, usize)>,
        inspect_failures: Vec<PathBuf>,
        interrupted: bool,
    }

    impl HashProgressObserver for RecordingObserver {
        fn inspect_failed(&mut self, path: &Path, _error: &anyhow::Error) {
            self.inspect_failures.push(path.to_path_buf());
        }

        fn cache_lookup_finished(&mut self, hits: usize, misses: usize) {
            self.cache_lookups.push((hits, misses));
        }

        fn interrupted(&mut self) {
            self.interrupted = true;
        }
    }

    fn find_matches(files: &[DupeFileInfo], hash_cache: Option<&mut ScanCache>) -> Vec<Vec<usize>> {
        let abort_flag = AtomicBool::new(false);
        match find_cached_hash_matches(files, hash_cache, &abort_flag, &mut SilentHashObserver) {
            HashSearchOutcome::Completed(matches) => matches,
            HashSearchOutcome::Interrupted => Vec::new(),
        }
    }

    #[test]
    fn finds_identical_files_with_different_filenames_and_reuses_cache() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let first_path = temp_directory.path().join("first.mp4");
        let second_path = temp_directory.path().join("completely.different.name.mp4");
        let unique_path = temp_directory.path().join("unique.mp4");
        fs::write(&first_path, b"same bytes").expect("should write first file");
        fs::write(&second_path, b"same bytes").expect("should write second file");
        fs::write(&unique_path, b"different!").expect("should write unique file");

        let files = vec![
            DupeFileInfo::new(first_path, "mp4".to_string()),
            DupeFileInfo::new(second_path, "mp4".to_string()),
            DupeFileInfo::new(unique_path, "mp4".to_string()),
        ];
        let database_path = temp_directory.path().join("hash-cache.db");
        let mut cache = ScanCache::open_at(&database_path).expect("should open hash cache");

        let matches = find_matches(&files, Some(&mut cache));

        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0], vec![0, 1]);
        assert_eq!(cache.get_all_hashes().expect("should read hashes").len(), 3);

        let mut observer = RecordingObserver::default();
        let abort_flag = AtomicBool::new(false);
        let cached_outcome = find_cached_hash_matches(&files, Some(&mut cache), &abort_flag, &mut observer);
        assert_eq!(cached_outcome, HashSearchOutcome::Completed(matches));
        assert_eq!(observer.cache_lookups, vec![(3, 0)]);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_path_does_not_use_the_literal_replacement_characters_cached_hash() {
        let tree = cli_tools_common::test_support::TempTree::new();
        let Some(raw_path) = tree.non_utf8_file("videos", "clip", "mp4") else {
            return;
        };
        fs::write(&raw_path, b"RAW").unwrap();
        let replacement_path = tree.file_with("videos/clip\u{fffd}.mp4", b"UTF");
        let matching_path = tree.file_with("videos/matching.mp4", b"RAW");
        assert!(raw_path.to_str().is_none());
        assert_eq!(raw_path.to_string_lossy(), replacement_path.to_str().unwrap());

        let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        for path in [&raw_path, &replacement_path] {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }
        let fingerprint = fingerprint_file(&replacement_path).unwrap();
        assert_eq!(fingerprint_file(&raw_path).unwrap(), fingerprint);
        let replacement_hash = CachedFileHash {
            size_bytes: fingerprint.size_bytes,
            modified_time_ns: fingerprint.modified_time_ns,
            blake3_hash: blake3::hash(b"UTF").to_string(),
        };
        let mut cache = ScanCache::open_at(&tree.join("hash-cache.db")).unwrap();
        assert_eq!(
            cache
                .batch_upsert_hashes(&[(&replacement_path, &replacement_hash)])
                .unwrap(),
            1
        );
        let files = [
            DupeFileInfo::new(raw_path, "mp4".to_string()),
            DupeFileInfo::new(replacement_path, "mp4".to_string()),
            DupeFileInfo::new(matching_path, "mp4".to_string()),
        ];

        let matches = find_matches(&files, Some(&mut cache));

        assert_eq!(matches, vec![vec![0, 2]]);
    }

    #[test]
    fn replaces_stale_cached_hash_after_file_changes() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let first_path = temp_directory.path().join("first.mp4");
        let second_path = temp_directory.path().join("second.mp4");
        fs::write(&first_path, b"same bytes").expect("should write first file");
        fs::write(&second_path, b"same bytes").expect("should write second file");
        let files = vec![
            DupeFileInfo::new(first_path, "mp4".to_string()),
            DupeFileInfo::new(second_path.clone(), "mp4".to_string()),
        ];
        let database_path = temp_directory.path().join("hash-cache.db");
        let mut cache = ScanCache::open_at(&database_path).expect("should open hash cache");
        assert_eq!(find_matches(&files, Some(&mut cache)), vec![vec![0, 1]]);

        fs::write(&second_path, b"different!").expect("should change second file");
        let current_fingerprint = fingerprint_file(&second_path).expect("should fingerprint changed file");
        let stale_hash = CachedFileHash {
            size_bytes: current_fingerprint.size_bytes,
            modified_time_ns: current_fingerprint.modified_time_ns.saturating_sub(1),
            blake3_hash: blake3::hash(b"same bytes").to_string(),
        };
        cache
            .batch_upsert_hashes(&[(&second_path, &stale_hash)])
            .expect("should write stale hash entry");

        let matches = find_matches(&files, Some(&mut cache));
        let cached_entries = cache.get_all_hashes().expect("should read refreshed hashes");
        let refreshed = cached_entries
            .get(second_path.to_string_lossy().as_ref())
            .expect("expected refreshed second file hash");

        assert_eq!(matches, [] as [Vec<usize>; 0]);
        assert_eq!(refreshed.blake3_hash, blake3::hash(b"different!").to_string());
        assert_eq!(refreshed.modified_time_ns, current_fingerprint.modified_time_ns);
    }

    #[test]
    fn preserves_file_order_with_mixed_cache_hits_and_misses() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let first_path = temp_directory.path().join("first.mp4");
        let second_path = temp_directory.path().join("second.mp4");
        fs::write(&first_path, b"same bytes").expect("should write first file");
        fs::write(&second_path, b"same bytes").expect("should write second file");
        let files = vec![
            DupeFileInfo::new(first_path, "mp4".to_string()),
            DupeFileInfo::new(second_path.clone(), "mp4".to_string()),
        ];
        let database_path = temp_directory.path().join("hash-cache.db");
        let mut cache = ScanCache::open_at(&database_path).expect("should open hash cache");
        let fingerprint = fingerprint_file(&second_path).expect("should fingerprint second file");
        let cached_hash = CachedFileHash {
            size_bytes: fingerprint.size_bytes,
            modified_time_ns: fingerprint.modified_time_ns,
            blake3_hash: blake3::hash(b"same bytes").to_string(),
        };
        cache
            .batch_upsert_hashes(&[(&second_path, &cached_hash)])
            .expect("should cache second file hash");

        let matches = find_matches(&files, Some(&mut cache));

        assert_eq!(matches, vec![vec![0, 1]]);
    }

    #[test]
    fn hashing_without_cache_still_groups_identical_files() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let first_path = temp_directory.path().join("first.mp4");
        let second_path = temp_directory.path().join("second.mp4");
        fs::write(&first_path, b"same bytes").expect("should write first file");
        fs::write(&second_path, b"same bytes").expect("should write second file");
        let files = vec![
            DupeFileInfo::new(first_path, "mp4".to_string()),
            DupeFileInfo::new(second_path, "mp4".to_string()),
        ];

        assert_eq!(find_matches(&files, None), vec![vec![0, 1]]);
    }

    #[test]
    fn missing_files_are_reported_and_skipped() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let files = vec![
            DupeFileInfo::new(temp_directory.path().join("missing.mp4"), "mp4".to_string()),
            DupeFileInfo::new(temp_directory.path().join("also-missing.mp4"), "mp4".to_string()),
        ];
        let mut observer = RecordingObserver::default();
        let abort_flag = AtomicBool::new(false);

        let outcome = find_cached_hash_matches(&files, None, &abort_flag, &mut observer);

        assert_eq!(outcome, HashSearchOutcome::Completed(Vec::new()));
        assert_eq!(observer.inspect_failures.len(), 2);
    }
}

#[cfg(test)]
mod test_cached_hash_interruption {
    use std::fs;

    use super::*;

    /// Observer that sets the abort flag once the first file is hashed.
    struct AbortAfterFirstFile<'flag> {
        abort_flag: &'flag AtomicBool,
        interrupted: bool,
    }

    impl HashProgressObserver for AbortAfterFirstFile<'_> {
        fn file_hashed(&mut self, index: usize) {
            if index == 0 {
                self.abort_flag.store(true, Ordering::SeqCst);
            }
        }

        fn interrupted(&mut self) {
            self.interrupted = true;
        }
    }

    #[test]
    fn interruption_flushes_computed_hashes_and_returns_interrupted() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let first_path = temp_directory.path().join("first.mp4");
        let second_path = temp_directory.path().join("second.mp4");
        let third_path = temp_directory.path().join("third.mp4");
        fs::write(&first_path, b"same bytes").unwrap();
        fs::write(&second_path, b"same bytes").unwrap();
        fs::write(&third_path, b"same bytes").unwrap();

        let files = vec![
            DupeFileInfo::new(first_path, "mp4".to_string()),
            DupeFileInfo::new(second_path, "mp4".to_string()),
            DupeFileInfo::new(third_path, "mp4".to_string()),
        ];
        let database_path = temp_directory.path().join("hash-cache.db");
        let mut cache = ScanCache::open_at(&database_path).expect("should open hash cache");
        let abort_flag = AtomicBool::new(false);
        let mut observer = AbortAfterFirstFile {
            abort_flag: &abort_flag,
            interrupted: false,
        };

        let outcome = find_cached_hash_matches(&files, Some(&mut cache), &abort_flag, &mut observer);

        assert_eq!(outcome, HashSearchOutcome::Interrupted);
        assert!(observer.interrupted);
        let cached = cache.get_all_hashes().expect("should read flushed hash cache");
        assert_eq!(
            cached.len(),
            1,
            "the hash computed before interruption must be flushed while remaining files are skipped"
        );
    }

    /// Observer that sets the abort flag once the last of `total` files is hashed, and records file positions.
    struct AbortAfterLastFile<'flag> {
        abort_flag: &'flag AtomicBool,
        total: usize,
        positions: Vec<(usize, usize)>,
        interrupted: bool,
    }

    impl HashProgressObserver for AbortAfterLastFile<'_> {
        fn file_started(&mut self, position: usize, total_files: usize, _path: &Path) {
            self.positions.push((position, total_files));
        }

        fn file_hashed(&mut self, index: usize) {
            if index + 1 == self.total {
                self.abort_flag.store(true, Ordering::SeqCst);
            }
        }

        fn interrupted(&mut self) {
            self.interrupted = true;
        }
    }

    #[test]
    fn an_interruption_during_the_last_file_is_still_reported() {
        let temp_directory = tempfile::TempDir::new().unwrap();
        let files: Vec<DupeFileInfo> = ["first.mp4", "second.mp4", "third.mp4"]
            .iter()
            .map(|name| {
                let path = temp_directory.path().join(name);
                fs::write(&path, b"same bytes").unwrap();
                DupeFileInfo::new(path, "mp4".to_string())
            })
            .collect();
        let abort_flag = AtomicBool::new(false);
        let mut observer = AbortAfterLastFile {
            abort_flag: &abort_flag,
            total: files.len(),
            positions: Vec::new(),
            interrupted: false,
        };

        let outcome = find_cached_hash_matches(&files, None, &abort_flag, &mut observer);

        assert_eq!(outcome, HashSearchOutcome::Interrupted);
        assert!(observer.interrupted);
        assert_eq!(observer.positions, [(1, 3), (2, 3), (3, 3)]);
    }
}

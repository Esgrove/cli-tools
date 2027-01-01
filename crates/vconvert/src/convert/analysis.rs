//! File analysis for video convert.
//!
//! Classifies the gathered files in three phases.
//! Files with a valid scan cache entry are classified from the cache,
//! the rest are probed with ffprobe in parallel and their results written back to the cache,
//! and the combined results are collected into the operation lists and analysis statistics.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use cli_tools_db::locks::{ActiveLockStore, LockRefusal, lock_or_skip};
use cli_tools_media::file_hash::{FileFingerprint, fingerprint_file};
use cli_tools_media::scan_cache::CachedVideoInfo;
use cli_tools_media::video_info::VideoInfo as SharedVideoInfo;
use rayon::iter::Either;
use rayon::prelude::*;

use super::{DuplicateOutcome, VideoConvert};
use crate::classification::{ClassificationRequest, probe_and_classify, resolve_output_collisions};
use crate::database::Database;
use crate::stats::{AnalysisStats, RunStats};
use crate::types::{
    AnalysisFilter, AnalysisOutput, AnalysisResult, ProcessableFileSliceExt, SkipReason, SubtitleFile, VideoFile,
    VideoInfo, VideoInfoCache,
};

/// A gathered file with the subtitle sidecars matched to it.
struct FileWithSubtitles {
    /// The video file to classify.
    file: VideoFile,
    /// Subtitle sidecars matched to the video file.
    subtitles: Vec<SubtitleFile>,
}

impl VideoConvert<'_> {
    /// Analyze files in parallel to determine which need processing.
    /// Runs ffprobe concurrently.
    /// Returns the selected files and the counts from analysis and duplicate handling.
    pub(super) fn analyze_files(
        &self,
        files: Vec<VideoFile>,
        database: &mut Database,
        mut subtitle_matches: HashMap<PathBuf, Vec<SubtitleFile>>,
        abort_flag: &AtomicBool,
        lock_store: Option<&ActiveLockStore>,
    ) -> (AnalysisOutput, RunStats) {
        let start = Instant::now();
        let total_files = files.len();

        // Extract the values needed for analysis to avoid borrowing self in the parallel context
        let filter = AnalysisFilter::from(&self.options);
        let movie_mode = self.options.movie_mode;

        // Phase 1: bulk-load the scan cache into a HashMap for O(1) lookups,
        // pair each file with its subtitles, and split the files into cache hits and misses in parallel.
        // Cache hits are classified right away, which checks the output paths
        // and runs the movie mode stream probe for target codec files.
        // After an abort a hit is still counted but no longer classified.
        // The partition keeps the input order of both lists.
        let scan_cache = database.scan_cache().get_all().unwrap_or_default();
        let files_with_subtitles: Vec<FileWithSubtitles> = files
            .into_iter()
            .map(|file| {
                let subtitles = subtitle_matches.remove(&file.path).unwrap_or_default();
                FileWithSubtitles { file, subtitles }
            })
            .collect();
        let (cache_hits, cache_misses): (Vec<Option<AnalysisResult>>, Vec<FileWithSubtitles>) = files_with_subtitles
            .into_par_iter()
            .partition_map(
                |FileWithSubtitles { file, subtitles }| match usable_cached_info(&scan_cache, &file) {
                    Some(_) if abort_flag.load(Ordering::SeqCst) => Either::Left(None),
                    Some(cached_info) => Either::Left(Some(
                        ClassificationRequest::new(&filter, &cached_info, movie_mode, subtitles).classify(file),
                    )),
                    None => Either::Right(FileWithSubtitles { file, subtitles }),
                },
            );

        self.observer.scan_cache_checked(cache_hits.len(), cache_misses.len());
        let cache_results: Vec<AnalysisResult> = cache_hits.into_iter().flatten().collect();

        // Phase 2 (parallel): run ffprobe only on cache misses, stopping early on abort.
        let probe_results: Vec<VideoInfoCache> = if cache_misses.is_empty() {
            Vec::new()
        } else {
            self.observer.probing_started(cache_misses.len());
            let results: Vec<VideoInfoCache> = cache_misses
                .into_par_iter()
                .filter_map(|FileWithSubtitles { file, subtitles }| {
                    if abort_flag.load(Ordering::SeqCst) {
                        return None;
                    }
                    let result = probe_and_classify(file, subtitles, &filter, movie_mode);
                    self.observer.file_probed();
                    Some(result)
                })
                .collect();
            self.observer.probing_finished();
            results
        };

        // Phase 3: persist completed ffprobe results even if Ctrl+C interrupted remaining probes.
        if !self.options.dry_run {
            let probed_files: Vec<(&Path, SharedVideoInfo, FileFingerprint)> = probe_results
                .iter()
                .filter_map(|entry| {
                    Some((
                        entry.path.as_path(),
                        entry.info.as_ref()?.to_shared(),
                        entry.fingerprint?,
                    ))
                })
                .collect();
            let cache_entries: Vec<(&Path, &SharedVideoInfo, FileFingerprint)> = probed_files
                .iter()
                .map(|(path, info, fingerprint)| (*path, info, *fingerprint))
                .collect();
            if let Err(error) = database.scan_cache_mut().batch_upsert_with_fingerprints(&cache_entries) {
                self.observer.scan_cache_write_failed(&error);
            }
        }

        // Combine cache hits (Phase 1) with ffprobe results (Phase 2)
        let mut results = cache_results;
        results.extend(probe_results.into_iter().map(|entry| entry.result));
        self.collect_analysis_results(
            resolve_output_collisions(results),
            database,
            abort_flag,
            lock_store,
            total_files,
            start,
        )
    }

    /// Group the classified files, handle duplicates, and report the analysis counts.
    fn collect_analysis_results(
        &self,
        results: Vec<AnalysisResult>,
        database: &mut Database,
        abort_flag: &AtomicBool,
        lock_store: Option<&ActiveLockStore>,
        total_files: usize,
        start: Instant,
    ) -> (AnalysisOutput, RunStats) {
        let mut output = AnalysisOutput::default();
        let mut analysis_stats = AnalysisStats::default();
        let mut duplicate_failures = 0;

        for result in results {
            if abort_flag.load(Ordering::SeqCst) {
                break;
            }
            match result {
                AnalysisResult::NeedsConversion(processable) => {
                    analysis_stats.to_convert += 1;
                    output.conversions.push(processable);
                }
                AnalysisResult::NeedsRemux(processable) => {
                    analysis_stats.to_remux += 1;
                    output.remuxes.push(processable);
                }
                AnalysisResult::NeedsRename(processable) => {
                    analysis_stats.to_rename += 1;
                    output.renames.push(processable);
                }
                AnalysisResult::NeedsSubtitleMux(processable) => {
                    analysis_stats.to_subtitle_mux += 1;
                    output.subtitle_muxes.push(processable);
                }
                AnalysisResult::Skip { file, reason } => {
                    if self.options.delete_duplicates
                        && let SkipReason::OutputExists {
                            path: target_path,
                            source_duration,
                        } = &reason
                    {
                        let _lock_guard = if self.options.dry_run {
                            None
                        } else {
                            match lock_or_skip(
                                lock_store,
                                &[file.path.clone(), target_path.clone()],
                                "delete-duplicate",
                            ) {
                                Ok(guard) => guard,
                                Err(LockRefusal::Held(holder)) => {
                                    self.observer.file_locked(&file.path, &holder.tool, holder.pid);
                                    continue;
                                }
                                Err(LockRefusal::Failed(error)) => {
                                    let outcome = DuplicateOutcome::DeleteFailed {
                                        error: format!("Failed to acquire active lock: {error:#}"),
                                    };
                                    analysis_stats.duplicate_delete_failed += 1;
                                    duplicate_failures += 1;
                                    self.observer.duplicate_handled(&file.path, target_path, &outcome);
                                    continue;
                                }
                            }
                        };
                        let outcome = self.delete_duplicate(&file.path, target_path, *source_duration);
                        if outcome.removes_source() {
                            analysis_stats.duplicates_deleted += 1;
                            if !self.options.dry_run {
                                let _ = database.scan_cache_mut().remove_cached_path(&file.path);
                            }
                        } else {
                            analysis_stats.duplicate_delete_failed += 1;
                        }
                        if matches!(
                            outcome,
                            DuplicateOutcome::ProbeFailed { .. } | DuplicateOutcome::DeleteFailed { .. }
                        ) {
                            duplicate_failures += 1;
                        }
                        self.observer.duplicate_handled(&file.path, target_path, &outcome);
                    } else {
                        analysis_stats.count_skip(&reason);
                        self.observer.file_skipped(&file.path, &reason);
                    }
                }
            }
        }

        output.conversions.sort_by_order(self.options.sort);
        output.remuxes.sort_by_order(self.options.sort);
        output.subtitle_muxes.sort_by_order(self.options.sort);

        self.observer
            .analysis_finished(&analysis_stats, total_files, start.elapsed());

        let run_stats = RunStats {
            files_failed: analysis_stats.analysis_failed + duplicate_failures,
            duplicates_deleted: analysis_stats.duplicates_deleted,
            ..RunStats::default()
        };
        (output, run_stats)
    }
}

/// Return the cached video info of `file` when it is complete and still matches the file on disk.
///
/// An entry written by another tool can lack a value such as the duration,
/// which the probe of `vconvert` would reject and which disables the output duration check.
fn usable_cached_info(scan_cache: &HashMap<String, CachedVideoInfo>, file: &VideoFile) -> Option<VideoInfo> {
    let cached_info = scan_cache.get(file.path.to_str()?)?;
    let is_usable = cached_info.has_complete_video_metadata()
        && fingerprint_file(&file.path).is_ok_and(|fingerprint| cached_info.is_current(&fingerprint));
    is_usable.then(|| cached_info.into())
}

#[cfg(test)]
mod test_scan_cache_entry {
    use super::*;

    /// A complete cached entry for a file with the given fingerprint.
    fn complete_info(fingerprint: FileFingerprint) -> CachedVideoInfo {
        CachedVideoInfo {
            codec: "h264".to_string(),
            bitrate_kbps: 8_000,
            size_bytes: fingerprint.size_bytes,
            duration: 60.0,
            width: 1920,
            height: 1080,
            coded_width: 1920,
            coded_height: 1080,
            rotation: 0,
            frames_per_second: 24.0,
            bit_depth: 8,
            modified_time_ns: fingerprint.modified_time_ns,
        }
    }

    #[test]
    fn entries_missing_metadata_that_a_probe_requires_are_not_used() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("clip.mkv");
        std::fs::write(&path, b"video").unwrap();
        let file = VideoFile::new_with_metadata(&path);
        let fingerprint = fingerprint_file(&path).unwrap();
        let is_used = |info: CachedVideoInfo| {
            let scan_cache = HashMap::from([(path.to_str().unwrap().to_string(), info)]);
            usable_cached_info(&scan_cache, &file).is_some()
        };
        assert!(is_used(complete_info(fingerprint)));

        let unusable: [fn(&mut CachedVideoInfo); 8] = [
            |info| info.duration = 0.0,
            |info| info.bitrate_kbps = 0,
            |info| info.codec.clear(),
            |info| info.width = 0,
            |info| info.height = 0,
            |info| info.size_bytes += 1,
            |info| info.modified_time_ns += 1,
            |info| info.modified_time_ns = 0,
        ];
        for (number, make_unusable) in unusable.iter().enumerate() {
            let mut info = complete_info(fingerprint);
            make_unusable(&mut info);
            assert!(!is_used(info), "entry {number} was used");
        }
    }
}

#[cfg(test)]
mod test_analyze_cached_files {
    use std::sync::Mutex;

    use cli_tools_common::test_support::TempTree;

    use super::super::test_helpers::video_info;
    use super::*;
    use crate::observer::ConvertObserver;
    use crate::options::ConvertOptions;

    /// Hit and miss counts reported by one scan cache check.
    #[derive(Debug, PartialEq, Eq)]
    struct CacheCheck {
        hits: usize,
        misses: usize,
    }

    /// Observer that records the scan cache checks and the skipped files with their reasons.
    #[derive(Default)]
    struct RecordingObserver {
        cache_checks: Mutex<Vec<CacheCheck>>,
        skipped: Mutex<Vec<String>>,
    }

    impl ConvertObserver for RecordingObserver {
        fn scan_cache_checked(&self, hits: usize, misses: usize) {
            self.cache_checks.lock().unwrap().push(CacheCheck { hits, misses });
        }

        fn file_skipped(&self, path: &Path, reason: &SkipReason) {
            let name = cli_tools_common::path_to_filename_string(path);
            self.skipped.lock().unwrap().push(format!("{name}: {reason:?}"));
        }
    }

    /// Write the files into the tree with a current H.264 scan cache entry each, in the given order.
    fn cached_files(tree: &TempTree, database: &mut Database, names: &[&str]) -> Vec<VideoFile> {
        names
            .iter()
            .map(|name| {
                let path = tree.file_with(name, b"h264 video");
                let file = VideoFile::new_with_metadata(&path);
                let info = VideoInfo {
                    size_bytes: file.size_bytes,
                    ..video_info("h264")
                };
                database.upsert_scanned_file(&path, &info).unwrap();
                file
            })
            .collect()
    }

    /// File names of the processable files, sorted.
    fn names(files: &[crate::types::ProcessableFile]) -> Vec<String> {
        let mut names: Vec<String> = files
            .iter()
            .map(|file| cli_tools_common::path_to_filename_string(&file.file.path))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn cache_hits_wanting_one_output_resolve_by_input_path() {
        let tree = TempTree::new();
        let mut database = Database::open_in_memory().unwrap();
        let files = cached_files(
            &tree,
            &mut database,
            &["show.mp4", "season/b.mkv", "show.mkv", "season/a.mkv"],
        );
        let observer = RecordingObserver::default();
        let converter = VideoConvert::new(ConvertOptions::default(), &observer);

        let (output, _) = converter.analyze_files(files, &mut database, HashMap::new(), &AtomicBool::new(false), None);

        assert_eq!(names(&output.conversions), ["a.mkv", "b.mkv", "show.mkv"]);
        assert_eq!(
            *observer.cache_checks.lock().unwrap(),
            [CacheCheck { hits: 4, misses: 0 }]
        );
        assert_eq!(
            *observer.skipped.lock().unwrap(),
            [format!(
                "show.mp4: {:?}",
                SkipReason::OutputConflict {
                    path: tree.join("show.x265.mp4")
                }
            )]
        );
    }

    #[test]
    fn abort_before_analysis_counts_the_hits_and_selects_nothing() {
        let tree = TempTree::new();
        let mut database = Database::open_in_memory().unwrap();
        let files = cached_files(&tree, &mut database, &["one.mkv", "nested/two.mkv", "three.mp4"]);
        let observer = RecordingObserver::default();
        let converter = VideoConvert::new(ConvertOptions::default(), &observer);

        let (output, stats) =
            converter.analyze_files(files, &mut database, HashMap::new(), &AtomicBool::new(true), None);

        assert!(output.conversions.is_empty());
        assert!(output.remuxes.is_empty());
        assert!(output.renames.is_empty());
        assert!(output.subtitle_muxes.is_empty());
        assert_eq!(stats.files_failed, 0);
        assert_eq!(
            *observer.cache_checks.lock().unwrap(),
            [CacheCheck { hits: 3, misses: 0 }]
        );
        assert!(observer.skipped.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod test_duplicate_deletion_locks {
    use std::sync::Mutex;

    use cli_tools_common::test_support::TempTree;
    use cli_tools_db::locks::ActiveLockStore;

    use super::super::test_helpers::video_info;
    use super::*;
    use crate::observer::ConvertObserver;
    use crate::options::ConvertOptions;

    #[derive(Default)]
    struct LockObserver {
        locked: Mutex<Vec<PathBuf>>,
        duplicate_outcomes: Mutex<Vec<DuplicateOutcome>>,
    }

    impl ConvertObserver for LockObserver {
        fn file_locked(&self, path: &Path, _holder_tool: &str, _holder_pid: u32) {
            self.locked.lock().unwrap().push(path.to_path_buf());
        }

        fn duplicate_handled(&self, _source: &Path, _target: &Path, outcome: &DuplicateOutcome) {
            self.duplicate_outcomes.lock().unwrap().push(outcome.clone());
        }
    }

    #[test]
    fn duplicate_deletion_skips_file_locked_by_another_tool() {
        let tree = TempTree::new();
        let db_path = tree.join("cli-tools.redb");
        let source = tree.file_with("Movie.mkv", b"h264 source bytes");
        let output = tree.file_with("Movie.x265.mp4", b"hevc output bytes");
        let mut database = Database::open_at(&db_path).expect("open db");
        let source_file = VideoFile::new_with_metadata(&source);
        let source_info = VideoInfo {
            size_bytes: source_file.size_bytes,
            ..video_info("h264")
        };
        database
            .upsert_scanned_file(&source, &source_info)
            .expect("seed scan cache");

        let other_tool = ActiveLockStore::open_at(db_path, "vres").expect("open lock store");
        let _guard = other_tool
            .try_acquire(std::slice::from_ref(&source), "rename")
            .expect("acquire lock");

        let observer = LockObserver::default();
        let options = ConvertOptions {
            paths: vec![source.clone()],
            extensions: vec!["mkv".to_string(), "mp4".to_string()],
            delete_duplicates: true,
            delete: true,
            ..ConvertOptions::default()
        };

        let _ = VideoConvert::new(options, &observer)
            .run(&mut database, &AtomicBool::new(false))
            .expect("run");

        assert!(source.is_file(), "locked duplicate source must not be deleted");
        assert!(output.is_file());
        assert_eq!(*observer.locked.lock().unwrap(), vec![source]);
    }

    #[test]
    fn duplicate_deletion_fails_closed_when_lock_store_errors() {
        let tree = TempTree::new();
        let db_path = tree.join("cli-tools.redb");
        let source = tree.file_with("Movie.mkv", b"source video bytes");
        let output = tree.file_with("Movie.x265.mp4", b"hevc output bytes");
        let mut database = Database::open_at(&db_path).expect("open db");
        let failing_store = ActiveLockStore::open_at(db_path, "vconvert")
            .expect("open lock store")
            .with_injected_acquire_failure("simulated redb write failure");

        let observer = LockObserver::default();
        let options = ConvertOptions {
            paths: vec![source.clone()],
            extensions: vec!["mkv".to_string(), "mp4".to_string()],
            delete_duplicates: true,
            delete: true,
            ..ConvertOptions::default()
        };
        let converter = VideoConvert::new(options, &observer);
        let results = vec![AnalysisResult::Skip {
            file: VideoFile::new_with_metadata(&source),
            reason: SkipReason::OutputExists {
                path: output.clone(),
                source_duration: 120.0,
            },
        }];

        let (_analysis, run_stats) = converter.collect_analysis_results(
            results,
            &mut database,
            &AtomicBool::new(false),
            Some(&failing_store),
            1,
            Instant::now(),
        );

        assert!(source.is_file(), "duplicate source must survive a lock store error");
        assert!(output.is_file());
        assert_eq!(run_stats.files_failed, 1);
        let outcomes = observer.duplicate_outcomes.lock().unwrap().clone();
        assert!(
            matches!(
                outcomes.as_slice(),
                [DuplicateOutcome::DeleteFailed { error }] if error.contains("Failed to acquire active lock")
            ),
            "expected lock failure instead of falling through to delete_duplicate: {outcomes:?}"
        );
    }
}

//! Video information of files from the shared [`ScanCache`], with a probe for the files it does not cover.
//!
//! [`find_cached_videos`] splits files into cache hits and [`ProbeCandidate`]s,
//! [`probe_videos`] probes the candidates in parallel,
//! and [`store_probed_videos`] writes the results back for the files that did not change meanwhile.
//! A tool that handles one file at a time uses the methods of [`ProbeCandidate`] directly.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use cli_tools_common::RegularFileIdentity;
use rayon::prelude::*;

use super::{CachedVideoInfo, ScanCache};
use crate::file_hash::{FileFingerprint, fingerprint_file};
use crate::video_info::VideoInfo;

/// Files split by whether the scan cache has a current entry for them.
#[derive(Debug, Default)]
pub struct CacheLookup {
    /// Files with a current cache entry, in their input order.
    pub hits: Vec<CachedVideo>,
    /// Files that need a probe, in their input order.
    pub misses: Vec<ProbeCandidate>,
}

/// Video file with its information from the scan cache.
#[derive(Debug)]
pub struct CachedVideo {
    /// Path to the video file.
    pub path: PathBuf,
    /// Video information from the scan cache.
    pub info: VideoInfo,
}

/// Video file with the size and modification time it had before a cache lookup or a probe.
#[derive(Debug)]
pub struct ProbeCandidate {
    /// Path to the video file.
    path: PathBuf,
    /// Size and modification time of the file, or `None` when they could not be read.
    fingerprint: Option<FileFingerprint>,
}

/// Result of probing one video file.
#[derive(Debug)]
pub struct ProbedVideo {
    /// Path to the video file.
    pub path: PathBuf,
    /// Probed video information, or why the probe failed.
    pub result: Result<VideoInfo>,
    /// Identity of the regular file that was probed, or `None` when it changed or was replaced during the probe.
    pub identity: Option<RegularFileIdentity>,
    /// Size and modification time of the file, or `None` when it changed since they were read.
    fingerprint: Option<FileFingerprint>,
}

impl ProbeCandidate {
    /// Read the current size and modification time of the file at `path`.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            fingerprint: fingerprint_file(&path).ok(),
            path,
        }
    }

    /// Path to the video file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the cache entry of the file when it still describes the file.
    #[must_use]
    pub fn find_cached<'cache>(
        &self,
        entries: &'cache HashMap<String, CachedVideoInfo>,
    ) -> Option<&'cache CachedVideoInfo> {
        let fingerprint = self.fingerprint?;
        entries
            .get(self.path.to_str()?)
            .filter(|cached| cached.is_current(&fingerprint))
    }

    /// Probe the file and check that it stayed the same from the first read of its metadata until the probe ended.
    pub fn probe(self, probe_file: impl Fn(&Path) -> Result<VideoInfo>) -> ProbedVideo {
        let identity_before = RegularFileIdentity::capture(&self.path).ok();
        let result = probe_file(&self.path);
        let identity_after = RegularFileIdentity::capture(&self.path).ok();
        let is_same_file = identity_before == identity_after;

        let fingerprint = self
            .fingerprint
            .filter(|before| is_same_file && fingerprint_file(&self.path).is_ok_and(|after| after == *before));
        ProbedVideo {
            path: self.path,
            result,
            identity: identity_before.filter(|_| is_same_file),
            fingerprint,
        }
    }
}

/// Split files by whether `cache` has a current entry that `accept` approves.
///
/// File metadata is read in parallel. Without a cache, or when it cannot be read, every file is a miss.
#[must_use]
pub fn find_cached_videos(
    files: Vec<PathBuf>,
    cache: Option<&ScanCache>,
    accept: impl Fn(&CachedVideoInfo) -> bool,
) -> CacheLookup {
    let entries = cache
        .and_then(|scan_cache| scan_cache.get_all().ok())
        .unwrap_or_default();
    let candidates: Vec<ProbeCandidate> = files.into_par_iter().map(ProbeCandidate::new).collect();

    let mut lookup = CacheLookup::default();
    for candidate in candidates {
        match candidate.find_cached(&entries).filter(|cached| accept(cached)) {
            Some(cached) => lookup.hits.push(CachedVideo {
                info: cached.to_video_info(),
                path: candidate.path,
            }),
            None => lookup.misses.push(candidate),
        }
    }
    lookup
}

/// Probe files in parallel, calling `on_probed` after each one, and return the results in the input order.
pub fn probe_videos(
    candidates: Vec<ProbeCandidate>,
    probe_file: impl Fn(&Path) -> Result<VideoInfo> + Sync,
    on_probed: impl Fn() + Sync,
) -> Vec<ProbedVideo> {
    candidates
        .into_par_iter()
        .map(|candidate| {
            let probed = candidate.probe(&probe_file);
            on_probed();
            probed
        })
        .collect()
}

/// Write the successful probe results of unchanged files to the scan cache, and return the number written.
///
/// # Errors
/// Returns an error if the cache cannot be written.
pub fn store_probed_videos<'video>(
    cache: &mut ScanCache,
    videos: impl IntoIterator<Item = &'video ProbedVideo>,
) -> Result<usize> {
    let entries: Vec<(&Path, &VideoInfo, FileFingerprint)> = videos
        .into_iter()
        .filter_map(|video| Some((video.path.as_path(), video.result.as_ref().ok()?, video.fingerprint?)))
        .collect();
    cache.batch_upsert_with_fingerprints(&entries)
}

#[cfg(test)]
mod test_probe {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::Resolution;

    /// Video information with the size of the file and a fixed resolution.
    fn video_info(path: &Path) -> VideoInfo {
        VideoInfo {
            size_bytes: std::fs::metadata(path).ok().map(|metadata| metadata.len()),
            resolution: Some(Resolution::new(1920, 1080)),
            ..VideoInfo::default()
        }
    }

    /// Probe all files that are not cached and store the results, returning the results and the number stored.
    fn probe_and_store(
        files: &[PathBuf],
        cache: &mut ScanCache,
        probe_file: impl Fn(&Path) -> Result<VideoInfo> + Sync,
    ) -> (Vec<ProbedVideo>, usize) {
        let lookup = find_cached_videos(files.to_vec(), Some(cache), |_| true);
        let probed = probe_videos(lookup.misses, probe_file, || {});
        let stored = store_probed_videos(cache, &probed).unwrap();
        (probed, stored)
    }

    #[test]
    fn a_probed_file_is_a_cache_hit_until_it_changes() {
        let tree = TempTree::new();
        let files = [
            tree.file_with("a.mp4", b"first"),
            tree.file_with("nested/b.mkv", b"second"),
        ];
        let mut cache = ScanCache::open_in_memory().unwrap();

        let (probed, stored) = probe_and_store(&files, &mut cache, |path| Ok(video_info(path)));
        assert_eq!(stored, 2);
        assert!(probed.iter().all(|video| video.identity.is_some()));
        assert!(probed.iter().map(|video| &video.path).eq(&files));

        tree.file_with("a.mp4", b"first, changed");
        let lookup = find_cached_videos(files.to_vec(), Some(&cache), |_| true);
        assert!(lookup.misses.iter().map(ProbeCandidate::path).eq([&files[0]]));
        assert!(lookup.hits.iter().map(|hit| &hit.path).eq([&files[1]]));
        assert_eq!(lookup.hits[0].info.resolution, Some(Resolution::new(1920, 1080)));
    }

    #[test]
    fn a_file_that_changes_during_the_probe_is_not_cached() {
        let tree = TempTree::new();
        let files = [
            tree.file_with("growing.mp4", b"start"),
            tree.file_with("still.mp4", b"still"),
        ];
        let mut cache = ScanCache::open_in_memory().unwrap();

        let (probed, stored) = probe_and_store(&files, &mut cache, |path| {
            let info = video_info(path);
            if path == files[0] {
                std::fs::write(path, b"start and more")?;
            }
            Ok(info)
        });

        assert_eq!(stored, 1);
        assert!(probed[0].result.is_ok());
        assert!(probed[0].identity.is_none());
        let cached_paths: Vec<String> = cache.get_all().unwrap().into_keys().collect();
        assert_eq!(cached_paths, [files[1].to_str().unwrap()]);
    }

    #[test]
    fn a_file_replaced_by_one_of_the_same_size_and_time_during_the_probe_is_not_cached() {
        let tree = TempTree::new();
        let file = tree.file_with("clip.mp4", b"before");
        let replacement = tree.file_with("other.mp4", b"after!");
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let mut cache = ScanCache::open_in_memory().unwrap();

        let (probed, stored) = probe_and_store(&[file], &mut cache, |path| {
            std::fs::rename(&replacement, path)?;
            Ok(video_info(path))
        });

        assert_eq!(stored, 0);
        assert!(probed[0].identity.is_none());
    }

    #[test]
    fn a_failed_probe_is_returned_and_not_cached() {
        let tree = TempTree::new();
        let files = [tree.file_with("broken.mp4", b"broken"), tree.join("missing.mp4")];
        let mut cache = ScanCache::open_in_memory().unwrap();

        let (probed, stored) = probe_and_store(&files, &mut cache, |_| anyhow::bail!("no video stream"));

        assert_eq!(stored, 0);
        assert!(probed.iter().all(|video| video.result.is_err()));
        assert!(probed[0].identity.is_some());
        assert!(probed[1].identity.is_none());
    }

    #[test]
    fn a_rejected_entry_and_a_missing_cache_lead_to_a_probe() {
        let tree = TempTree::new();
        let files = vec![tree.file_with("clip.mp4", b"clip")];
        let mut cache = ScanCache::open_in_memory().unwrap();
        probe_and_store(&files, &mut cache, |path| Ok(video_info(path)));

        let rejected = find_cached_videos(files.clone(), Some(&cache), |cached| cached.height < 720);
        assert!(rejected.hits.is_empty());
        let without_cache = find_cached_videos(files, None, |_| true);
        assert!(without_cache.hits.is_empty());

        let probe_count = AtomicUsize::new(0);
        let candidates = rejected.misses.into_iter().chain(without_cache.misses).collect();
        let count_probe = || {
            probe_count.fetch_add(1, Ordering::SeqCst);
        };
        assert_eq!(
            probe_videos(candidates, |path| Ok(video_info(path)), count_probe).len(),
            2
        );
        assert_eq!(probe_count.load(Ordering::SeqCst), 2);
    }
}

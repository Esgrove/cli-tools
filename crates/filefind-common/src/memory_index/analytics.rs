//! Single-pass index analytics aggregation over [`MemoryIndex`].

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};

use cli_tools_common::normalize_stem_cow;
use rayon::prelude::*;

use super::rollup::{display_name_for_path, extension_slice, is_key_below};
use super::{CompactEntry, FastHashMap, FastHashState, MemoryIndex};
use crate::database::duplicates::file_stem;
use crate::types::FileEntry;
use crate::web_query::{
    ANALYTICS_TOP_DIRECTORIES, ANALYTICS_TOP_DUPLICATES, ANALYTICS_TOP_EXTENSIONS, ANALYTICS_TOP_FILES,
    CategoryBreakdown, DirectoryRollup, DirectoryRollupStats, DirectorySummary, DuplicateGroupSummary,
    DuplicateSummary, ExtensionBreakdown, FileCategory, HistogramBucket, IndexAnalytics, classify_extension,
    compute_share_bps, normalize_directory_key,
};

/// Seconds in one day, used for file age bucketing.
const SECONDS_PER_DAY: i64 = 86_400;

/// Maximum number of representative file paths retained per duplicate stem group.
const MAX_DUPLICATE_SAMPLE_PATHS: usize = 5;

/// Number of file size histogram buckets.
const SIZE_BUCKET_COUNT: usize = 14;

/// Bytes in one binary kilobyte, the base of the size bucket bounds.
const KIB: u64 = 1_024;

/// Bytes in one binary megabyte.
const MIB: u64 = 1_024 * KIB;

/// Bytes in one binary gigabyte.
const GIB: u64 = 1_024 * MIB;

/// Keys and labels of the file size histogram buckets.
///
/// Small files share a few coarse buckets,
/// while the range from 100 MB to 16 GB, where video files and most of the indexed bytes sit,
/// is split into roughly doubling steps so the shape of a media library stays visible.
const SIZE_BUCKET_SPECS: [(&str, &str); SIZE_BUCKET_COUNT] = [
    ("empty", "0 B"),
    ("under_100k", "< 100K"),
    ("100k_1m", "100K–1M"),
    ("1m_10m", "1–10M"),
    ("10m_50m", "10–50M"),
    ("50m_100m", "50–100M"),
    ("100m_250m", "100–250M"),
    ("250m_500m", "250–500M"),
    ("500m_1g", "500M–1G"),
    ("1g_2g", "1–2G"),
    ("2g_4g", "2–4G"),
    ("4g_8g", "4–8G"),
    ("8g_16g", "8–16G"),
    ("16g_plus", "≥ 16G"),
];

/// Exclusive upper bound of every size bucket except the last, which has no upper bound.
const SIZE_BUCKET_UPPER_BOUNDS: [u64; SIZE_BUCKET_COUNT - 1] = [
    1,
    100 * KIB,
    MIB,
    10 * MIB,
    50 * MIB,
    100 * MIB,
    250 * MIB,
    500 * MIB,
    GIB,
    2 * GIB,
    4 * GIB,
    8 * GIB,
    16 * GIB,
];

/// Labels and keys for the file modification-age histogram buckets.
const AGE_BUCKET_SPECS: [(&str, &str); 6] = [
    ("24h", "< 24h"),
    ("7d", "1 – 7d"),
    ("30d", "7 – 30d"),
    ("1y", "30d – 1y"),
    ("3y", "1 – 3y"),
    ("older", "> 3y / Unknown"),
];

/// Mutable duplicate stem accumulator used during single-pass analytics.
///
/// Stores slot indices into [`MemoryIndex::entries`] instead of allocating `String` paths for every singleton file,
/// materializing paths only for the top duplicate groups.
#[derive(Default)]
struct StemAccumulator {
    /// Count of files sharing this lowercase stem.
    file_count: u64,
    /// Sum of sizes across all files sharing this stem.
    total_bytes: u64,
    /// Largest single file size in this stem group.
    max_file_bytes: u64,
    /// Up to [`MAX_DUPLICATE_SAMPLE_PATHS`] representative entry slot indices.
    sample_slots: [usize; MAX_DUPLICATE_SAMPLE_PATHS],
    /// Number of valid entries populated in [`Self::sample_slots`].
    sample_count: u8,
}

/// Single-pass accumulator state for [`MemoryIndex::compute_analytics_with_rollup`].
struct AnalyticsAccumulator<'a> {
    /// Count of indexed non-directory files in scope.
    total_files: u64,
    /// Count of indexed directories in scope.
    total_directories: u64,
    /// Total bytes across all indexed non-directory files in scope.
    total_size: u64,
    /// Distinct volume IDs encountered in scope.
    seen_volumes: Vec<i64>,
    /// Last seen volume ID for fast consecutive-entry checks.
    last_volume_id: Option<i64>,
    /// File counts per [`FileCategory`].
    category_counts: [u64; 9],
    /// Byte totals per [`FileCategory`].
    category_bytes: [u64; 9],
    /// Per-extension `(file_count, total_bytes)` totals borrowing directly from the arena when ASCII.
    extension_totals: FastHashMap<&'a str, (u64, u64)>,
    /// File counts per size histogram bucket.
    size_counts: [u64; SIZE_BUCKET_COUNT],
    /// Byte totals per size histogram bucket.
    size_bytes: [u64; SIZE_BUCKET_COUNT],
    /// File counts per age histogram bucket.
    age_counts: [u64; 6],
    /// Byte totals per age histogram bucket.
    age_bytes: [u64; 6],
    /// Min-heap retaining the top [`ANALYTICS_TOP_FILES`] largest files.
    largest_files_heap: BinaryHeap<Reverse<(u64, usize)>>,
    /// Duplicate stem accumulators keyed by lowercase stem, borrowing from the arena when ASCII.
    stems: FastHashMap<Cow<'a, str>, StemAccumulator>,
}

impl StemAccumulator {
    /// Add the counts, sizes, and samples of another accumulator for the same duplicate name.
    fn merge(&mut self, other: &Self) {
        self.file_count += other.file_count;
        self.total_bytes = self.total_bytes.saturating_add(other.total_bytes);
        self.max_file_bytes = self.max_file_bytes.max(other.max_file_bytes);
        let other_samples = other.sample_slots.get(..usize::from(other.sample_count)).unwrap_or(&[]);
        for &slot in other_samples {
            let sample_index = usize::from(self.sample_count);
            let Some(target_slot) = self.sample_slots.get_mut(sample_index) else {
                break;
            };
            *target_slot = slot;
            self.sample_count += 1;
        }
    }
}

impl<'a> AnalyticsAccumulator<'a> {
    /// Create an empty single-pass analytics accumulator.
    fn new() -> Self {
        Self {
            total_files: 0,
            total_directories: 0,
            total_size: 0,
            seen_volumes: Vec::with_capacity(8),
            last_volume_id: None,
            category_counts: [0; 9],
            category_bytes: [0; 9],
            extension_totals: FastHashMap::with_capacity_and_hasher(64, FastHashState::default()),
            size_counts: [0; SIZE_BUCKET_COUNT],
            size_bytes: [0; SIZE_BUCKET_COUNT],
            age_counts: [0; 6],
            age_bytes: [0; 6],
            largest_files_heap: BinaryHeap::with_capacity(ANALYTICS_TOP_FILES + 1),
            stems: FastHashMap::default(),
        }
    }

    /// Record one live entry into the running counters, histograms, top-N heap, and stem map.
    fn record_entry(&mut self, index: &'a MemoryIndex, slot: usize, entry: &CompactEntry, now_unix: i64) {
        if self.last_volume_id != Some(entry.volume_id) {
            self.last_volume_id = Some(entry.volume_id);
            if !self.seen_volumes.contains(&entry.volume_id) {
                self.seen_volumes.push(entry.volume_id);
            }
        }
        if entry.is_directory {
            self.total_directories += 1;
            return;
        }

        self.total_files += 1;
        self.total_size = self.total_size.saturating_add(entry.size);

        let name = index.name_str(entry);
        let lower_name = index.lower_name_str(entry);
        let ext = extension_slice(lower_name);
        let category_index = category_to_index(classify_extension(ext));
        increment_bucket(
            &mut self.category_counts,
            &mut self.category_bytes,
            category_index,
            entry.size,
        );

        let ext_key = if ext.is_empty() { "(none)" } else { ext };
        if let Some(ext_entry) = self.extension_totals.get_mut(ext_key) {
            ext_entry.0 += 1;
            ext_entry.1 = ext_entry.1.saturating_add(entry.size);
        } else {
            self.extension_totals.insert(ext_key, (1, entry.size));
        }

        increment_bucket(
            &mut self.size_counts,
            &mut self.size_bytes,
            size_bucket_index(entry.size),
            entry.size,
        );
        increment_bucket(
            &mut self.age_counts,
            &mut self.age_bytes,
            age_bucket_index(entry.modified_time, now_unix),
            entry.size,
        );

        if self.largest_files_heap.len() < ANALYTICS_TOP_FILES {
            self.largest_files_heap.push(Reverse((entry.size, slot)));
        } else if let Some(&Reverse((smallest_size, _))) = self.largest_files_heap.peek()
            && entry.size > smallest_size
        {
            let _ = self.largest_files_heap.pop();
            self.largest_files_heap.push(Reverse((entry.size, slot)));
        }

        let stem: Cow<'a, str> = if name.is_ascii() {
            Cow::Borrowed(file_stem(lower_name))
        } else {
            Cow::Owned(file_stem(name).to_lowercase())
        };
        if !stem.is_empty() {
            if let Some(acc) = self.stems.get_mut(stem.as_ref()) {
                acc.file_count += 1;
                acc.total_bytes = acc.total_bytes.saturating_add(entry.size);
                if entry.size > acc.max_file_bytes {
                    acc.max_file_bytes = entry.size;
                }
                let sample_index = usize::from(acc.sample_count);
                if let Some(target_slot) = acc.sample_slots.get_mut(sample_index) {
                    *target_slot = slot;
                    acc.sample_count += 1;
                }
            } else {
                let mut sample_slots = [0usize; MAX_DUPLICATE_SAMPLE_PATHS];
                sample_slots[0] = slot;
                self.stems.insert(
                    stem,
                    StemAccumulator {
                        file_count: 1,
                        total_bytes: entry.size,
                        max_file_bytes: entry.size,
                        sample_slots,
                        sample_count: 1,
                    },
                );
            }
        }
    }

    /// Finalize accumulated counters into an immutable [`IndexAnalytics`] snapshot.
    fn into_analytics(self, index: &MemoryIndex, volume_id: Option<i64>, rollup: &DirectoryRollup) -> IndexAnalytics {
        let volume_count = volume_id.map_or_else(
            || index.volumes.len().max(self.seen_volumes.len()) as u64,
            |vid| u64::from(!self.seen_volumes.is_empty() || index.volumes.contains_key(&vid)),
        );

        let categories = build_category_breakdown(&self.category_counts, &self.category_bytes, self.total_size);
        let (top_extensions_by_size, top_extensions_by_count) =
            build_extension_breakdowns(self.extension_totals, self.total_size);
        let size_buckets = build_histogram(&SIZE_BUCKET_SPECS, &self.size_counts, &self.size_bytes);
        let age_buckets = build_histogram(&AGE_BUCKET_SPECS, &self.age_counts, &self.age_bytes);

        let mut largest_slots: Vec<(u64, usize)> =
            self.largest_files_heap.into_iter().map(|Reverse(pair)| pair).collect();
        largest_slots.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
        let largest_files: Vec<FileEntry> = largest_slots
            .into_iter()
            .filter_map(|(_, slot)| index.entries.get(slot).map(|entry| index.materialize_entry(entry)))
            .collect();

        let largest_directories = build_largest_directories(index, rollup, self.total_size);
        let duplicate_summary = build_duplicate_summary(index, merge_normalized_stems(self.stems));

        IndexAnalytics {
            generation: index.generation,
            volume_id,
            total_files: self.total_files,
            total_directories: self.total_directories,
            total_size: self.total_size,
            volume_count,
            categories,
            top_extensions_by_size,
            top_extensions_by_count,
            size_buckets,
            age_buckets,
            largest_files,
            largest_directories,
            duplicate_summary,
        }
    }
}

impl MemoryIndex {
    /// Compute single-pass [`IndexAnalytics`] using a freshly built [`DirectoryRollup`].
    #[must_use]
    pub fn compute_analytics(&self, volume_id: Option<i64>, now_unix: i64) -> IndexAnalytics {
        let rollup = self.compute_directory_rollup(volume_id);
        self.compute_analytics_with_rollup(volume_id, now_unix, &rollup)
    }

    /// Compute single-pass [`IndexAnalytics`], reusing an already-built [`DirectoryRollup`].
    #[must_use]
    pub fn compute_analytics_with_rollup(
        &self,
        volume_id: Option<i64>,
        now_unix: i64,
        rollup: &DirectoryRollup,
    ) -> IndexAnalytics {
        let mut accumulator = AnalyticsAccumulator::new();
        for (slot, entry) in self.entries.iter().enumerate() {
            if !entry.alive {
                continue;
            }
            if volume_id.is_some() && volume_id != Some(entry.volume_id) {
                continue;
            }
            accumulator.record_entry(self, slot, entry, now_unix);
        }
        accumulator.into_analytics(self, volume_id, rollup)
    }
}

/// Increment a fixed-size histogram bucket safely without panicking on out-of-bounds indices.
fn increment_bucket(counts: &mut [u64], bytes: &mut [u64], index: usize, size: u64) {
    if let Some(count) = counts.get_mut(index) {
        *count += 1;
    }
    if let Some(total) = bytes.get_mut(index) {
        *total = total.saturating_add(size);
    }
}

/// Convert category bucket counters into sorted [`CategoryBreakdown`] rows.
fn build_category_breakdown(counts: &[u64; 9], bytes: &[u64; 9], total_size: u64) -> Vec<CategoryBreakdown> {
    let mut categories: Vec<CategoryBreakdown> = FileCategory::ALL
        .iter()
        .enumerate()
        .filter_map(|(idx, &category)| {
            let file_count = counts.get(idx).copied().unwrap_or(0);
            if file_count == 0 {
                return None;
            }
            let total_bytes = bytes.get(idx).copied().unwrap_or(0);
            Some(CategoryBreakdown {
                category: category.as_str().to_string(),
                label: category.label().to_string(),
                file_count,
                total_bytes,
                share_bps: compute_share_bps(total_bytes, total_size),
            })
        })
        .collect();
    categories.sort_by(|left, right| {
        right
            .total_bytes
            .cmp(&left.total_bytes)
            .then_with(|| right.file_count.cmp(&left.file_count))
    });
    categories
}

/// Produce top extension breakdowns sorted by byte size and by file count.
fn build_extension_breakdowns(
    extension_totals: FastHashMap<&str, (u64, u64)>,
    total_size: u64,
) -> (Vec<ExtensionBreakdown>, Vec<ExtensionBreakdown>) {
    let mut all_extensions: Vec<ExtensionBreakdown> = extension_totals
        .into_iter()
        .map(|(extension, (file_count, total_bytes))| {
            let category = if extension == "(none)" {
                FileCategory::Other
            } else {
                classify_extension(extension)
            };
            ExtensionBreakdown {
                extension: extension.to_string(),
                category: category.as_str().to_string(),
                file_count,
                total_bytes,
                share_bps: compute_share_bps(total_bytes, total_size),
            }
        })
        .collect();

    all_extensions.sort_by(|left, right| {
        right
            .total_bytes
            .cmp(&left.total_bytes)
            .then_with(|| right.file_count.cmp(&left.file_count))
            .then_with(|| left.extension.cmp(&right.extension))
    });
    let by_size: Vec<ExtensionBreakdown> = all_extensions.iter().take(ANALYTICS_TOP_EXTENSIONS).cloned().collect();

    all_extensions.sort_by(|left, right| {
        right
            .file_count
            .cmp(&left.file_count)
            .then_with(|| right.total_bytes.cmp(&left.total_bytes))
            .then_with(|| left.extension.cmp(&right.extension))
    });
    let by_count: Vec<ExtensionBreakdown> = all_extensions.into_iter().take(ANALYTICS_TOP_EXTENSIONS).collect();
    (by_size, by_count)
}

/// Convert fixed bucket arrays and label specs into [`HistogramBucket`] entries.
fn build_histogram(specs: &[(&str, &str)], counts: &[u64], bytes: &[u64]) -> Vec<HistogramBucket> {
    specs
        .iter()
        .enumerate()
        .map(|(idx, &(key, label))| HistogramBucket {
            key: key.to_string(),
            label: label.to_string(),
            count: counts.get(idx).copied().unwrap_or(0),
            total_bytes: bytes.get(idx).copied().unwrap_or(0),
        })
        .collect()
}

/// Extract the top [`ANALYTICS_TOP_DIRECTORIES`] directories below a volume by recursive byte size.
///
/// The mount points and the directories above them hold whole volumes, so they are left out.
fn build_largest_directories(index: &MemoryIndex, rollup: &DirectoryRollup, total_size: u64) -> Vec<DirectorySummary> {
    let mount_keys: HashSet<String> = index
        .volumes
        .values()
        .map(|volume| normalize_directory_key(&volume.mount_point))
        .collect();
    let mut candidates: Vec<&DirectoryRollupStats> = rollup
        .directories
        .iter()
        .filter(|(key, stats)| {
            stats.recursive_bytes > 0
                && !mount_keys.contains(key.as_str())
                && mount_keys.iter().any(|mount_key| is_key_below(key, mount_key))
        })
        .map(|(_, stats)| stats)
        .collect();

    let compare = |left: &&DirectoryRollupStats, right: &&DirectoryRollupStats| {
        right
            .recursive_bytes
            .cmp(&left.recursive_bytes)
            .then_with(|| left.display_path.cmp(&right.display_path))
    };
    if candidates.len() > ANALYTICS_TOP_DIRECTORIES {
        candidates.select_nth_unstable_by(ANALYTICS_TOP_DIRECTORIES, compare);
        candidates.truncate(ANALYTICS_TOP_DIRECTORIES);
    }
    candidates.sort_unstable_by(compare);

    candidates
        .into_iter()
        .map(|stats| DirectorySummary {
            name: display_name_for_path(&stats.display_path),
            full_path: stats.display_path.clone(),
            volume_id: stats.volume_id,
            recursive_bytes: stats.recursive_bytes,
            direct_bytes: stats.direct_bytes,
            file_count: stats.file_count,
            directory_count: stats.directory_count,
            share_bps: compute_share_bps(stats.recursive_bytes, total_size),
        })
        .collect()
}

/// Merge the stem accumulators whose stems normalize to the same name.
///
/// Each distinct stem is normalized once, in parallel, with the resolution and codec tag removal dupefind uses,
/// so the duplicate summary groups releases of the same video under one name.
/// Only the stems that normalization changes move to a new key, the others stay in place.
fn merge_normalized_stems(
    mut stems: FastHashMap<Cow<'_, str>, StemAccumulator>,
) -> FastHashMap<Cow<'_, str>, StemAccumulator> {
    let keys: Vec<&str> = stems.keys().map(AsRef::as_ref).collect();
    let renames: Vec<(String, String)> = keys
        .into_par_iter()
        .filter_map(|stem| match normalize_stem_cow(stem) {
            Cow::Borrowed(_) => None,
            Cow::Owned(normalized_stem) => (normalized_stem != stem).then(|| (stem.to_string(), normalized_stem)),
        })
        .collect();

    for (stem, normalized_stem) in renames {
        let Some(accumulator) = stems.remove(stem.as_str()) else {
            continue;
        };
        if let Some(existing) = stems.get_mut(normalized_stem.as_str()) {
            existing.merge(&accumulator);
        } else {
            stems.insert(Cow::Owned(normalized_stem), accumulator);
        }
    }
    stems
}

/// Summarize duplicate file stems into [`DuplicateSummary`].
fn build_duplicate_summary(index: &MemoryIndex, stems: FastHashMap<Cow<'_, str>, StemAccumulator>) -> DuplicateSummary {
    let mut group_count = 0u64;
    let mut duplicate_file_count = 0u64;
    let mut reclaimable_bytes = 0u64;
    let mut candidates: Vec<(Cow<'_, str>, u64, StemAccumulator)> = Vec::new();

    for (stem, acc) in stems {
        if acc.file_count < 2 {
            continue;
        }
        let group_reclaimable = acc.total_bytes.saturating_sub(acc.max_file_bytes);
        group_count += 1;
        duplicate_file_count += acc.file_count;
        reclaimable_bytes = reclaimable_bytes.saturating_add(group_reclaimable);
        candidates.push((stem, group_reclaimable, acc));
    }

    let compare = |left: &(Cow<'_, str>, u64, StemAccumulator), right: &(Cow<'_, str>, u64, StemAccumulator)| {
        right
            .1
            .cmp(&left.1)
            .then_with(|| right.2.file_count.cmp(&left.2.file_count))
            .then_with(|| left.0.cmp(&right.0))
    };
    if candidates.len() > ANALYTICS_TOP_DUPLICATES {
        candidates.select_nth_unstable_by(ANALYTICS_TOP_DUPLICATES, compare);
        candidates.truncate(ANALYTICS_TOP_DUPLICATES);
    }
    candidates.sort_unstable_by(compare);

    let top_groups: Vec<DuplicateGroupSummary> = candidates
        .into_iter()
        .map(|(stem, group_reclaimable, acc)| {
            let sample_len = usize::from(acc.sample_count).min(MAX_DUPLICATE_SAMPLE_PATHS);
            let sample_paths = acc
                .sample_slots
                .get(..sample_len)
                .unwrap_or(&[])
                .iter()
                .filter_map(|&slot| {
                    index
                        .entries
                        .get(slot)
                        .map(|entry| index.full_path_str(entry).to_string())
                })
                .collect();
            DuplicateGroupSummary {
                stem: stem.into_owned(),
                file_count: acc.file_count,
                total_bytes: acc.total_bytes,
                reclaimable_bytes: group_reclaimable,
                sample_paths,
            }
        })
        .collect();

    DuplicateSummary {
        group_count,
        duplicate_file_count,
        reclaimable_bytes,
        top_groups,
    }
}

/// Map a [`FileCategory`] to its fixed bucket array index.
const fn category_to_index(category: FileCategory) -> usize {
    match category {
        FileCategory::Video => 0,
        FileCategory::Audio => 1,
        FileCategory::Image => 2,
        FileCategory::Archive => 3,
        FileCategory::Document => 4,
        FileCategory::Code => 5,
        FileCategory::Executable => 6,
        FileCategory::Data => 7,
        FileCategory::Other => 8,
    }
}

/// Map a file byte size to its bucket index in [`SIZE_BUCKET_SPECS`].
const fn size_bucket_index(size: u64) -> usize {
    let mut remaining: &[u64] = &SIZE_BUCKET_UPPER_BOUNDS;
    let mut index = 0;
    while let [upper_bound, rest @ ..] = remaining {
        if size < *upper_bound {
            return index;
        }
        index += 1;
        remaining = rest;
    }
    index
}

/// Map an optional modification Unix timestamp to its bucket index in [`AGE_BUCKET_SPECS`].
const fn age_bucket_index(modified_unix: Option<i64>, now_unix: i64) -> usize {
    let Some(modified) = modified_unix else {
        return 5;
    };
    let raw_age = now_unix.saturating_sub(modified);
    let age_seconds = if raw_age < 0 { 0 } else { raw_age };
    if age_seconds < SECONDS_PER_DAY {
        0
    } else if age_seconds < 7 * SECONDS_PER_DAY {
        1
    } else if age_seconds < 30 * SECONDS_PER_DAY {
        2
    } else if age_seconds < 365 * SECONDS_PER_DAY {
        3
    } else if age_seconds < 3 * 365 * SECONDS_PER_DAY {
        4
    } else {
        5
    }
}

#[cfg(test)]
mod test_memory_index_analytics {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::types::{IndexedVolume, VolumeType};

    fn make_entry(volume_id: i64, full_path: &str, name: &str, size: u64, is_directory: bool, mtime: i64) -> FileEntry {
        let modified_time = Some(UNIX_EPOCH + Duration::from_secs(u64::try_from(mtime.max(0)).unwrap_or(0)));
        FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: name.to_string(),
            full_path: full_path.to_string(),
            is_directory,
            size,
            created_time: modified_time,
            modified_time,
            mft_reference: None,
        }
    }

    fn sample_index() -> MemoryIndex {
        let mut index = MemoryIndex::new();
        index.upsert_volume(IndexedVolume {
            id: Some(1),
            serial_number: "VOL1".to_string(),
            label: Some("Media".to_string()),
            mount_point: r"C:\".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        });
        index.upsert_volume(IndexedVolume {
            id: Some(2),
            serial_number: "VOL2".to_string(),
            label: Some("Projects".to_string()),
            mount_point: r"D:\".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        });

        let now = 1_750_000_000i64;
        index.upsert_files(&[
            make_entry(1, r"C:\Movies", "Movies", 0, true, now - 100),
            make_entry(
                1,
                r"C:\Movies\The.Matrix.1999.mkv",
                "The.Matrix.1999.mkv",
                4_000_000_000,
                false,
                now - 500,
            ),
            make_entry(
                1,
                r"C:\Movies\The Matrix 1999.mp4",
                "The Matrix 1999.mp4",
                1_500_000_000,
                false,
                now - 2 * SECONDS_PER_DAY,
            ),
            make_entry(1, r"C:\Movies\Subtitles", "Subtitles", 0, true, now - 500),
            make_entry(
                1,
                r"C:\Movies\Subtitles\matrix.srt",
                "matrix.srt",
                64_000,
                false,
                now - 10 * SECONDS_PER_DAY,
            ),
            make_entry(2, r"D:\Code", "Code", 0, true, now - 100),
            make_entry(2, r"D:\Code\main.rs", "main.rs", 12_000, false, now - 100),
            make_entry(
                2,
                r"D:\Code\backup\main.rs",
                "main.rs",
                10_000,
                false,
                now - 400 * SECONDS_PER_DAY,
            ),
        ]);
        index
    }

    #[test]
    fn computes_analytics_categories_extensions_buckets_and_duplicates() {
        let index = sample_index();
        let now = 1_750_000_000i64;
        let analytics = index.compute_analytics(None, now);

        assert_eq!(analytics.total_files, 5);
        assert_eq!(analytics.total_directories, 3);
        assert_eq!(analytics.total_size, 5_500_086_000);
        assert_eq!(analytics.volume_count, 2);
        assert_eq!(analytics.categories[0].category, "video");
        assert_eq!(analytics.categories[0].file_count, 2);
        assert_eq!(analytics.top_extensions_by_size[0].extension, "mkv");
        assert_eq!(analytics.largest_files[0].name, "The.Matrix.1999.mkv");
        assert_eq!(analytics.duplicate_summary.group_count, 1);
        assert_eq!(analytics.duplicate_summary.top_groups[0].stem, "main");
        assert_eq!(analytics.duplicate_summary.reclaimable_bytes, 10_000);
    }

    /// An index of one volume at `mount_point` with the directories and files of `entries`, given as path and size.
    fn index_of_volume(mount_point: &str, entries: &[(&str, u64)]) -> MemoryIndex {
        let mut index = MemoryIndex::new();
        let mut volume = IndexedVolume::new("VOL".into(), mount_point.to_string(), VolumeType::Local);
        volume.id = Some(1);
        index.upsert_volume(volume);
        let entries: Vec<FileEntry> = entries
            .iter()
            .map(|&(path, size)| {
                let name = path.rsplit(['\\', '/']).next().unwrap();
                make_entry(1, path, name, size, size == 0, 0)
            })
            .collect();
        index.upsert_files(&entries);
        index
    }

    fn largest_directory_paths(index: &MemoryIndex) -> Vec<String> {
        index
            .compute_analytics(None, 0)
            .largest_directories
            .into_iter()
            .map(|directory| directory.full_path)
            .collect()
    }

    #[test]
    fn largest_directories_are_below_the_mount_point_of_a_directory_volume() {
        let index = index_of_volume(
            r"D:\Projects\MyApp",
            &[
                (r"D:\Projects\MyApp\src", 0),
                (r"D:\Projects\MyApp\src\main.rs", 300),
                (r"D:\Projects\MyApp\docs", 0),
                (r"D:\Projects\MyApp\docs\guide.md", 200),
                (r"D:\Projects\MyApp\README.md", 100),
            ],
        );
        assert_eq!(
            largest_directory_paths(&index),
            [r"D:\Projects\MyApp\src", r"D:\Projects\MyApp\docs"]
        );

        let index = index_of_volume(
            "/home/me/work",
            &[("/home/me/work/src", 0), ("/home/me/work/src/main.rs", 300)],
        );
        assert_eq!(largest_directory_paths(&index), ["/home/me/work/src"]);

        let index = index_of_volume("/", &[("/data", 0), ("/data/clip.mkv", 300)]);
        assert_eq!(largest_directory_paths(&index), ["/data"]);
    }

    #[test]
    fn a_directory_that_holds_another_volume_stays_among_the_largest() {
        let mut index = index_of_volume("E:", &[(r"E:\Media", 0), (r"E:\Media\film.mkv", 300)]);
        let mut inner = IndexedVolume::new("INNER".into(), r"E:\Media\Linked".into(), VolumeType::Local);
        inner.id = Some(2);
        index.upsert_volume(inner);
        index.upsert_files(&[
            make_entry(2, r"E:\Media\Linked\Shows", "Shows", 0, true, 0),
            make_entry(2, r"E:\Media\Linked\Shows\one.mkv", "one.mkv", 100, false, 0),
        ]);

        assert_eq!(largest_directory_paths(&index), [r"E:\Media", r"E:\Media\Linked\Shows"]);
    }

    #[test]
    fn handles_unicode_final_sigma_stems_and_mixed_case_extensions_consistently() {
        let mut index = sample_index();
        let now = 1_750_000_000i64;
        index.upsert_files(&[
            make_entry(2, r"D:\Greek\ΑΒΣ.txt", "ΑΒΣ.txt", 100, false, now),
            make_entry(2, r"D:\Greek\αβς.mkv", "αβς.mkv", 200, false, now),
        ]);

        let analytics = index.compute_analytics(None, now);
        assert_eq!(analytics.duplicate_summary.group_count, 2);
        let duplicates = index.find_duplicates();
        assert!(duplicates.iter().any(|(stem, files)| stem == "αβς" && files.len() == 2));
    }
}

#[cfg(test)]
mod test_normalized_duplicate_summary {
    use super::*;
    use crate::types::{IndexedVolume, VolumeType};

    fn video(full_path: &str, size: u64) -> FileEntry {
        let name = full_path.rsplit('/').next().unwrap_or(full_path).to_string();
        let mut entry = FileEntry::new(1, name, full_path.to_string(), false);
        entry.size = size;
        entry
    }

    #[test]
    fn releases_with_different_resolution_and_codec_tags_share_one_group() {
        let mut index = MemoryIndex::new();
        index.upsert_volume(IndexedVolume {
            id: Some(1),
            serial_number: "VOL1".to_string(),
            label: None,
            mount_point: "/media".to_string(),
            volume_type: VolumeType::Local,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        });
        index.upsert_files(&[
            video("/media/a/Movie.2160p.x265.mkv", 8_000),
            video("/media/b/Movie.1080p.mp4", 3_000),
            video("/media/c/movie.mkv", 1_000),
            video("/media/d/Other.mkv", 500),
        ]);

        let summary = index.compute_analytics(None, 0).duplicate_summary;

        assert_eq!(summary.group_count, 1);
        assert_eq!(summary.duplicate_file_count, 3);
        assert_eq!(summary.reclaimable_bytes, 4_000);
        let group = &summary.top_groups[0];
        assert_eq!(group.stem, "movie");
        assert_eq!(group.total_bytes, 12_000);
        assert_eq!(group.sample_paths.len(), 3);
    }

    #[test]
    fn merging_keeps_at_most_the_sample_limit() {
        let mut first = StemAccumulator {
            file_count: 3,
            total_bytes: 30,
            max_file_bytes: 20,
            sample_slots: [1; MAX_DUPLICATE_SAMPLE_PATHS],
            sample_count: 3,
        };
        let second = StemAccumulator {
            file_count: u64::try_from(MAX_DUPLICATE_SAMPLE_PATHS).unwrap(),
            total_bytes: 100,
            max_file_bytes: 50,
            sample_slots: [2; MAX_DUPLICATE_SAMPLE_PATHS],
            sample_count: u8::try_from(MAX_DUPLICATE_SAMPLE_PATHS).unwrap(),
        };

        first.merge(&second);

        assert_eq!(first.file_count, 3 + u64::try_from(MAX_DUPLICATE_SAMPLE_PATHS).unwrap());
        assert_eq!(first.total_bytes, 130);
        assert_eq!(first.max_file_bytes, 50);
        assert_eq!(usize::from(first.sample_count), MAX_DUPLICATE_SAMPLE_PATHS);
    }
}

#[cfg(test)]
mod test_size_buckets {
    use super::*;

    #[test]
    fn specs_and_upper_bounds_line_up() {
        assert_eq!(SIZE_BUCKET_SPECS.len(), SIZE_BUCKET_UPPER_BOUNDS.len() + 1);
        assert!(SIZE_BUCKET_UPPER_BOUNDS.is_sorted());
    }

    #[test]
    fn empty_files_get_their_own_bucket() {
        assert_eq!(size_bucket_index(0), 0);
        assert_eq!(size_bucket_index(1), 1);
    }

    #[test]
    fn upper_bounds_are_exclusive() {
        assert_eq!(size_bucket_index(100 * KIB - 1), 1);
        assert_eq!(size_bucket_index(100 * KIB), 2);
        assert_eq!(size_bucket_index(GIB - 1), 8);
        assert_eq!(size_bucket_index(GIB), 9);
        assert_eq!(size_bucket_index(16 * GIB - 1), 12);
        assert_eq!(size_bucket_index(16 * GIB), 13);
    }

    #[test]
    fn typical_video_sizes_spread_across_buckets() {
        assert_eq!(SIZE_BUCKET_SPECS[size_bucket_index(180 * MIB)].0, "100m_250m");
        assert_eq!(SIZE_BUCKET_SPECS[size_bucket_index(400 * MIB)].0, "250m_500m");
        assert_eq!(SIZE_BUCKET_SPECS[size_bucket_index(700 * MIB)].0, "500m_1g");
        assert_eq!(SIZE_BUCKET_SPECS[size_bucket_index(1536 * MIB)].0, "1g_2g");
        assert_eq!(SIZE_BUCKET_SPECS[size_bucket_index(3 * GIB)].0, "2g_4g");
        assert_eq!(SIZE_BUCKET_SPECS[size_bucket_index(6 * GIB)].0, "4g_8g");
        assert_eq!(SIZE_BUCKET_SPECS[size_bucket_index(12 * GIB)].0, "8g_16g");
    }

    #[test]
    fn largest_sizes_land_in_the_open_bucket() {
        assert_eq!(size_bucket_index(u64::MAX), SIZE_BUCKET_COUNT - 1);
    }

    #[test]
    fn histogram_counts_files_and_bytes_per_bucket() {
        let mut counts = [0; SIZE_BUCKET_COUNT];
        let mut bytes = [0; SIZE_BUCKET_COUNT];
        for size in [300 * MIB, 400 * MIB, 3 * GIB] {
            increment_bucket(&mut counts, &mut bytes, size_bucket_index(size), size);
        }
        let histogram = build_histogram(&SIZE_BUCKET_SPECS, &counts, &bytes);
        assert_eq!(histogram.len(), SIZE_BUCKET_COUNT);
        let mid = histogram.iter().find(|bucket| bucket.key == "250m_500m").unwrap();
        assert_eq!(mid.count, 2);
        assert_eq!(mid.total_bytes, 700 * MIB);
        let large = histogram.iter().find(|bucket| bucket.key == "2g_4g").unwrap();
        assert_eq!(large.count, 1);
    }
}

//! Single-pass index analytics aggregation over [`MemoryIndex`].

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use super::rollup::display_name_for_path;
use super::{CompactEntry, MemoryIndex};
use crate::database::duplicates::{file_stem, lowercase_into};
use crate::types::FileEntry;
use crate::web_query::{
    ANALYTICS_TOP_DIRECTORIES, ANALYTICS_TOP_DUPLICATES, ANALYTICS_TOP_EXTENSIONS, ANALYTICS_TOP_FILES,
    CategoryBreakdown, DirectoryRollup, DirectorySummary, DuplicateGroupSummary, DuplicateSummary, ExtensionBreakdown,
    FileCategory, HistogramBucket, IndexAnalytics, classify_extension, compute_share_bps, extract_extension_lower,
    parent_directory_of,
};

/// Seconds in one day, used for file age bucketing.
const SECONDS_PER_DAY: i64 = 86_400;

/// Labels and keys for the logarithmic file size histogram buckets.
const SIZE_BUCKET_SPECS: [(&str, &str); 7] = [
    ("empty", "0 B"),
    ("tiny", "< 10 KB"),
    ("small", "10 KB – 1 MB"),
    ("medium", "1 – 100 MB"),
    ("large", "100 MB – 1 GB"),
    ("xlarge", "1 – 10 GB"),
    ("huge", "≥ 10 GB"),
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
#[derive(Default)]
struct StemAccumulator {
    /// Count of files sharing this lowercase stem.
    file_count: u64,
    /// Sum of sizes across all files sharing this stem.
    total_bytes: u64,
    /// Largest single file size in this stem group.
    max_file_bytes: u64,
    /// Up to 5 representative paths from this stem group.
    sample_paths: Vec<String>,
}

/// Single-pass accumulator state for [`MemoryIndex::compute_analytics_with_rollup`].
struct AnalyticsAccumulator {
    /// Count of indexed non-directory files in scope.
    total_files: u64,
    /// Count of indexed directories in scope.
    total_directories: u64,
    /// Total bytes across all indexed non-directory files in scope.
    total_size: u64,
    /// Distinct volume IDs encountered in scope.
    seen_volumes: HashSet<i64>,
    /// File counts per [`FileCategory`].
    category_counts: [u64; 9],
    /// Byte totals per [`FileCategory`].
    category_bytes: [u64; 9],
    /// Per-extension `(file_count, total_bytes)` totals.
    extension_totals: HashMap<String, (u64, u64)>,
    /// File counts per size histogram bucket.
    size_counts: [u64; 7],
    /// Byte totals per size histogram bucket.
    size_bytes: [u64; 7],
    /// File counts per age histogram bucket.
    age_counts: [u64; 6],
    /// Byte totals per age histogram bucket.
    age_bytes: [u64; 6],
    /// Min-heap retaining the top [`ANALYTICS_TOP_FILES`] largest files.
    largest_files_heap: BinaryHeap<Reverse<(u64, usize)>>,
    /// Duplicate stem accumulators keyed by lowercase stem.
    stems: HashMap<String, StemAccumulator>,
    /// Reusable buffer for lowercasing file stems without allocating on hits.
    stem_buffer: String,
}

impl AnalyticsAccumulator {
    /// Create an empty single-pass analytics accumulator.
    fn new() -> Self {
        Self {
            total_files: 0,
            total_directories: 0,
            total_size: 0,
            seen_volumes: HashSet::new(),
            category_counts: [0; 9],
            category_bytes: [0; 9],
            extension_totals: HashMap::new(),
            size_counts: [0; 7],
            size_bytes: [0; 7],
            age_counts: [0; 6],
            age_bytes: [0; 6],
            largest_files_heap: BinaryHeap::with_capacity(ANALYTICS_TOP_FILES + 1),
            stems: HashMap::new(),
            stem_buffer: String::with_capacity(128),
        }
    }

    /// Record one live entry into the running counters, histograms, top-N heap, and stem map.
    fn record_entry(&mut self, index: &MemoryIndex, slot: usize, entry: &CompactEntry, now_unix: i64) {
        self.seen_volumes.insert(entry.volume_id);
        if entry.is_directory {
            self.total_directories += 1;
            return;
        }

        self.total_files += 1;
        self.total_size = self.total_size.saturating_add(entry.size);

        let name = index.name_str(entry);
        let ext = extract_extension_lower(name);
        let category_index = category_to_index(classify_extension(&ext));
        increment_bucket(
            &mut self.category_counts,
            &mut self.category_bytes,
            category_index,
            entry.size,
        );

        let ext_key = if ext.is_empty() { "(none)".to_string() } else { ext };
        let ext_entry = self.extension_totals.entry(ext_key).or_insert((0, 0));
        ext_entry.0 += 1;
        ext_entry.1 = ext_entry.1.saturating_add(entry.size);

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

        lowercase_into(file_stem(name), &mut self.stem_buffer);
        if !self.stem_buffer.is_empty() {
            let acc = if self.stems.contains_key(self.stem_buffer.as_str()) {
                self.stems.get_mut(self.stem_buffer.as_str())
            } else {
                Some(self.stems.entry(self.stem_buffer.clone()).or_default())
            };
            if let Some(acc) = acc {
                acc.file_count += 1;
                acc.total_bytes = acc.total_bytes.saturating_add(entry.size);
                if entry.size > acc.max_file_bytes {
                    acc.max_file_bytes = entry.size;
                }
                if acc.sample_paths.len() < 5 {
                    acc.sample_paths.push(index.full_path_str(entry).to_string());
                }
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

        let largest_directories = build_largest_directories(rollup, self.total_size);
        let duplicate_summary = build_duplicate_summary(self.stems);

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
    extension_totals: HashMap<String, (u64, u64)>,
    total_size: u64,
) -> (Vec<ExtensionBreakdown>, Vec<ExtensionBreakdown>) {
    let mut all_extensions: Vec<ExtensionBreakdown> = extension_totals
        .into_iter()
        .map(|(extension, (file_count, total_bytes))| {
            let category = if extension == "(none)" {
                FileCategory::Other
            } else {
                classify_extension(&extension)
            };
            ExtensionBreakdown {
                extension,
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

/// Extract the top [`ANALYTICS_TOP_DIRECTORIES`] non-root directories by recursive byte size.
fn build_largest_directories(rollup: &DirectoryRollup, total_size: u64) -> Vec<DirectorySummary> {
    let mut largest: Vec<DirectorySummary> = rollup
        .directories
        .values()
        .filter(|stats| stats.recursive_bytes > 0 && parent_directory_of(&stats.display_path).is_some())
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
        .collect();
    largest.sort_by(|left, right| {
        right
            .recursive_bytes
            .cmp(&left.recursive_bytes)
            .then_with(|| left.full_path.cmp(&right.full_path))
    });
    largest.truncate(ANALYTICS_TOP_DIRECTORIES);
    largest
}

/// Summarize duplicate file stems into [`DuplicateSummary`].
fn build_duplicate_summary(stems: HashMap<String, StemAccumulator>) -> DuplicateSummary {
    let mut group_count = 0u64;
    let mut duplicate_file_count = 0u64;
    let mut reclaimable_bytes = 0u64;
    let mut top_groups: Vec<DuplicateGroupSummary> = Vec::new();
    for (stem, acc) in stems {
        if acc.file_count < 2 {
            continue;
        }
        let group_reclaimable = acc.total_bytes.saturating_sub(acc.max_file_bytes);
        group_count += 1;
        duplicate_file_count += acc.file_count;
        reclaimable_bytes = reclaimable_bytes.saturating_add(group_reclaimable);
        top_groups.push(DuplicateGroupSummary {
            stem,
            file_count: acc.file_count,
            total_bytes: acc.total_bytes,
            reclaimable_bytes: group_reclaimable,
            sample_paths: acc.sample_paths,
        });
    }
    top_groups.sort_by(|left, right| {
        right
            .reclaimable_bytes
            .cmp(&left.reclaimable_bytes)
            .then_with(|| right.file_count.cmp(&left.file_count))
            .then_with(|| left.stem.cmp(&right.stem))
    });
    top_groups.truncate(ANALYTICS_TOP_DUPLICATES);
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
    const TEN_KB: u64 = 10 * 1_024;
    const ONE_MB: u64 = 1_024 * 1_024;
    const HUNDRED_MB: u64 = 100 * ONE_MB;
    const ONE_GB: u64 = 1_024 * ONE_MB;
    const TEN_GB: u64 = 10 * ONE_GB;

    if size == 0 {
        0
    } else if size < TEN_KB {
        1
    } else if size < ONE_MB {
        2
    } else if size < HUNDRED_MB {
        3
    } else if size < ONE_GB {
        4
    } else if size < TEN_GB {
        5
    } else {
        6
    }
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
}

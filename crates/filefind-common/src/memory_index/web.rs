//! Filtered web search, single-pass analytics, and directory rollup queries on [`MemoryIndex`].

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::time::Instant;

use anyhow::Result;
use rayon::prelude::*;

use super::{CompactEntry, MemoryIndex};
use crate::database::duplicates::{file_stem, lowercase_into};
use crate::database::search::{CompiledNeedle, compile_regex, glob_matches};
use crate::types::FileEntry;
use crate::web_query::{
    ANALYTICS_TOP_DIRECTORIES, ANALYTICS_TOP_DUPLICATES, ANALYTICS_TOP_EXTENSIONS, ANALYTICS_TOP_FILES,
    CategoryBreakdown, DirectoryListQuery, DirectoryListing, DirectoryNode, DirectoryRollup, DirectoryRollupStats,
    DirectorySummary, DuplicateGroupSummary, DuplicateSummary, EntryKindFilter, ExtensionBreakdown, FileCategory,
    HistogramBucket, IndexAnalytics, MAX_WEB_PAGE_SIZE, SearchMode, WebSearchFilter, WebSearchPage, WebSortDirection,
    WebSortField, build_breadcrumbs, classify_extension, compute_share_bps, expand_dot_patterns,
    extract_extension_lower, normalize_directory_key, parent_directory_of,
};

/// Seconds in one day, used for file age bucketing.
const SECONDS_PER_DAY: i64 = 86_400;

/// Default maximum children returned by one directory listing.
const DEFAULT_DIRECTORY_LIST_LIMIT: usize = 500;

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

/// Precompiled search matcher for [`MemoryIndex::search_filtered`].
enum CompiledWebQuery {
    /// Empty query that matches every entry.
    MatchAll,
    /// Disjunction/conjunction of compiled term matchers.
    Terms {
        /// Per-term compiled matcher groups (each group matches if any variant inside matches).
        groups: Vec<Vec<CompiledTerm>>,
        /// Optional whole-query combined variants (e.g. `foo.bar` and `foobar` for `["foo", "bar"]`).
        combined_variants: Vec<CompiledTerm>,
        /// Whether all groups must match (`true`) or any group suffices (`false`).
        match_all: bool,
    },
}

/// Single compiled search term matcher.
enum CompiledTerm {
    /// Substring match against file name.
    NameNeedle(CompiledNeedle),
    /// Substring match against full path.
    PathNeedle(CompiledNeedle),
    /// Glob match against file name (already lowercased when case-insensitive).
    Glob(String),
    /// Exact file name match (already lowercased when case-insensitive).
    ExactName(String),
    /// Regular expression match against file name.
    Regex(regex::Regex),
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

impl CompiledWebQuery {
    /// Compile raw query text and options from [`WebSearchFilter`] into reusable matchers.
    fn compile(filter: &WebSearchFilter) -> Result<Self> {
        let terms = tokenize_query(&filter.query);
        if terms.is_empty() {
            return Ok(Self::MatchAll);
        }

        let mut groups = Vec::with_capacity(terms.len());
        for term in &terms {
            let variants = if filter.expand_dots
                && matches!(filter.mode, SearchMode::Auto | SearchMode::Name | SearchMode::Path)
            {
                expand_dot_patterns(std::slice::from_ref(term))
            } else {
                vec![term.clone()]
            };

            let mut compiled_group = Vec::with_capacity(variants.len());
            for variant in variants {
                compiled_group.push(CompiledTerm::compile(&variant, filter.mode, filter.case_sensitive)?);
            }
            groups.push(compiled_group);
        }

        let mut combined_variants = Vec::new();
        if filter.expand_dots
            && terms.len() > 1
            && matches!(filter.mode, SearchMode::Auto | SearchMode::Name | SearchMode::Path)
        {
            let simple: Vec<&str> = terms
                .iter()
                .filter(|term| !term.contains('*') && !term.contains('?') && !term.contains('.') && !term.contains(' '))
                .map(String::as_str)
                .collect();
            if simple.len() == terms.len() {
                for combined in [simple.concat(), simple.join(".")] {
                    combined_variants.push(CompiledTerm::compile(&combined, filter.mode, filter.case_sensitive)?);
                }
            }
        }

        Ok(Self::Terms {
            groups,
            combined_variants,
            match_all: filter.match_all,
        })
    }

    /// Evaluate whether `entry` satisfies the compiled query.
    fn matches(&self, index: &MemoryIndex, entry: &CompactEntry, case_sensitive: bool) -> bool {
        match self {
            Self::MatchAll => true,
            Self::Terms {
                groups,
                combined_variants,
                match_all,
            } => {
                if combined_variants
                    .iter()
                    .any(|variant| variant.matches(index, entry, case_sensitive))
                {
                    return true;
                }
                if *match_all {
                    groups.iter().all(|group| {
                        group
                            .iter()
                            .any(|variant| variant.matches(index, entry, case_sensitive))
                    })
                } else {
                    groups.iter().any(|group| {
                        group
                            .iter()
                            .any(|variant| variant.matches(index, entry, case_sensitive))
                    })
                }
            }
        }
    }
}

impl CompiledTerm {
    /// Compile one pattern string under `mode` and `case_sensitive`.
    fn compile(pattern: &str, mode: SearchMode, case_sensitive: bool) -> Result<Self> {
        match mode {
            SearchMode::Auto => {
                if pattern.contains('*') || pattern.contains('?') {
                    let prepared = if case_sensitive {
                        pattern.to_string()
                    } else {
                        pattern.to_lowercase()
                    };
                    Ok(Self::Glob(prepared))
                } else {
                    Ok(Self::NameNeedle(CompiledNeedle::new(pattern, case_sensitive)))
                }
            }
            SearchMode::Name => Ok(Self::NameNeedle(CompiledNeedle::new(pattern, case_sensitive))),
            SearchMode::Glob => {
                let prepared = if case_sensitive {
                    pattern.to_string()
                } else {
                    pattern.to_lowercase()
                };
                Ok(Self::Glob(prepared))
            }
            SearchMode::Regex => Ok(Self::Regex(compile_regex(pattern, case_sensitive)?)),
            SearchMode::ExactName => {
                let prepared = if case_sensitive {
                    pattern.to_string()
                } else {
                    pattern.to_lowercase()
                };
                Ok(Self::ExactName(prepared))
            }
            SearchMode::Path => Ok(Self::PathNeedle(CompiledNeedle::new(pattern, case_sensitive))),
        }
    }

    /// Check whether `entry` matches this compiled term.
    fn matches(&self, index: &MemoryIndex, entry: &CompactEntry, case_sensitive: bool) -> bool {
        match self {
            Self::NameNeedle(needle) => {
                let haystack = if case_sensitive {
                    index.name_str(entry).as_bytes()
                } else {
                    index.lower_name_str(entry).as_bytes()
                };
                needle.matches_bytes(haystack)
            }
            Self::PathNeedle(needle) => {
                let haystack = if case_sensitive {
                    index.full_path_str(entry).as_bytes()
                } else {
                    index.lower_full_path_str(entry).as_bytes()
                };
                needle.matches_bytes(haystack)
            }
            Self::Glob(glob) => {
                let candidate = if case_sensitive {
                    index.name_str(entry)
                } else {
                    index.lower_name_str(entry)
                };
                glob_matches(candidate, glob)
            }
            Self::ExactName(target) => {
                let candidate = if case_sensitive {
                    index.name_str(entry)
                } else {
                    index.lower_name_str(entry)
                };
                candidate == target
            }
            Self::Regex(regex) => regex.is_match(index.name_str(entry)),
        }
    }
}

impl MemoryIndex {
    /// Execute a filtered, sorted, paginated web search across all live entries.
    ///
    /// # Errors
    /// Returns an error if [`SearchMode::Regex`] is requested with an invalid regular expression.
    pub fn search_filtered(&self, filter: &WebSearchFilter) -> Result<WebSearchPage> {
        let started = Instant::now();
        let page_size = filter.page_size.clamp(1, MAX_WEB_PAGE_SIZE);
        let compiled_query = CompiledWebQuery::compile(filter)?;

        let normalized_prefix = filter
            .path_prefix
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(normalize_prefix_for_match);

        let normalized_extensions: HashSet<String> = filter
            .extensions
            .iter()
            .map(|ext| ext.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|ext| !ext.is_empty())
            .collect();

        let category_filter = filter.category.as_deref().and_then(FileCategory::parse);

        let mut matching_slots: Vec<usize> = self
            .entries
            .par_iter()
            .enumerate()
            .filter_map(|(slot, entry)| {
                if !entry.alive {
                    return None;
                }
                if !self.matches_structural_filters(
                    entry,
                    filter,
                    normalized_prefix.as_deref(),
                    &normalized_extensions,
                    category_filter,
                ) {
                    return None;
                }
                if !compiled_query.matches(self, entry, filter.case_sensitive) {
                    return None;
                }
                Some(slot)
            })
            .collect();

        let total_matches = matching_slots.len();
        let total_matched_bytes: u64 = matching_slots
            .par_iter()
            .map(|&slot| {
                self.entries
                    .get(slot)
                    .filter(|entry| !entry.is_directory)
                    .map_or(0, |entry| entry.size)
            })
            .sum();

        let offset = filter.page.saturating_mul(page_size);
        let entries = if offset >= total_matches {
            Vec::new()
        } else {
            let end = offset.saturating_add(page_size).min(total_matches);
            let compare =
                |left: &usize, right: &usize| self.compare_slots(*left, *right, filter.sort_by, filter.sort_dir);

            if end < total_matches {
                matching_slots.select_nth_unstable_by(end, compare);
                matching_slots.truncate(end);
            }
            if offset > 0 && offset < matching_slots.len() {
                matching_slots.select_nth_unstable_by(offset, compare);
            }
            let page_slice = matching_slots.get_mut(offset..).unwrap_or(&mut []);
            page_slice.sort_unstable_by(compare);

            page_slice
                .iter()
                .filter_map(|&slot| self.entries.get(slot).map(|entry| self.materialize_entry(entry)))
                .collect()
        };

        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(WebSearchPage {
            entries,
            total_matches,
            total_matched_bytes,
            page: filter.page,
            page_size,
            duration_ms,
        })
    }

    /// Compute a full [`DirectoryRollup`] in a single pass over all live entries.
    #[must_use]
    pub fn compute_directory_rollup(&self, volume_id: Option<i64>) -> DirectoryRollup {
        let mut directories: HashMap<String, DirectoryRollupStats> = HashMap::new();

        for volume in self.volumes.values() {
            let Some(vid) = volume.id else {
                continue;
            };
            if volume_id.is_some() && volume_id != Some(vid) {
                continue;
            }
            let key = normalize_directory_key(&volume.mount_point);
            directories.entry(key).or_insert_with(|| DirectoryRollupStats {
                display_path: volume.mount_point.clone(),
                volume_id: vid,
                ..DirectoryRollupStats::default()
            });
        }

        for entry in &self.entries {
            if !entry.alive {
                continue;
            }
            if volume_id.is_some() && volume_id != Some(entry.volume_id) {
                continue;
            }

            let full_path = self.full_path_str(entry);
            if entry.is_directory {
                let dir_key = normalize_directory_key(full_path);
                let stats = directories.entry(dir_key).or_insert_with(|| DirectoryRollupStats {
                    display_path: full_path.to_string(),
                    volume_id: entry.volume_id,
                    ..DirectoryRollupStats::default()
                });
                if stats.display_path.is_empty() {
                    stats.display_path = full_path.to_string();
                }

                let mut ancestor = parent_directory_of(full_path);
                while let Some(parent_path) = ancestor {
                    let parent_key = normalize_directory_key(&parent_path);
                    let parent_stats = directories.entry(parent_key).or_insert_with(|| DirectoryRollupStats {
                        display_path: parent_path.clone(),
                        volume_id: entry.volume_id,
                        ..DirectoryRollupStats::default()
                    });
                    parent_stats.directory_count += 1;
                    ancestor = parent_directory_of(&parent_path);
                }
            } else {
                let mut ancestor = parent_directory_of(full_path);
                let mut is_immediate_parent = true;
                while let Some(parent_path) = ancestor {
                    let parent_key = normalize_directory_key(&parent_path);
                    let parent_stats = directories.entry(parent_key).or_insert_with(|| DirectoryRollupStats {
                        display_path: parent_path.clone(),
                        volume_id: entry.volume_id,
                        ..DirectoryRollupStats::default()
                    });
                    parent_stats.recursive_bytes = parent_stats.recursive_bytes.saturating_add(entry.size);
                    parent_stats.file_count += 1;
                    if is_immediate_parent {
                        parent_stats.direct_bytes = parent_stats.direct_bytes.saturating_add(entry.size);
                        is_immediate_parent = false;
                    }
                    ancestor = parent_directory_of(&parent_path);
                }
            }
        }

        DirectoryRollup {
            generation: self.generation,
            volume_id,
            directories,
        }
    }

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

    /// List one directory level (or all top-level volumes when `query.path` is `None`),
    /// computing a fresh [`DirectoryRollup`] on demand.
    #[must_use]
    pub fn list_directory(&self, query: &DirectoryListQuery) -> DirectoryListing {
        let rollup = self.compute_directory_rollup(query.volume_id);
        self.list_directory_with_rollup(query, &rollup)
    }

    /// List one directory level using a precomputed [`DirectoryRollup`].
    #[must_use]
    pub fn list_directory_with_rollup(&self, query: &DirectoryListQuery, rollup: &DirectoryRollup) -> DirectoryListing {
        let limit = if query.limit == 0 {
            DEFAULT_DIRECTORY_LIST_LIMIT
        } else {
            query.limit.min(2_000)
        };

        let Some(raw_target) = query.path.as_deref().map(str::trim).filter(|value| !value.is_empty()) else {
            return self.list_root_volumes(query, rollup, limit);
        };

        let target_key = normalize_directory_key(raw_target);
        let current_stats = rollup.directories.get(&target_key);
        let display_current = current_stats.map_or_else(|| raw_target.to_string(), |stats| stats.display_path.clone());
        let total_bytes = current_stats.map_or(0, |stats| stats.recursive_bytes);
        let total_files = current_stats.map_or(0, |stats| stats.file_count);
        let total_directories = current_stats.map_or(0, |stats| stats.directory_count);
        let resolved_volume_id = query
            .volume_id
            .or_else(|| current_stats.map(|stats| stats.volume_id))
            .or_else(|| self.volume_id_for_path(&display_current));

        let mut seen_directories: HashSet<String> = HashSet::new();
        let mut children =
            self.collect_indexed_children(&target_key, query.volume_id, total_bytes, rollup, &mut seen_directories);
        append_virtual_rollup_children(
            &target_key,
            query.volume_id,
            total_bytes,
            rollup,
            &mut seen_directories,
            &mut children,
        );

        sort_directory_nodes(&mut children, query.sort_by, query.sort_dir);
        let total_children = children.len();
        children.truncate(limit);

        DirectoryListing {
            parent_path: parent_directory_of(&display_current),
            breadcrumbs: build_breadcrumbs(&display_current),
            current_path: Some(display_current),
            volume_id: resolved_volume_id,
            total_bytes,
            total_files,
            total_directories,
            children,
            total_children,
        }
    }

    /// Collect direct indexed file and directory children under `target_key`.
    fn collect_indexed_children(
        &self,
        target_key: &str,
        volume_id: Option<i64>,
        parent_total_bytes: u64,
        rollup: &DirectoryRollup,
        seen_directories: &mut HashSet<String>,
    ) -> Vec<DirectoryNode> {
        let mut children = Vec::new();
        for entry in &self.entries {
            if !entry.alive {
                continue;
            }
            if volume_id.is_some() && volume_id != Some(entry.volume_id) {
                continue;
            }
            let full_path = self.full_path_str(entry);
            let Some(parent) = parent_directory_of(full_path) else {
                continue;
            };
            if normalize_directory_key(&parent) != target_key {
                continue;
            }

            if entry.is_directory {
                let child_key = normalize_directory_key(full_path);
                if !seen_directories.insert(child_key.clone()) {
                    continue;
                }
                let child_stats = rollup.directories.get(&child_key);
                let recursive_bytes = child_stats.map_or(0, |stats| stats.recursive_bytes);
                children.push(DirectoryNode {
                    name: self.name_str(entry).to_string(),
                    full_path: full_path.to_string(),
                    volume_id: entry.volume_id,
                    is_directory: true,
                    size: recursive_bytes,
                    direct_bytes: child_stats.map_or(0, |stats| stats.direct_bytes),
                    file_count: child_stats.map_or(0, |stats| stats.file_count),
                    directory_count: child_stats.map_or(0, |stats| stats.directory_count),
                    modified_unix: entry.modified_time,
                    share_bps: compute_share_bps(recursive_bytes, parent_total_bytes),
                });
            } else {
                children.push(DirectoryNode {
                    name: self.name_str(entry).to_string(),
                    full_path: full_path.to_string(),
                    volume_id: entry.volume_id,
                    is_directory: false,
                    size: entry.size,
                    direct_bytes: entry.size,
                    file_count: 1,
                    directory_count: 0,
                    modified_unix: entry.modified_time,
                    share_bps: compute_share_bps(entry.size, parent_total_bytes),
                });
            }
        }
        children
    }

    /// List all indexed top-level volumes with their rolled-up sizes.
    fn list_root_volumes(
        &self,
        query: &DirectoryListQuery,
        rollup: &DirectoryRollup,
        limit: usize,
    ) -> DirectoryListing {
        let mut children: Vec<DirectoryNode> = Vec::new();
        let mut total_bytes = 0u64;
        let mut total_files = 0u64;
        let mut total_directories = 0u64;

        let mut seen_mount_keys: HashSet<String> = HashSet::new();
        for volume in self.get_all_volumes() {
            let Some(vid) = volume.id else {
                continue;
            };
            if query.volume_id.is_some() && query.volume_id != Some(vid) {
                continue;
            }
            let key = normalize_directory_key(&volume.mount_point);
            seen_mount_keys.insert(key.clone());
            let stats = rollup.directories.get(&key);
            let vol_bytes = stats.map_or(0, |item| item.recursive_bytes);
            let vol_direct = stats.map_or(0, |item| item.direct_bytes);
            let vol_files = stats.map_or(0, |item| item.file_count);
            let vol_dirs = stats.map_or(0, |item| item.directory_count);

            total_bytes = total_bytes.saturating_add(vol_bytes);
            total_files = total_files.saturating_add(vol_files);
            total_directories = total_directories.saturating_add(vol_dirs);

            let label = match volume.label.as_deref().filter(|value| !value.trim().is_empty()) {
                Some(volume_label) => format!("{} ({volume_label})", volume.mount_point),
                None => volume.mount_point.clone(),
            };

            children.push(DirectoryNode {
                name: label,
                full_path: volume.mount_point,
                volume_id: vid,
                is_directory: true,
                size: vol_bytes,
                direct_bytes: vol_direct,
                file_count: vol_files,
                directory_count: vol_dirs,
                modified_unix: None,
                share_bps: 0,
            });
        }

        // Fall back to top-level rollup roots if entries exist without matching volume mount records.
        if children.is_empty() {
            for (key, stats) in &rollup.directories {
                if parent_directory_of(&stats.display_path).is_some() || seen_mount_keys.contains(key) {
                    continue;
                }
                total_bytes = total_bytes.saturating_add(stats.recursive_bytes);
                total_files = total_files.saturating_add(stats.file_count);
                total_directories = total_directories.saturating_add(stats.directory_count);
                children.push(DirectoryNode {
                    name: stats.display_path.clone(),
                    full_path: stats.display_path.clone(),
                    volume_id: stats.volume_id,
                    is_directory: true,
                    size: stats.recursive_bytes,
                    direct_bytes: stats.direct_bytes,
                    file_count: stats.file_count,
                    directory_count: stats.directory_count,
                    modified_unix: None,
                    share_bps: 0,
                });
            }
        }

        for child in &mut children {
            child.share_bps = compute_share_bps(child.size, total_bytes);
        }

        sort_directory_nodes(&mut children, query.sort_by, query.sort_dir);
        let total_children = children.len();
        children.truncate(limit);

        DirectoryListing {
            current_path: None,
            volume_id: query.volume_id,
            parent_path: None,
            breadcrumbs: Vec::new(),
            total_bytes,
            total_files,
            total_directories,
            children,
            total_children,
        }
    }

    /// Check all non-text filters on a single [`CompactEntry`].
    fn matches_structural_filters(
        &self,
        entry: &CompactEntry,
        filter: &WebSearchFilter,
        normalized_prefix: Option<&str>,
        normalized_extensions: &HashSet<String>,
        category_filter: Option<FileCategory>,
    ) -> bool {
        match filter.kind {
            EntryKindFilter::All => {}
            EntryKindFilter::Files => {
                if entry.is_directory {
                    return false;
                }
            }
            EntryKindFilter::Directories => {
                if !entry.is_directory {
                    return false;
                }
            }
        }

        if let Some(target_volume) = filter.volume_id
            && entry.volume_id != target_volume
        {
            return false;
        }

        if let Some(prefix) = normalized_prefix
            && !path_has_prefix_boundary(self.lower_full_path_str(entry), prefix)
        {
            return false;
        }

        if !normalized_extensions.is_empty() || category_filter.is_some() {
            if entry.is_directory {
                return false;
            }
            let ext = extract_extension_lower(self.lower_name_str(entry));
            if !normalized_extensions.is_empty() && !normalized_extensions.contains(&ext) {
                return false;
            }
            if let Some(expected_category) = category_filter
                && classify_extension(&ext) != expected_category
            {
                return false;
            }
        }

        if let Some(min_size) = filter.min_size
            && (entry.is_directory || entry.size < min_size)
        {
            return false;
        }
        if let Some(max_size) = filter.max_size
            && (entry.is_directory || entry.size > max_size)
        {
            return false;
        }

        if let Some(after_unix) = filter.modified_after_unix {
            let Some(modified) = entry.modified_time else {
                return false;
            };
            if modified < after_unix {
                return false;
            }
        }
        if let Some(before_unix) = filter.modified_before_unix {
            let Some(modified) = entry.modified_time else {
                return false;
            };
            if modified > before_unix {
                return false;
            }
        }

        true
    }

    /// Compare two entry slots according to the requested [`WebSortField`] and [`WebSortDirection`].
    fn compare_slots(
        &self,
        left_slot: usize,
        right_slot: usize,
        sort_by: WebSortField,
        sort_dir: WebSortDirection,
    ) -> Ordering {
        let (Some(left), Some(right)) = (self.entries.get(left_slot), self.entries.get(right_slot)) else {
            return left_slot.cmp(&right_slot);
        };

        let ordering = match sort_by {
            WebSortField::Name => self
                .lower_name_str(left)
                .cmp(self.lower_name_str(right))
                .then_with(|| self.lower_full_path_str(left).cmp(self.lower_full_path_str(right))),
            WebSortField::Size => left
                .size
                .cmp(&right.size)
                .then_with(|| self.lower_name_str(left).cmp(self.lower_name_str(right))),
            WebSortField::Modified => left
                .modified_time
                .cmp(&right.modified_time)
                .then_with(|| self.lower_name_str(left).cmp(self.lower_name_str(right))),
            WebSortField::Path => self.lower_full_path_str(left).cmp(self.lower_full_path_str(right)),
            WebSortField::Extension => {
                let left_ext = extract_extension_lower(self.lower_name_str(left));
                let right_ext = extract_extension_lower(self.lower_name_str(right));
                left_ext
                    .cmp(&right_ext)
                    .then_with(|| self.lower_name_str(left).cmp(self.lower_name_str(right)))
            }
        };

        match sort_dir {
            WebSortDirection::Asc => ordering,
            WebSortDirection::Desc => ordering.reverse(),
        }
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

/// Append intermediate rollup directories whose parent matches `target_key`
/// when no explicit directory entry was indexed for them.
fn append_virtual_rollup_children(
    target_key: &str,
    volume_id: Option<i64>,
    parent_total_bytes: u64,
    rollup: &DirectoryRollup,
    seen_directories: &mut HashSet<String>,
    children: &mut Vec<DirectoryNode>,
) {
    for (dir_key, stats) in &rollup.directories {
        if dir_key == target_key || seen_directories.contains(dir_key) {
            continue;
        }
        if volume_id.is_some() && volume_id != Some(stats.volume_id) {
            continue;
        }
        let Some(parent) = parent_directory_of(&stats.display_path) else {
            continue;
        };
        if normalize_directory_key(&parent) != target_key {
            continue;
        }
        seen_directories.insert(dir_key.clone());
        children.push(DirectoryNode {
            name: display_name_for_path(&stats.display_path),
            full_path: stats.display_path.clone(),
            volume_id: stats.volume_id,
            is_directory: true,
            size: stats.recursive_bytes,
            direct_bytes: stats.direct_bytes,
            file_count: stats.file_count,
            directory_count: stats.directory_count,
            modified_unix: None,
            share_bps: compute_share_bps(stats.recursive_bytes, parent_total_bytes),
        });
    }
}

/// Split a query string into whitespace-delimited terms, honoring `"quoted phrases"`.
fn tokenize_query(query: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for ch in query.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                if !in_quotes && !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Normalize a path prefix for case-insensitive component boundary checks.
fn normalize_prefix_for_match(prefix: &str) -> String {
    let lower = prefix.to_lowercase();
    if lower == "/" {
        return lower;
    }
    if crate::scope::is_unix_path_key(&lower) {
        let trimmed = lower.trim_end_matches('/');
        if trimmed.is_empty() {
            return "/".to_string();
        }
        return trimmed.to_string();
    }
    let trimmed = lower.trim_end_matches(['\\', '/']);
    if matches!(trimmed.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic()) {
        return format!("{trimmed}\\");
    }
    trimmed.to_string()
}

/// Return whether `lower_path` equals or lies beneath `lower_prefix` on a path separator boundary.
fn path_has_prefix_boundary(lower_path: &str, lower_prefix: &str) -> bool {
    if lower_prefix == "/" {
        return lower_path.starts_with('/');
    }
    if crate::scope::is_unix_path_key(lower_prefix) {
        if lower_path == lower_prefix {
            return true;
        }
        return lower_path
            .strip_prefix(lower_prefix)
            .is_some_and(|rest| rest.starts_with('/'));
    }
    if let Some(stem) = lower_prefix.strip_suffix('\\') {
        let alternate = format!("{stem}/");
        return lower_path.starts_with(lower_prefix) || lower_path.starts_with(&alternate);
    }
    if let Some(stem) = lower_prefix.strip_suffix('/') {
        let alternate = format!("{stem}\\");
        return lower_path.starts_with(lower_prefix) || lower_path.starts_with(&alternate);
    }
    if lower_path == lower_prefix {
        return true;
    }
    lower_path
        .strip_prefix(lower_prefix)
        .is_some_and(|rest| rest.starts_with('\\') || rest.starts_with('/'))
}

/// Sort [`DirectoryNode`] items according to `sort_by` and `sort_dir`.
fn sort_directory_nodes(nodes: &mut [DirectoryNode], sort_by: WebSortField, sort_dir: WebSortDirection) {
    nodes.sort_by(|left, right| {
        let ordering = match sort_by {
            WebSortField::Name => left
                .name
                .to_lowercase()
                .cmp(&right.name.to_lowercase())
                .then_with(|| left.full_path.cmp(&right.full_path)),
            WebSortField::Size => left
                .size
                .cmp(&right.size)
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase())),
            WebSortField::Modified => left
                .modified_unix
                .cmp(&right.modified_unix)
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase())),
            WebSortField::Path => left.full_path.to_lowercase().cmp(&right.full_path.to_lowercase()),
            WebSortField::Extension => extract_extension_lower(&left.name)
                .cmp(&extract_extension_lower(&right.name))
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase())),
        };
        match sort_dir {
            WebSortDirection::Asc => ordering,
            WebSortDirection::Desc => ordering.reverse(),
        }
    });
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

/// Extract a concise display name from a directory path.
fn display_name_for_path(path: &str) -> String {
    if crate::scope::is_unix_path_key(path) {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            return "/".to_string();
        }
        return trimmed
            .rsplit('/')
            .next()
            .filter(|segment| !segment.is_empty())
            .unwrap_or(path)
            .to_string();
    }
    let trimmed = path.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return "/".to_string();
    }
    trimmed
        .rsplit(['\\', '/'])
        .next()
        .filter(|segment| !segment.is_empty())
        .unwrap_or(path)
        .to_string()
}

#[cfg(test)]
mod test_memory_index_web {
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
    fn bumps_generation_on_mutations_only() {
        let mut index = MemoryIndex::new();
        let initial = index.generation();
        index.upsert_file(&make_entry(1, r"C:\a.txt", "a.txt", 10, false, 100));
        let after_insert = index.generation();
        assert!(after_insert > initial);

        assert!(!index.delete_file_by_path(r"C:\nonexistent.txt"));
        assert_eq!(index.generation(), after_insert);

        assert!(index.delete_file_by_path(r"C:\a.txt"));
        assert!(index.generation() > after_insert);
    }

    #[test]
    fn filtered_search_supports_dot_expansion_facets_sorting_and_pagination() {
        let index = sample_index();

        // Dot expansion finds both "The.Matrix.1999.mkv" and "The Matrix 1999.mp4".
        let page = index
            .search_filtered(&WebSearchFilter {
                query: "the.matrix".to_string(),
                expand_dots: true,
                sort_by: WebSortField::Size,
                sort_dir: WebSortDirection::Desc,
                ..WebSearchFilter::default()
            })
            .unwrap();
        assert_eq!(page.total_matches, 2);
        assert_eq!(page.total_matched_bytes, 5_500_000_000);
        assert_eq!(page.entries[0].name, "The.Matrix.1999.mkv");
        assert_eq!(page.entries[1].name, "The Matrix 1999.mp4");

        // Pagination slices cleanly while preserving total counts.
        let second_page = index
            .search_filtered(&WebSearchFilter {
                query: "the.matrix".to_string(),
                expand_dots: true,
                sort_by: WebSortField::Size,
                sort_dir: WebSortDirection::Desc,
                page: 1,
                page_size: 1,
                ..WebSearchFilter::default()
            })
            .unwrap();
        assert_eq!(second_page.total_matches, 2);
        assert_eq!(second_page.entries.len(), 1);
        assert_eq!(second_page.entries[0].name, "The Matrix 1999.mp4");

        // Extension + volume filtering narrows down accurately.
        let rust_files = index
            .search_filtered(&WebSearchFilter {
                extensions: vec!["rs".to_string()],
                volume_id: Some(2),
                kind: EntryKindFilter::Files,
                ..WebSearchFilter::default()
            })
            .unwrap();
        assert_eq!(rust_files.total_matches, 2);
        assert_eq!(rust_files.total_matched_bytes, 22_000);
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

    #[test]
    fn directory_rollup_and_drill_down_include_virtual_intermediate_directories() {
        let index = sample_index();
        let rollup = index.compute_directory_rollup(None);

        // Root view lists both volumes sorted by descending size.
        let root_listing = index.list_directory_with_rollup(&DirectoryListQuery::default(), &rollup);
        assert_eq!(root_listing.children.len(), 2);
        assert_eq!(root_listing.children[0].full_path, r"C:\");
        assert_eq!(root_listing.children[0].size, 5_500_064_000);
        assert_eq!(root_listing.children[1].full_path, r"D:\");
        assert_eq!(root_listing.children[1].size, 22_000);

        // Drilling into D:\Code finds both main.rs and the virtual "backup" directory.
        let code_listing = index.list_directory_with_rollup(
            &DirectoryListQuery {
                path: Some(r"D:\Code".to_string()),
                ..DirectoryListQuery::default()
            },
            &rollup,
        );
        assert_eq!(code_listing.total_bytes, 22_000);
        assert_eq!(code_listing.parent_path.as_deref(), Some(r"D:\"));
        assert_eq!(code_listing.children.len(), 2);
        assert_eq!(code_listing.children[0].name, "main.rs");
        assert_eq!(code_listing.children[1].name, "backup");
        assert!(code_listing.children[1].is_directory);
        assert_eq!(code_listing.children[1].size, 10_000);
    }

    #[test]
    fn prefix_normalization_and_boundary_matching_handle_unix_and_windows_roots() {
        assert_eq!(normalize_prefix_for_match("/"), "/");
        assert_eq!(normalize_prefix_for_match("///"), "/");
        assert_eq!(normalize_prefix_for_match("/Media/Movies/"), "/media/movies");
        assert_eq!(normalize_prefix_for_match("C:"), r"c:\");
        assert_eq!(normalize_prefix_for_match(r"C:\Media\"), r"c:\media");

        assert!(path_has_prefix_boundary("/media/a.mkv", "/"));
        assert!(!path_has_prefix_boundary(r"c:\media\a.mkv", "/"));
        assert!(path_has_prefix_boundary("/media", "/media"));
        assert!(path_has_prefix_boundary("/media/sub/a.mkv", "/media"));
        assert!(!path_has_prefix_boundary("/media2/a.mkv", "/media"));
        assert!(path_has_prefix_boundary(r"c:\media\a.mkv", r"c:\"));
        assert!(path_has_prefix_boundary("c:/media/a.mkv", r"c:\"));
        assert!(path_has_prefix_boundary(r"c:\media\a.mkv", "c:/"));
        assert!(path_has_prefix_boundary(r"c:\media", r"c:\media"));
        assert!(!path_has_prefix_boundary(r"c:\media2\a.mkv", r"c:\media"));

        assert_eq!(display_name_for_path("/"), "/");
        assert_eq!(display_name_for_path("/media/movies"), "movies");
        assert_eq!(display_name_for_path(r"C:\"), "C:");
        assert_eq!(display_name_for_path(r"C:\Media"), "Media");
    }
}

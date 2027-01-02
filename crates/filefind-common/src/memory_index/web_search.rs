//! Filtered, sorted, paginated web search queries on [`MemoryIndex`].

use std::cmp::Ordering;
use std::collections::HashSet;
use std::time::Instant;

use anyhow::Result;
use rayon::prelude::*;

use super::rollup::extension_slice;
use super::{CompactEntry, MemoryIndex};
use crate::database::search::{CompiledNeedle, compile_regex, glob_matches, lowercase_for_search};
use crate::web_query::{
    EntryKindFilter, FileCategory, MAX_WEB_PAGE_SIZE, SearchMode, WebSearchFilter, WebSearchPage, WebSortDirection,
    WebSortField, classify_extension, expand_dot_patterns,
};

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
                        lowercase_for_search(pattern)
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
                    lowercase_for_search(pattern)
                };
                Ok(Self::Glob(prepared))
            }
            SearchMode::Regex => Ok(Self::Regex(compile_regex(pattern, case_sensitive)?)),
            SearchMode::ExactName => {
                let prepared = if case_sensitive {
                    pattern.to_string()
                } else {
                    lowercase_for_search(pattern)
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
    /// A category name that is not a known category matches nothing.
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
            .map(|ext| lowercase_for_search(ext.trim().trim_start_matches('.')))
            .filter(|ext| !ext.is_empty())
            .collect();

        let category_name = filter.category.as_deref().filter(|name| !name.trim().is_empty());
        let category_filter = category_name.and_then(FileCategory::parse);
        if category_name.is_some() && category_filter.is_none() {
            return Ok(WebSearchPage {
                entries: Vec::new(),
                total_matches: 0,
                total_matched_bytes: 0,
                page: filter.page,
                page_size,
                duration_ms: 0,
            });
        }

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
            && !self.has_path_prefix(entry, prefix)
        {
            return false;
        }

        if !normalized_extensions.is_empty() || category_filter.is_some() {
            if entry.is_directory {
                return false;
            }
            let ext = extension_slice(self.lower_name_str(entry));
            if !normalized_extensions.is_empty() && !normalized_extensions.contains(ext) {
                return false;
            }
            if let Some(expected_category) = category_filter
                && classify_extension(ext) != expected_category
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

    /// Return whether `entry` is the normalized `prefix` or lies below it.
    ///
    /// A Unix path is compared with its letter case, as the directory explorer does, and a Windows path without.
    fn has_path_prefix(&self, entry: &CompactEntry, prefix: &str) -> bool {
        let path = if crate::scope::is_unix_path_key(prefix) {
            self.full_path_str(entry)
        } else {
            self.lower_full_path_str(entry)
        };
        path_has_prefix_boundary(path, prefix)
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
            WebSortField::Name => self.lower_name_str(left).cmp(self.lower_name_str(right)),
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
                let left_ext = extension_slice(self.lower_name_str(left));
                let right_ext = extension_slice(self.lower_name_str(right));
                left_ext
                    .cmp(right_ext)
                    .then_with(|| self.lower_name_str(left).cmp(self.lower_name_str(right)))
            }
        }
        .then_with(|| self.lower_full_path_str(left).cmp(self.lower_full_path_str(right)))
        .then_with(|| self.full_path_str(left).cmp(self.full_path_str(right)))
        .then_with(|| left_slot.cmp(&right_slot));

        match sort_dir {
            WebSortDirection::Asc => ordering,
            WebSortDirection::Desc => ordering.reverse(),
        }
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

/// Normalize a path prefix for component boundary checks, a Windows prefix in lowercase.
fn normalize_prefix_for_match(prefix: &str) -> String {
    if crate::scope::is_unix_path_key(prefix) {
        let trimmed = prefix.trim_end_matches('/');
        if trimmed.is_empty() {
            return "/".to_string();
        }
        return trimmed.to_string();
    }
    let lower = lowercase_for_search(prefix);
    let trimmed = lower.trim_end_matches(['\\', '/']);
    if matches!(trimmed.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic()) {
        return format!("{trimmed}\\");
    }
    trimmed.to_string()
}

/// Return whether `path` equals or lies beneath `prefix` on a path separator boundary.
///
/// Both are in lowercase for a Windows prefix, and keep their letter case for a Unix one.
fn path_has_prefix_boundary(path: &str, prefix: &str) -> bool {
    if prefix == "/" {
        return path.starts_with('/');
    }
    if crate::scope::is_unix_path_key(prefix) {
        if path == prefix {
            return true;
        }
        return path.strip_prefix(prefix).is_some_and(|rest| rest.starts_with('/'));
    }
    if let Some(stem) = prefix.strip_suffix('\\') {
        return path
            .strip_prefix(stem)
            .is_some_and(|rest| rest.starts_with('\\') || rest.starts_with('/'));
    }
    if let Some(stem) = prefix.strip_suffix('/') {
        return path
            .strip_prefix(stem)
            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'));
    }
    if path == prefix {
        return true;
    }
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with('\\') || rest.starts_with('/'))
}

#[cfg(test)]
mod test_memory_index_web_search {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    const SECONDS_PER_DAY: i64 = 86_400;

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

    #[test]
    fn extensions_with_non_ascii_letters_match_in_any_letter_case() {
        let mut index = sample_index();
        index.upsert_files(&[
            make_entry(1, r"C:\a.ÄÖ", "a.ÄÖ", 10, false, 0),
            make_entry(1, r"C:\b.äö", "b.äö", 20, false, 0),
        ]);

        let analytics = index.compute_analytics(None, 0);
        let rows: Vec<(&str, u64, u64)> = analytics
            .top_extensions_by_size
            .iter()
            .filter(|row| !row.extension.is_ascii())
            .map(|row| (row.extension.as_str(), row.file_count, row.total_bytes))
            .collect();
        assert_eq!(rows, [("äö", 2, 30)]);

        for extension in ["äö", "ÄÖ", ".Äö"] {
            let page = index
                .search_filtered(&WebSearchFilter {
                    extensions: vec![extension.to_string()],
                    ..WebSearchFilter::default()
                })
                .unwrap();
            assert_eq!(page.total_matches, 2, "{extension}");
        }
    }

    #[test]
    fn a_path_prefix_keeps_its_letter_case_only_on_unix_paths() {
        let mut index = sample_index();
        index.upsert_files(&[
            make_entry(1, "/r/A/A.txt", "A.txt", 10, false, 0),
            make_entry(1, "/r/a/a.txt", "a.txt", 20, false, 0),
        ]);
        let paths = |prefix: &str| -> Vec<String> {
            index
                .search_filtered(&WebSearchFilter {
                    path_prefix: Some(prefix.to_string()),
                    sort_by: WebSortField::Path,
                    sort_dir: WebSortDirection::Asc,
                    ..WebSearchFilter::default()
                })
                .unwrap()
                .entries
                .into_iter()
                .map(|entry| entry.full_path)
                .collect()
        };

        assert_eq!(paths("/r/A"), ["/r/A/A.txt"]);
        assert_eq!(paths("/r/a/"), ["/r/a/a.txt"]);
        assert_eq!(paths("/r").len(), 2);
        assert_eq!(paths("/").len(), 2);
        assert_eq!(paths("/R"), Vec::<String>::new());
        let movies = paths(r"C:\Movies");
        assert!(movies.len() > 1);
        assert_eq!(paths(r"c:\MOVIES"), movies);
    }

    #[test]
    fn an_unknown_category_matches_nothing() {
        let index = sample_index();
        let search = |category: &str| {
            index
                .search_filtered(&WebSearchFilter {
                    category: Some(category.to_string()),
                    ..WebSearchFilter::default()
                })
                .unwrap()
        };

        let unknown = search("videos");
        assert_eq!((unknown.total_matches, unknown.total_matched_bytes), (0, 0));
        assert_eq!(unknown.entries, Vec::<FileEntry>::new());
        assert!(search("video").total_matches > 0);
        assert!(search("").total_matches > search("video").total_matches);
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
    fn prefix_normalization_and_boundary_matching_handle_unix_and_windows_roots() {
        assert_eq!(normalize_prefix_for_match("/"), "/");
        assert_eq!(normalize_prefix_for_match("///"), "/");
        assert_eq!(normalize_prefix_for_match("/Media/Movies/"), "/Media/Movies");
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
    }

    #[test]
    fn paginated_search_partitions_equal_keys_in_total_order_without_gaps_or_duplicates() {
        let mut db = crate::Database::open_in_memory().unwrap();
        let volume_id = db
            .upsert_volume(&IndexedVolume::new("UNIX".into(), "/".into(), VolumeType::Local))
            .unwrap();

        let mut entries = Vec::with_capacity(252);
        for index in 0..250_usize {
            let mut entry = FileEntry::new(
                volume_id,
                "cover.jpg".to_string(),
                format!("/r/dir_{index:03}/cover.jpg"),
                false,
            );
            entry.size = 4_096;
            entries.push(entry);
        }
        // Also include paths differing only by case.
        for path in ["/r/Case/cover.jpg", "/r/case/cover.jpg"] {
            let mut entry = FileEntry::new(volume_id, "cover.jpg".to_string(), path.to_string(), false);
            entry.size = 4_096;
            entries.push(entry);
        }
        db.insert_files_batch(&entries).unwrap();
        let index = MemoryIndex::load_from_database(&db).unwrap();

        for sort_by in [
            WebSortField::Name,
            WebSortField::Size,
            WebSortField::Modified,
            WebSortField::Path,
            WebSortField::Extension,
        ] {
            for sort_dir in [WebSortDirection::Asc, WebSortDirection::Desc] {
                let full = index
                    .search_filtered(&WebSearchFilter {
                        sort_by,
                        sort_dir,
                        page: 0,
                        page_size: 300,
                        ..WebSearchFilter::default()
                    })
                    .unwrap();
                assert_eq!(full.entries.len(), 252);
                let full_paths: Vec<String> = full.entries.into_iter().map(|entry| entry.full_path).collect();

                let mut paged_paths = Vec::with_capacity(252);
                for page in 0..6 {
                    let result = index
                        .search_filtered(&WebSearchFilter {
                            sort_by,
                            sort_dir,
                            page,
                            page_size: 50,
                            ..WebSearchFilter::default()
                        })
                        .unwrap();
                    paged_paths.extend(result.entries.into_iter().map(|entry| entry.full_path));
                }
                assert_eq!(
                    paged_paths, full_paths,
                    "paginated concatenation must equal full sorted order for {sort_by:?} {sort_dir:?}"
                );
            }
        }
    }
}

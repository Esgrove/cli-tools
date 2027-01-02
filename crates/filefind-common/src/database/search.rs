//! Index searches by name, exact name, glob, regex, and path.
//!
//! Every search returns at most `limit` file entries,
//! and the multi-pattern searches return only entries that match every pattern.
//! Shared pattern matchers (`CompiledNeedle`, `glob_matches`, and regex builders)
//! are also reused by [`crate::MemoryIndex`] so in-memory and direct database searches stay identical.

use anyhow::{Context, Result};
use cli_tools_common::simd::{ByteSet, contains_byte_in, find_byte_in};
use redb::{ReadableDatabase, ReadableTable};
use regex::{Regex, RegexBuilder};

use super::Database;
use super::schema::{FILES_TABLE, StoredFile};
use crate::types::FileEntry;

/// Precomputed byte needle paired with a SIMD [`ByteSet`] for its leading byte.
#[derive(Debug, Clone)]
pub struct CompiledNeedle {
    /// Target byte sequence (lowercased up front for case-insensitive matching).
    bytes: Vec<u8>,
    /// Precomputed SIMD set containing `bytes[0]`, or empty when `bytes` is empty.
    first_byte: ByteSet,
}

/// The matches of a name search, cut down to the best `limit` in `(name, full_path)` order as they arrive.
///
/// A match becomes a [`FileEntry`] only when it sorts before the worst match kept so far,
/// so a pattern that matches most of the index allocates a small multiple of `limit` entries
/// instead of one entry per match.
struct TopNameMatches {
    /// Most entries the search returns.
    limit: usize,
    /// The kept entries. After a compaction the first `limit` are the best seen,
    /// with the worst of them in the last of those positions.
    entries: Vec<FileEntry>,
    /// Whether a compaction has run, which makes the entry at `limit - 1` the cutoff for new matches.
    compacted: bool,
}

impl CompiledNeedle {
    /// Compile a substring pattern with optional case folding.
    #[must_use]
    pub(crate) fn new(pattern: &str, case_sensitive: bool) -> Self {
        let bytes = if case_sensitive {
            pattern.as_bytes().to_vec()
        } else {
            lowercase_for_search(pattern).into_bytes()
        };
        let first_byte = bytes
            .first()
            .map_or_else(|| ByteSet::new(&[]), |&byte| ByteSet::new(&[byte]));
        Self { bytes, first_byte }
    }

    /// Return whether `haystack` contains this compiled byte sequence.
    #[must_use]
    pub(crate) fn matches_bytes(&self, haystack: &[u8]) -> bool {
        let needle = self.bytes.as_slice();
        if needle.is_empty() {
            return true;
        }
        let needle_len = needle.len();
        if needle_len > haystack.len() {
            return false;
        }
        if needle_len == 1 {
            return contains_byte_in(haystack, &self.first_byte);
        }

        let last_index = needle_len - 1;
        let Some(&last_byte) = needle.last() else {
            return true;
        };
        let middle_needle = needle.get(1..last_index).unwrap_or_default();
        let max_start = haystack.len() - needle_len;
        let mut offset = 0;

        while offset <= max_start {
            let Some(window) = haystack.get(offset..=max_start) else {
                return false;
            };
            let Some(relative) = find_byte_in(window, &self.first_byte) else {
                return false;
            };
            let candidate = offset + relative;
            if haystack.get(candidate + last_index).copied() == Some(last_byte)
                && haystack.get(candidate + 1..candidate + last_index) == Some(middle_needle)
            {
                return true;
            }
            offset = candidate + 1;
        }
        false
    }

    /// Return whether `text` matches this needle, lowercasing `text` only when case-insensitive.
    #[must_use]
    pub(crate) fn matches_str(&self, text: &str, case_sensitive: bool) -> bool {
        if self.bytes.is_empty() {
            return true;
        }
        if case_sensitive {
            self.matches_bytes(text.as_bytes())
        } else if text.is_ascii() {
            let lowered: Vec<u8> = text.bytes().map(|byte| byte.to_ascii_lowercase()).collect();
            self.matches_bytes(&lowered)
        } else {
            self.matches_bytes(lowercase_for_search(text).as_bytes())
        }
    }
}

impl TopNameMatches {
    /// Create an empty set that keeps at most `limit` matches.
    const fn new(limit: usize) -> Self {
        Self {
            limit,
            entries: Vec::new(),
            compacted: false,
        }
    }

    /// Offer the matching row `stored` at `full_path`, keeping it when it can still be among the best `limit`.
    fn offer(&mut self, stored: StoredFile, full_path: &str) {
        let Some(worst_position) = self.limit.checked_sub(1) else {
            return;
        };
        if self.compacted
            && let Some(worst) = self.entries.get(worst_position)
            && (stored.name.as_str(), full_path) >= (worst.name.as_str(), worst.full_path.as_str())
        {
            return;
        }
        self.entries.push(stored.into_entry(full_path.to_string()));
        if self.entries.len() >= self.limit.saturating_mul(2) {
            // The best `limit` entries move to the front, with the worst of them at `worst_position`.
            self.entries.select_nth_unstable_by(worst_position, compare_by_name);
            self.entries.truncate(self.limit);
            self.compacted = true;
        }
    }

    /// Return the kept matches sorted by `(name, full_path)`, at most `limit` of them.
    fn into_sorted(mut self) -> Vec<FileEntry> {
        sort_and_truncate_by_name(&mut self.entries, self.limit);
        self.entries
    }
}

impl Database {
    /// Search for files by name pattern (case-insensitive).
    ///
    /// Special wildcard characters (`%`, `_`, and `\`) are matched literally.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_name(&self, pattern: &str, limit: usize) -> Result<Vec<FileEntry>> {
        self.search_by_name_with_case(pattern, false, limit)
    }

    /// Search for files by name substring with configurable case sensitivity.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_name_with_case(
        &self,
        pattern: &str,
        case_sensitive: bool,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let needle = CompiledNeedle::new(pattern, case_sensitive);
        self.scan_name_matches(limit, |name| needle.matches_str(name, case_sensitive))
    }

    /// Search for files matching ALL patterns (AND mode, case-insensitive).
    ///
    /// Returns files where the name contains all of the given patterns.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_names_all(&self, patterns: &[String], limit: usize) -> Result<Vec<FileEntry>> {
        self.search_by_names_all_with_case(patterns, false, limit)
    }

    /// Search for files matching ALL patterns (AND mode) with configurable case sensitivity.
    ///
    /// Returns files where the name contains all of the given patterns.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_names_all_with_case(
        &self,
        patterns: &[String],
        case_sensitive: bool,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        if patterns.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let needles: Vec<CompiledNeedle> = patterns
            .iter()
            .map(|pattern| CompiledNeedle::new(pattern, case_sensitive))
            .collect();
        self.scan_name_matches(limit, |name| {
            if case_sensitive {
                let bytes = name.as_bytes();
                needles.iter().all(|needle| needle.matches_bytes(bytes))
            } else if name.is_ascii() {
                let lowered: Vec<u8> = name.bytes().map(|byte| byte.to_ascii_lowercase()).collect();
                needles.iter().all(|needle| needle.matches_bytes(&lowered))
            } else {
                let lowered = lowercase_for_search(name);
                let bytes = lowered.as_bytes();
                needles.iter().all(|needle| needle.matches_bytes(bytes))
            }
        })
    }

    /// Search for files by exact name (case-insensitive).
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_exact_name(&self, name: &str, limit: usize) -> Result<Vec<FileEntry>> {
        self.search_by_exact_name_with_case(name, false, limit)
    }

    /// Search for files by exact name with configurable case sensitivity.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_exact_name_with_case(
        &self,
        name: &str,
        case_sensitive: bool,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let target_lower = (!case_sensitive).then(|| lowercase_for_search(name));
        self.scan_path_ordered_matches(limit, |entry_name, _| {
            if case_sensitive {
                entry_name == name
            } else if entry_name.is_ascii() && name.is_ascii() {
                entry_name.eq_ignore_ascii_case(name)
            } else {
                target_lower
                    .as_deref()
                    .is_some_and(|lower| lowercase_for_search(entry_name) == lower)
            }
        })
    }

    /// Search for files matching a glob pattern (case-insensitive).
    ///
    /// Supports `*` (any sequence of characters) and `?` (any single character).
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_glob(&self, pattern: &str, limit: usize) -> Result<Vec<FileEntry>> {
        self.search_by_glob_with_case(pattern, false, limit)
    }

    /// Search for files matching a glob pattern with configurable case sensitivity.
    ///
    /// Supports `*` (any sequence of characters) and `?` (any single character).
    /// Brackets `[` and `]` are matched literally in both modes.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_glob_with_case(
        &self,
        pattern: &str,
        case_sensitive: bool,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let lowered_pattern = (!case_sensitive).then(|| lowercase_for_search(pattern));
        let target_pattern = lowered_pattern.as_deref().unwrap_or(pattern);
        self.scan_name_matches(limit, |name| {
            if case_sensitive {
                glob_matches(name, target_pattern)
            } else {
                glob_matches(&lowercase_for_search(name), target_pattern)
            }
        })
    }

    /// Search for files matching ALL glob patterns (AND mode, case-insensitive).
    ///
    /// Returns files where the name matches all of the given glob patterns.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_globs_all(&self, patterns: &[String], limit: usize) -> Result<Vec<FileEntry>> {
        self.search_by_globs_all_with_case(patterns, false, limit)
    }

    /// Search for files matching ALL glob patterns (AND mode) with configurable case sensitivity.
    ///
    /// Returns files where the name matches all of the given glob patterns.
    /// Brackets `[` and `]` are matched literally in both modes.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_globs_all_with_case(
        &self,
        patterns: &[String],
        case_sensitive: bool,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        if patterns.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let normalized: Vec<String> = if case_sensitive {
            patterns.to_vec()
        } else {
            patterns.iter().map(|pattern| lowercase_for_search(pattern)).collect()
        };
        self.scan_name_matches(limit, |name| {
            if case_sensitive {
                normalized.iter().all(|pattern| glob_matches(name, pattern))
            } else {
                let lowered = lowercase_for_search(name);
                normalized.iter().all(|pattern| glob_matches(&lowered, pattern))
            }
        })
    }

    /// Search for files matching a regex pattern.
    ///
    /// # Errors
    /// Returns an error if the regex pattern is invalid or the database operation fails.
    pub fn search_by_regex(&self, pattern: &str, case_sensitive: bool, limit: usize) -> Result<Vec<FileEntry>> {
        let regex = compile_regex(pattern, case_sensitive)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.scan_name_matches(limit, |name| regex.is_match(name))
    }

    /// Search for files matching ALL regex patterns (AND mode).
    ///
    /// Returns files where the name matches all of the given regex patterns.
    ///
    /// # Errors
    /// Returns an error if any regex pattern is invalid or the database operation fails.
    pub fn search_by_regexes_all(
        &self,
        patterns: &[String],
        case_sensitive: bool,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        if patterns.is_empty() {
            return Ok(Vec::new());
        }
        let regexes: Vec<Regex> = patterns
            .iter()
            .map(|pattern| compile_regex(pattern, case_sensitive))
            .collect::<Result<Vec<_>>>()?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.scan_name_matches(limit, |name| regexes.iter().all(|regex| regex.is_match(name)))
    }

    /// Search for files by full path pattern (case-insensitive).
    ///
    /// Special wildcard characters (`%`, `_`, and `\`) are matched literally.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_path(&self, pattern: &str, limit: usize) -> Result<Vec<FileEntry>> {
        self.search_by_path_with_case(pattern, false, limit)
    }

    /// Search for files by full path substring with configurable case sensitivity.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_path_with_case(
        &self,
        pattern: &str,
        case_sensitive: bool,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let needle = CompiledNeedle::new(pattern, case_sensitive);
        self.scan_path_ordered_matches(limit, |_, full_path| needle.matches_str(full_path, case_sensitive))
    }

    /// Scan `FILES_TABLE`, filter by `predicate(&entry.name)`, and return the top `limit` entries ordered by `name`.
    fn scan_name_matches(&self, limit: usize, predicate: impl Fn(&str) -> bool) -> Result<Vec<FileEntry>> {
        let read_transaction = self.database.begin_read().context("Failed to begin search read")?;
        let files_table = read_transaction
            .open_table(FILES_TABLE)
            .context("Failed to open files table")?;

        let mut matches = TopNameMatches::new(limit);
        for row in files_table.iter()? {
            let (path_guard, file_guard) = row?;
            let stored = file_guard.value();
            if predicate(&stored.name) {
                matches.offer(stored, path_guard.value());
            }
        }
        Ok(matches.into_sorted())
    }

    /// Scan `FILES_TABLE` in `full_path` order, stopping once `limit` entries match `predicate(name, full_path)`.
    fn scan_path_ordered_matches(
        &self,
        limit: usize,
        predicate: impl Fn(&str, &str) -> bool,
    ) -> Result<Vec<FileEntry>> {
        let read_transaction = self.database.begin_read().context("Failed to begin search read")?;
        let files_table = read_transaction
            .open_table(FILES_TABLE)
            .context("Failed to open files table")?;

        let mut matches = Vec::with_capacity(limit.min(1024));
        for row in files_table.iter()? {
            let (path_guard, file_guard) = row?;
            let full_path = path_guard.value();
            let stored = file_guard.value();
            if predicate(&stored.name, full_path) {
                matches.push(stored.into_entry(full_path.to_string()));
                if matches.len() >= limit {
                    break;
                }
            }
        }
        Ok(matches)
    }
}

/// Compile a regex pattern with optional case-insensitivity.
///
/// # Errors
/// Returns an error if `pattern` is not a valid regular expression.
pub fn compile_regex(pattern: &str, case_sensitive: bool) -> Result<Regex> {
    RegexBuilder::new(pattern)
        .case_insensitive(!case_sensitive)
        .build()
        .with_context(|| format!("Invalid regex pattern: {pattern}"))
}

/// Return `text` in the lowercase form that searches compare.
///
/// Lowercasing gives a capital sigma its final form only at the end of a word,
/// so a name and the part of it that a pattern holds can end up with different ones.
/// The final form is replaced by the plain one, which makes the three spellings equal.
#[must_use]
pub fn lowercase_for_search(text: &str) -> String {
    let lowered = text.to_lowercase();
    if lowered.contains('ς') {
        lowered.replace('ς', "σ")
    } else {
        lowered
    }
}

/// Match `text` against a `*` and `?` glob `pattern` with literal brackets and zero heap allocations.
#[must_use]
pub fn glob_matches(text: &str, pattern: &str) -> bool {
    let mut text_iter = text.chars();
    let mut pattern_iter = pattern.chars();
    let mut star_pattern: Option<std::str::Chars<'_>> = None;
    let mut star_text = text.chars();

    loop {
        let next_pattern = pattern_iter.clone().next();
        let next_text = text_iter.clone().next();

        match (next_pattern, next_text) {
            (Some('*'), _) => {
                pattern_iter.next();
                star_pattern = Some(pattern_iter.clone());
                star_text = text_iter.clone();
            }
            (Some('?'), Some(_)) => {
                pattern_iter.next();
                text_iter.next();
            }
            (Some(pattern_char), Some(text_char)) if pattern_char == text_char => {
                pattern_iter.next();
                text_iter.next();
            }
            (None, None) => return true,
            _ => {
                if let Some(ref saved_pattern) = star_pattern
                    && star_text.next().is_some()
                {
                    pattern_iter = saved_pattern.clone();
                    text_iter = star_text.clone();
                } else {
                    return false;
                }
            }
        }
    }
}

/// Sort `entries` by `(name, full_path)` and truncate to at most `limit` items.
pub fn sort_and_truncate_by_name(entries: &mut Vec<FileEntry>, limit: usize) {
    if limit == 0 {
        entries.clear();
        return;
    }
    if entries.len() > limit {
        entries.select_nth_unstable_by(limit, compare_by_name);
        entries.truncate(limit);
    }
    entries.sort_by(compare_by_name);
}

/// Order two entries by `(name, full_path)`, the order of name search results.
fn compare_by_name(left: &FileEntry, right: &FileEntry) -> std::cmp::Ordering {
    left.name
        .cmp(&right.name)
        .then_with(|| left.full_path.cmp(&right.full_path))
}

#[cfg(test)]
mod test_search_like_escaping {
    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    fn seeded_database(entries: &[(&str, &str)]) -> Database {
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("LIKE-TEST".into(), "/".into(), VolumeType::Local))
            .unwrap();
        for &(name, path) in entries {
            database
                .insert_file(&FileEntry::new(volume_id, name.to_string(), path.to_string(), false))
                .unwrap();
        }
        database
    }

    #[test]
    fn search_by_name_treats_like_wildcards_and_backslashes_literally() {
        let database = seeded_database(&[
            ("report_1.txt", "/files/report_1.txt"),
            ("reportX1.txt", "/files/reportX1.txt"),
            ("100%_done.txt", "/files/100%_done.txt"),
            ("1000_done.txt", "/files/1000_done.txt"),
            (r"a\b.txt", r"/files/a\b.txt"),
            ("ab.txt", "/files/ab.txt"),
        ]);

        let underscore: Vec<String> = database
            .search_by_name("report_1", 10)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(underscore, vec!["report_1.txt"]);

        let percent: Vec<String> = database
            .search_by_name("100%", 10)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(percent, vec!["100%_done.txt"]);

        let backslash: Vec<String> = database
            .search_by_name(r"a\b", 10)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(backslash, vec![r"a\b.txt"]);
    }

    #[test]
    fn search_by_names_all_treats_like_wildcards_literally() {
        let database = seeded_database(&[
            ("my_report_100%.txt", "/files/my_report_100%.txt"),
            ("myXreport_1000.txt", "/files/myXreport_1000.txt"),
            ("my_report_1000.txt", "/files/my_report_1000.txt"),
        ]);

        let results: Vec<String> = database
            .search_by_names_all(&["my_report".to_string(), "100%".to_string()], 10)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(results, vec!["my_report_100%.txt"]);
    }

    #[test]
    fn search_by_path_treats_like_wildcards_literally_and_matches_backslashes() {
        let database = seeded_database(&[
            ("file.txt", "/data/dir_1/file.txt"),
            ("file.txt", "/data/dirX1/file.txt"),
            ("file.txt", "/data/save_50%/file.txt"),
            ("file.txt", "/data/save_500/file.txt"),
            ("doc.txt", r"C:\Users\test\doc.txt"),
            ("doc.txt", r"C:\UsersXtest\doc.txt"),
        ]);

        let underscore: Vec<String> = database
            .search_by_path("dir_1", 10)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        assert_eq!(underscore, vec!["/data/dir_1/file.txt"]);

        let percent: Vec<String> = database
            .search_by_path("50%", 10)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        assert_eq!(percent, vec!["/data/save_50%/file.txt"]);

        let windows_sep: Vec<String> = database
            .search_by_path(r"Users\test", 10)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        assert_eq!(windows_sep, vec![r"C:\Users\test\doc.txt"]);
    }
}

#[cfg(test)]
mod test_case_sensitive_search {
    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    fn seeded_database(paths: &[&str]) -> Database {
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("CASE-TEST".into(), "/".into(), VolumeType::Local))
            .unwrap();
        for path in paths {
            let name = path.rsplit(['/', '\\']).next().unwrap().to_string();
            database
                .insert_file(&FileEntry::new(volume_id, name, (*path).to_string(), false))
                .unwrap();
        }
        database
    }

    fn names(entries: Vec<FileEntry>) -> Vec<String> {
        entries.into_iter().map(|entry| entry.name).collect()
    }

    #[test]
    fn search_by_name_with_case_respects_case_limit_and_special_characters() {
        let database = seeded_database(&[
            "/a/README.md",
            "/b/readme.md",
            "/c/Readme_1.md",
            "/d/a_README_2.md",
            "/e/README[2026].md",
            "/f/README2.md",
            "/g/README_100%.md",
        ]);

        assert_eq!(
            names(database.search_by_name_with_case("README", true, 10).unwrap()),
            vec![
                "README.md",
                "README2.md",
                "README[2026].md",
                "README_100%.md",
                "a_README_2.md"
            ]
        );
        assert_eq!(
            names(database.search_by_name_with_case("readme", true, 10).unwrap()),
            vec!["readme.md"]
        );
        // Limit applies after case filtering, even when lowercase entries sort earlier or later.
        assert_eq!(
            names(database.search_by_name_with_case("readme", true, 1).unwrap()),
            vec!["readme.md"]
        );
        // Brackets and LIKE wildcards remain literal in case-sensitive name search.
        assert_eq!(
            names(database.search_by_name_with_case("[2026]", true, 10).unwrap()),
            vec!["README[2026].md"]
        );
        assert_eq!(
            names(database.search_by_name_with_case("100%", true, 10).unwrap()),
            vec!["README_100%.md"]
        );
    }

    #[test]
    fn search_by_names_all_with_case_matches_all_patterns_with_case() {
        let database = seeded_database(&[
            "/a/Report_FINAL.pdf",
            "/b/report_FINAL.pdf",
            "/c/Report_final.pdf",
            "/d/Report_FINAL_2.pdf",
        ]);

        let patterns = vec!["Report".to_string(), "FINAL".to_string()];
        assert_eq!(
            names(database.search_by_names_all_with_case(&patterns, true, 10).unwrap()),
            vec!["Report_FINAL.pdf", "Report_FINAL_2.pdf"]
        );
        assert_eq!(
            names(database.search_by_names_all_with_case(&patterns, true, 1).unwrap()),
            vec!["Report_FINAL.pdf"]
        );
        assert_eq!(
            names(database.search_by_names_all_with_case(&patterns, false, 10).unwrap()),
            vec![
                "Report_FINAL.pdf",
                "Report_FINAL_2.pdf",
                "Report_final.pdf",
                "report_FINAL.pdf"
            ]
        );
    }

    #[test]
    fn search_by_exact_name_with_case_respects_case_and_limit() {
        let database = seeded_database(&["/a/README.md", "/b/readme.md", "/c/README.md"]);

        let exact_upper: Vec<String> = database
            .search_by_exact_name_with_case("README.md", true, 10)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        assert_eq!(exact_upper, vec!["/a/README.md", "/c/README.md"]);

        let exact_lower: Vec<String> = database
            .search_by_exact_name_with_case("readme.md", true, 1)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        assert_eq!(exact_lower, vec!["/b/readme.md"]);

        let insensitive: Vec<String> = database
            .search_by_exact_name_with_case("readme.md", false, 10)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        assert_eq!(insensitive, vec!["/a/README.md", "/b/readme.md", "/c/README.md"]);
    }

    #[test]
    fn search_by_glob_with_case_matches_wildcards_and_literal_brackets() {
        let database = seeded_database(&[
            "/a/Movie [1080p].mkv",
            "/b/movie [1080p].mkv",
            "/c/Movie 1.mkv",
            "/d/Movie [^a].mkv",
            "/e/Movie b.mkv",
            "/f/Note_1.txt",
            "/g/note_1.txt",
        ]);

        assert_eq!(
            names(
                database
                    .search_by_glob_with_case("Movie *[1080p]*.mkv", true, 10)
                    .unwrap()
            ),
            vec!["Movie [1080p].mkv"]
        );
        assert_eq!(
            names(
                database
                    .search_by_glob_with_case("Movie *[1080p]*.mkv", false, 10)
                    .unwrap()
            ),
            vec!["Movie [1080p].mkv", "movie [1080p].mkv"]
        );
        assert_eq!(
            names(database.search_by_glob_with_case("Movie [^a].mkv", true, 10).unwrap()),
            vec!["Movie [^a].mkv"]
        );
        assert_eq!(
            names(database.search_by_glob_with_case("note_?.txt", true, 1).unwrap()),
            vec!["note_1.txt"]
        );
    }

    #[test]
    fn search_by_globs_all_with_case_matches_all_globs_with_case() {
        let database = seeded_database(&[
            "/a/Alpha_1080p.mkv",
            "/b/alpha_1080p.mkv",
            "/c/Alpha_720p.mkv",
            "/d/Alpha_1080p.mp4",
        ]);

        let patterns = vec!["Alpha*".to_string(), "*1080p.mkv".to_string()];
        assert_eq!(
            names(database.search_by_globs_all_with_case(&patterns, true, 10).unwrap()),
            vec!["Alpha_1080p.mkv"]
        );
        assert_eq!(
            names(database.search_by_globs_all_with_case(&patterns, false, 10).unwrap()),
            vec!["Alpha_1080p.mkv", "alpha_1080p.mkv"]
        );
    }

    #[test]
    fn search_by_path_with_case_respects_case_and_limit() {
        let database = seeded_database(&["/Data/Project/main.rs", "/data/project/main.rs"]);

        let sensitive: Vec<String> = database
            .search_by_path_with_case("/Data/", true, 1)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        assert_eq!(sensitive, vec!["/Data/Project/main.rs"]);

        let insensitive: Vec<String> = database
            .search_by_path_with_case("/Data/", false, 10)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        assert_eq!(insensitive, vec!["/Data/Project/main.rs", "/data/project/main.rs"]);
    }

    #[test]
    fn search_by_exact_name_with_case_matches_unicode_lowercase_against_ascii_query() {
        // U+212A (Kelvin sign) lowercases to ASCII 'k' in Unicode,
        // so an ASCII query must still fall through to Unicode case folding when the entry name is non-ASCII.
        let database = seeded_database(&["/a/\u{212A}", "/b/k"]);
        let matches = names(database.search_by_exact_name_with_case("k", false, 10).unwrap());
        assert_eq!(matches, vec!["\u{212A}", "k"]);
    }
}

#[cfg(test)]
mod test_top_name_matches {
    use super::*;

    /// Limits around the compaction points of small inputs, past the row count, and unlimited.
    const LIMITS: [usize; 10] = [0, 1, 2, 3, 7, 50, 119, 120, 125, usize::MAX];

    /// One matching row, the name and full path of a stored file.
    struct Row {
        name: String,
        full_path: String,
    }

    /// 120 rows whose 13 names repeat across unique paths, in ascending path order.
    fn rows() -> Vec<Row> {
        (0..120_usize)
            .map(|index| Row {
                name: format!("name{:02}.txt", (index * 7) % 13),
                full_path: format!("/root/dir{:03}/name{:02}.txt", index, (index * 7) % 13),
            })
            .collect()
    }

    /// The stored value of `row`.
    fn stored(row: &Row) -> StoredFile {
        StoredFile {
            id: 1,
            volume_id: 1,
            parent_id: None,
            name: row.name.clone(),
            is_directory: false,
            size: 0,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        }
    }

    /// Every row as an entry, sorted and truncated in one step.
    fn sorted_reference(rows: &[Row], limit: usize) -> Vec<FileEntry> {
        let mut entries: Vec<FileEntry> = rows
            .iter()
            .map(|row| stored(row).into_entry(row.full_path.clone()))
            .collect();
        sort_and_truncate_by_name(&mut entries, limit);
        entries
    }

    /// The matches kept when the rows are offered one at a time.
    fn offered(rows: &[Row], limit: usize) -> Vec<FileEntry> {
        let mut matches = TopNameMatches::new(limit);
        for row in rows {
            matches.offer(stored(row), &row.full_path);
        }
        matches.into_sorted()
    }

    #[test]
    fn no_rows_give_no_matches() {
        for limit in LIMITS {
            assert_eq!(offered(&[], limit), Vec::new());
        }
    }

    #[test]
    fn rows_in_path_order_match_sorting_every_row() {
        let rows = rows();
        for limit in LIMITS {
            assert_eq!(offered(&rows, limit), sorted_reference(&rows, limit), "limit {limit}");
        }
    }

    #[test]
    fn rows_in_reverse_and_scrambled_order_match_sorting_every_row() {
        let mut reversed = rows();
        reversed.reverse();
        let mut scrambled = rows();
        let count = scrambled.len();
        for index in 0..count {
            scrambled.swap(index, (index * 37 + 11) % count);
        }
        for rows in [&reversed, &scrambled] {
            for limit in LIMITS {
                assert_eq!(offered(rows, limit), sorted_reference(rows, limit), "limit {limit}");
            }
        }
    }

    #[test]
    fn rows_already_in_name_order_match_sorting_every_row() {
        let mut rows = rows();
        rows.sort_by(|left, right| (&left.name, &left.full_path).cmp(&(&right.name, &right.full_path)));
        for limit in LIMITS {
            assert_eq!(offered(&rows, limit), sorted_reference(&rows, limit), "limit {limit}");
        }
        rows.reverse();
        for limit in LIMITS {
            assert_eq!(offered(&rows, limit), sorted_reference(&rows, limit), "limit {limit}");
        }
    }

    #[test]
    fn kept_entries_never_exceed_twice_the_limit() {
        let rows = rows();
        let mut matches = TopNameMatches::new(5);
        for row in &rows {
            matches.offer(stored(row), &row.full_path);
            assert!(matches.entries.len() < 10);
        }
    }
}

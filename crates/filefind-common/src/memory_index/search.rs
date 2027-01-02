//! Parallel Rayon and SIMD search and duplicate-grouping queries on [`MemoryIndex`].
//!
//! Implements substring, exact name, glob, regular expression, path, duplicate stem,
//! and structured IPC search queries over the compact UTF-8 arenas of [`MemoryIndex`].

use std::borrow::Cow;

use anyhow::Result;
use rayon::prelude::*;

use crate::database::duplicates::{DuplicateMatch, DuplicateOptions, file_stem};
use crate::database::search::{CompiledNeedle, compile_regex, glob_matches, lowercase_for_search};
#[cfg(feature = "ipc")]
use crate::ipc::{DuplicateGroup, DuplicatesQuery, SearchQuery};
#[cfg(feature = "ipc")]
use crate::resolve_unc_to_mapped_path;
use crate::types::FileEntry;
#[cfg(feature = "ipc")]
use crate::web_query::SearchMode;

use super::{CompactEntry, FastHashMap, FastHashState, MemoryIndex};

/// Precompiled pattern for [`SearchMode::Auto`] matching.
#[cfg(feature = "ipc")]
enum AutoPattern {
    /// Glob pattern (already lowercased when case-insensitive).
    Glob(String),
    /// Substring needle matched against the file name.
    Name(CompiledNeedle),
}

/// Slot indices associated with one lowercase file stem during duplicate grouping.
enum StemSlots {
    /// Stem seen once so far, avoiding a `Vec` allocation for unique files.
    Single(usize),
    /// Stem shared by two or more live files.
    Multiple(Vec<usize>),
}

impl StemSlots {
    /// Add one more slot that shares the key.
    fn push(&mut self, slot: usize) {
        match self {
            Self::Single(first_slot) => *self = Self::Multiple(vec![*first_slot, slot]),
            Self::Multiple(slots) => slots.push(slot),
        }
    }
}

impl MemoryIndex {
    /// Search for files whose name contains `pattern` (case-insensitive).
    #[must_use]
    pub fn search_by_name(&self, pattern: &str, limit: usize) -> Vec<FileEntry> {
        self.search_by_name_with_case(pattern, false, limit)
    }

    /// Search for files whose name contains `pattern`, with configurable case sensitivity.
    #[must_use]
    pub fn search_by_name_with_case(&self, pattern: &str, case_sensitive: bool, limit: usize) -> Vec<FileEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let needle = CompiledNeedle::new(pattern, case_sensitive);
        let matching_slots = self.filter_slots_parallel(|entry| {
            if case_sensitive {
                needle.matches_bytes(self.name_str(entry).as_bytes())
            } else {
                needle.matches_bytes(self.lower_name_str(entry).as_bytes())
            }
        });
        self.materialize_top_by_name(matching_slots, limit)
    }

    /// Search for files whose name contains all `patterns` (case-insensitive AND).
    #[must_use]
    pub fn search_by_names_all(&self, patterns: &[String], limit: usize) -> Vec<FileEntry> {
        self.search_by_names_all_with_case(patterns, false, limit)
    }

    /// Search for files whose name contains all `patterns` with configurable case sensitivity.
    #[must_use]
    pub fn search_by_names_all_with_case(
        &self,
        patterns: &[String],
        case_sensitive: bool,
        limit: usize,
    ) -> Vec<FileEntry> {
        if patterns.is_empty() || limit == 0 {
            return Vec::new();
        }
        let needles: Vec<CompiledNeedle> = patterns
            .iter()
            .map(|pattern| CompiledNeedle::new(pattern, case_sensitive))
            .collect();

        let matching_slots = self.filter_slots_parallel(|entry| {
            let haystack = if case_sensitive {
                self.name_str(entry).as_bytes()
            } else {
                self.lower_name_str(entry).as_bytes()
            };
            needles.iter().all(|needle| needle.matches_bytes(haystack))
        });
        self.materialize_top_by_name(matching_slots, limit)
    }

    /// Search for files whose name exactly equals `name` (case-insensitive).
    #[must_use]
    pub fn search_by_exact_name(&self, name: &str, limit: usize) -> Vec<FileEntry> {
        self.search_by_exact_name_with_case(name, false, limit)
    }

    /// Search for files whose name exactly equals `name` with configurable case sensitivity.
    #[must_use]
    pub fn search_by_exact_name_with_case(&self, name: &str, case_sensitive: bool, limit: usize) -> Vec<FileEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let lower_target = (!case_sensitive).then(|| lowercase_for_search(name));
        let matching_slots = self.filter_slots_parallel(|entry| {
            if case_sensitive {
                self.name_str(entry) == name
            } else {
                Some(self.lower_name_str(entry)) == lower_target.as_deref()
            }
        });
        self.materialize_top_by_path(matching_slots, limit)
    }

    /// Search for files whose name matches glob `pattern` (case-insensitive).
    #[must_use]
    pub fn search_by_glob(&self, pattern: &str, limit: usize) -> Vec<FileEntry> {
        self.search_by_glob_with_case(pattern, false, limit)
    }

    /// Search for files whose name matches glob `pattern` with configurable case sensitivity.
    #[must_use]
    pub fn search_by_glob_with_case(&self, pattern: &str, case_sensitive: bool, limit: usize) -> Vec<FileEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let lower_pattern = (!case_sensitive).then(|| lowercase_for_search(pattern));
        let matching_slots = self.filter_slots_parallel(|entry| {
            if case_sensitive {
                glob_matches(self.name_str(entry), pattern)
            } else {
                lower_pattern
                    .as_deref()
                    .is_some_and(|compiled| glob_matches(self.lower_name_str(entry), compiled))
            }
        });
        self.materialize_top_by_name(matching_slots, limit)
    }

    /// Search for files whose name matches all glob `patterns` (case-insensitive AND).
    #[must_use]
    pub fn search_by_globs_all(&self, patterns: &[String], limit: usize) -> Vec<FileEntry> {
        self.search_by_globs_all_with_case(patterns, false, limit)
    }

    /// Search for files whose name matches all glob `patterns` with configurable case sensitivity.
    #[must_use]
    pub fn search_by_globs_all_with_case(
        &self,
        patterns: &[String],
        case_sensitive: bool,
        limit: usize,
    ) -> Vec<FileEntry> {
        if patterns.is_empty() || limit == 0 {
            return Vec::new();
        }
        let compiled_patterns: Vec<String> = if case_sensitive {
            patterns.to_vec()
        } else {
            patterns.iter().map(|pattern| lowercase_for_search(pattern)).collect()
        };
        let matching_slots = self.filter_slots_parallel(|entry| {
            let candidate = if case_sensitive {
                self.name_str(entry)
            } else {
                self.lower_name_str(entry)
            };
            compiled_patterns.iter().all(|pattern| glob_matches(candidate, pattern))
        });
        self.materialize_top_by_name(matching_slots, limit)
    }

    /// Search for files whose name matches regular expression `pattern`.
    ///
    /// # Errors
    /// Returns an error if `pattern` is not a valid regular expression.
    pub fn search_by_regex(&self, pattern: &str, case_sensitive: bool, limit: usize) -> Result<Vec<FileEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let regex = compile_regex(pattern, case_sensitive)?;
        let matching_slots = self.filter_slots_parallel(|entry| regex.is_match(self.name_str(entry)));
        Ok(self.materialize_top_by_name(matching_slots, limit))
    }

    /// Search for files whose name matches all regular expression `patterns`.
    ///
    /// # Errors
    /// Returns an error if any pattern is not a valid regular expression.
    pub fn search_by_regexes_all(
        &self,
        patterns: &[String],
        case_sensitive: bool,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        if patterns.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let regexes: Vec<regex::Regex> = patterns
            .iter()
            .map(|pattern| compile_regex(pattern, case_sensitive))
            .collect::<Result<Vec<_>>>()?;
        let matching_slots = self.filter_slots_parallel(|entry| {
            let name = self.name_str(entry);
            regexes.iter().all(|regex| regex.is_match(name))
        });
        Ok(self.materialize_top_by_name(matching_slots, limit))
    }

    /// Search for files whose full path contains `pattern` (case-insensitive).
    #[must_use]
    pub fn search_by_path(&self, pattern: &str, limit: usize) -> Vec<FileEntry> {
        self.search_by_path_with_case(pattern, false, limit)
    }

    /// Search for files whose full path contains `pattern` with configurable case sensitivity.
    #[must_use]
    pub fn search_by_path_with_case(&self, pattern: &str, case_sensitive: bool, limit: usize) -> Vec<FileEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let needle = CompiledNeedle::new(pattern, case_sensitive);
        let matching_slots = self.filter_slots_parallel(|entry| {
            if case_sensitive {
                needle.matches_bytes(self.full_path_str(entry).as_bytes())
            } else {
                needle.matches_bytes(self.lower_full_path_str(entry).as_bytes())
            }
        });
        self.materialize_top_by_path(matching_slots, limit)
    }

    /// Find all duplicate non-directory files grouped by case-insensitive file stem.
    ///
    /// Groups are ordered alphabetically by stem, and files inside each group are sorted by `full_path`,
    /// matching [`crate::database::Database::find_duplicates`].
    #[must_use]
    pub fn find_duplicates(&self) -> Vec<(String, Vec<FileEntry>)> {
        self.find_duplicates_with_options(&DuplicateOptions::default())
    }

    /// Find all duplicate non-directory files grouped by the key `options` choose.
    ///
    /// Groups are ordered by key, and files inside each group by `full_path`,
    /// matching [`crate::database::Database::find_duplicates_with_options`].
    /// Stem keys of every file size reuse the lowercase name arena,
    /// other keys are computed in parallel.
    #[must_use]
    pub fn find_duplicates_with_options(&self, options: &DuplicateOptions) -> Vec<(String, Vec<FileEntry>)> {
        if options.match_mode == DuplicateMatch::Stem && options.min_size == 0 {
            return self.find_stem_duplicates();
        }
        let keyed_slots: Vec<(String, usize)> = self
            .entries
            .par_iter()
            .enumerate()
            .filter_map(|(slot, entry)| {
                if !entry.alive || entry.is_directory {
                    return None;
                }
                let mut key = String::new();
                options
                    .write_key(self.name_str(entry), entry.size, &mut key)
                    .then_some((key, slot))
            })
            .collect();

        let mut by_key: FastHashMap<String, StemSlots> =
            FastHashMap::with_capacity_and_hasher(keyed_slots.len(), FastHashState::default());
        for (key, slot) in keyed_slots {
            if let Some(existing) = by_key.get_mut(key.as_str()) {
                existing.push(slot);
            } else {
                by_key.insert(key, StemSlots::Single(slot));
            }
        }
        self.materialize_duplicate_groups(by_key.into_iter())
    }

    /// Execute a structured IPC [`SearchQuery`] in parallel across the in-memory index.
    ///
    /// # Errors
    /// Returns an error if [`SearchMode::Regex`] is requested with an invalid regular expression.
    #[cfg(feature = "ipc")]
    pub fn execute_search(&self, query: &SearchQuery) -> Result<Vec<FileEntry>> {
        if query.patterns.is_empty() || query.limit == 0 {
            return Ok(Vec::new());
        }

        match query.mode {
            SearchMode::Auto => Ok(self.execute_auto_search(query)),
            SearchMode::Name => Ok(self.execute_name_search(query)),
            SearchMode::Glob => Ok(self.execute_glob_search(query)),
            SearchMode::Regex => self.execute_regex_search(query),
            SearchMode::ExactName => Ok(self.execute_exact_name_search(query)),
            SearchMode::Path => Ok(self.execute_path_search(query)),
        }
    }

    /// Execute a structured IPC [`DuplicatesQuery`] across the in-memory index.
    #[cfg(feature = "ipc")]
    #[must_use]
    pub fn execute_duplicates(&self, query: &DuplicatesQuery) -> Vec<DuplicateGroup> {
        let mut groups: Vec<DuplicateGroup> = self
            .find_duplicates_with_options(&query.options)
            .into_iter()
            .filter_map(|(stem, files)| {
                let filtered: Vec<FileEntry> = if query.drives.is_empty() {
                    files
                } else {
                    files
                        .into_iter()
                        .filter(|entry| {
                            let mapped = resolve_unc_to_mapped_path(&entry.full_path, &query.path_mappings);
                            path_matches_drives(mapped.as_deref().unwrap_or(&entry.full_path), &query.drives)
                        })
                        .collect()
                };
                (filtered.len() > 1).then_some(DuplicateGroup { stem, files: filtered })
            })
            .collect();

        if let Some(limit) = query.limit {
            groups.truncate(limit);
        }

        groups
    }

    /// Group live files by lowercase stem, borrowing ASCII stems from the lowercase name arena.
    fn find_stem_duplicates(&self) -> Vec<(String, Vec<FileEntry>)> {
        let mut by_stem: FastHashMap<Cow<'_, str>, StemSlots> =
            FastHashMap::with_capacity_and_hasher(self.entries.len(), FastHashState::default());
        for (slot, entry) in self.entries.iter().enumerate() {
            if !entry.alive || entry.is_directory {
                continue;
            }
            let name = self.name_str(entry);
            let stem: Cow<'_, str> = if name.is_ascii() {
                Cow::Borrowed(file_stem(self.lower_name_str(entry)))
            } else {
                Cow::Owned(file_stem(name).to_lowercase())
            };
            if let Some(existing) = by_stem.get_mut(stem.as_ref()) {
                existing.push(slot);
            } else {
                by_stem.insert(stem, StemSlots::Single(slot));
            }
        }
        self.materialize_duplicate_groups(by_stem.into_iter().map(|(stem, slots)| (stem.into_owned(), slots)))
    }

    /// Turn the slots of every key seen more than once into entries ordered by path, with groups ordered by key.
    fn materialize_duplicate_groups(
        &self,
        groups_by_key: impl Iterator<Item = (String, StemSlots)>,
    ) -> Vec<(String, Vec<FileEntry>)> {
        let mut groups: Vec<(String, Vec<FileEntry>)> = groups_by_key
            .filter_map(|(stem, slots)| match slots {
                StemSlots::Single(_) => None,
                StemSlots::Multiple(mut slot_indices) => {
                    slot_indices.sort_unstable_by(|&left, &right| {
                        self.entries
                            .get(left)
                            .map(|entry| self.full_path_str(entry))
                            .cmp(&self.entries.get(right).map(|entry| self.full_path_str(entry)))
                    });
                    let files = slot_indices
                        .into_iter()
                        .filter_map(|slot| self.entries.get(slot).map(|entry| self.materialize_entry(entry)))
                        .collect();
                    Some((stem, files))
                }
            })
            .collect();
        groups.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        groups
    }

    /// Run `predicate` across all live entries in parallel and return matching slot indices.
    fn filter_slots_parallel<P>(&self, predicate: P) -> Vec<usize>
    where
        P: Fn(&CompactEntry) -> bool + Sync,
    {
        self.entries
            .par_iter()
            .enumerate()
            .filter_map(|(slot, entry)| (entry.alive && predicate(entry)).then_some(slot))
            .collect()
    }

    /// Select and sort the top `limit` matching slots by `(name, full_path)`,
    /// materializing [`FileEntry`] structs only for the returned slice.
    fn materialize_top_by_name(&self, mut slots: Vec<usize>, limit: usize) -> Vec<FileEntry> {
        let compare = |left: &usize, right: &usize| match (self.entries.get(*left), self.entries.get(*right)) {
            (Some(left_entry), Some(right_entry)) => self
                .name_str(left_entry)
                .cmp(self.name_str(right_entry))
                .then_with(|| self.full_path_str(left_entry).cmp(self.full_path_str(right_entry))),
            (left_opt, right_opt) => left_opt.is_some().cmp(&right_opt.is_some()),
        };

        if slots.len() > limit {
            slots.select_nth_unstable_by(limit, compare);
            slots.truncate(limit);
        }
        slots.sort_unstable_by(compare);

        slots
            .into_iter()
            .filter_map(|slot| self.entries.get(slot).map(|entry| self.materialize_entry(entry)))
            .collect()
    }

    /// Select and sort the top `limit` matching slots by `full_path`,
    /// materializing [`FileEntry`] structs only for the returned slice.
    fn materialize_top_by_path(&self, mut slots: Vec<usize>, limit: usize) -> Vec<FileEntry> {
        let compare = |left: &usize, right: &usize| match (self.entries.get(*left), self.entries.get(*right)) {
            (Some(left_entry), Some(right_entry)) => {
                self.full_path_str(left_entry).cmp(self.full_path_str(right_entry))
            }
            (left_opt, right_opt) => left_opt.is_some().cmp(&right_opt.is_some()),
        };

        if slots.len() > limit {
            slots.select_nth_unstable_by(limit, compare);
            slots.truncate(limit);
        }
        slots.sort_unstable_by(compare);

        slots
            .into_iter()
            .filter_map(|slot| self.entries.get(slot).map(|entry| self.materialize_entry(entry)))
            .collect()
    }

    /// Execute a [`SearchMode::Auto`] query mixing globs and plain substrings.
    #[cfg(feature = "ipc")]
    fn execute_auto_search(&self, query: &SearchQuery) -> Vec<FileEntry> {
        let compiled: Vec<AutoPattern> = query
            .patterns
            .iter()
            .map(|pattern| {
                if pattern.contains('*') || pattern.contains('?') {
                    let prepared = if query.case_sensitive {
                        pattern.clone()
                    } else {
                        lowercase_for_search(pattern)
                    };
                    AutoPattern::Glob(prepared)
                } else {
                    AutoPattern::Name(CompiledNeedle::new(pattern, query.case_sensitive))
                }
            })
            .collect();

        let matches_pattern = |entry: &CompactEntry, pattern: &AutoPattern| match pattern {
            AutoPattern::Glob(glob) => {
                let candidate = if query.case_sensitive {
                    self.name_str(entry)
                } else {
                    self.lower_name_str(entry)
                };
                glob_matches(candidate, glob)
            }
            AutoPattern::Name(needle) => {
                if query.case_sensitive {
                    needle.matches_bytes(self.name_str(entry).as_bytes())
                } else {
                    needle.matches_bytes(self.lower_name_str(entry).as_bytes())
                }
            }
        };

        let matching_slots = self.filter_slots_parallel(|entry| {
            if query.match_all {
                compiled.iter().all(|pattern| matches_pattern(entry, pattern))
            } else {
                compiled.iter().any(|pattern| matches_pattern(entry, pattern))
            }
        });
        self.materialize_top_by_name(matching_slots, query.limit)
    }

    /// Execute a [`SearchMode::Name`] query over file names.
    #[cfg(feature = "ipc")]
    fn execute_name_search(&self, query: &SearchQuery) -> Vec<FileEntry> {
        if query.match_all {
            return self.search_by_names_all_with_case(&query.patterns, query.case_sensitive, query.limit);
        }
        let needles: Vec<CompiledNeedle> = query
            .patterns
            .iter()
            .map(|pattern| CompiledNeedle::new(pattern, query.case_sensitive))
            .collect();
        let matching_slots = self.filter_slots_parallel(|entry| {
            let haystack = if query.case_sensitive {
                self.name_str(entry).as_bytes()
            } else {
                self.lower_name_str(entry).as_bytes()
            };
            needles.iter().any(|needle| needle.matches_bytes(haystack))
        });
        self.materialize_top_by_name(matching_slots, query.limit)
    }

    /// Execute a [`SearchMode::Glob`] query over file names.
    #[cfg(feature = "ipc")]
    fn execute_glob_search(&self, query: &SearchQuery) -> Vec<FileEntry> {
        if query.match_all {
            return self.search_by_globs_all_with_case(&query.patterns, query.case_sensitive, query.limit);
        }
        let compiled: Vec<String> = if query.case_sensitive {
            query.patterns.clone()
        } else {
            query
                .patterns
                .iter()
                .map(|pattern| lowercase_for_search(pattern))
                .collect()
        };
        let matching_slots = self.filter_slots_parallel(|entry| {
            let candidate = if query.case_sensitive {
                self.name_str(entry)
            } else {
                self.lower_name_str(entry)
            };
            compiled.iter().any(|pattern| glob_matches(candidate, pattern))
        });
        self.materialize_top_by_name(matching_slots, query.limit)
    }

    /// Execute a [`SearchMode::Regex`] query over file names.
    #[cfg(feature = "ipc")]
    fn execute_regex_search(&self, query: &SearchQuery) -> Result<Vec<FileEntry>> {
        let regexes: Vec<regex::Regex> = query
            .patterns
            .iter()
            .map(|pattern| compile_regex(pattern, query.case_sensitive))
            .collect::<Result<Vec<_>>>()?;
        let matching_slots = self.filter_slots_parallel(|entry| {
            let name = self.name_str(entry);
            if query.match_all {
                regexes.iter().all(|regex| regex.is_match(name))
            } else {
                regexes.iter().any(|regex| regex.is_match(name))
            }
        });
        Ok(self.materialize_top_by_name(matching_slots, query.limit))
    }

    /// Execute a [`SearchMode::ExactName`] query over file names.
    #[cfg(feature = "ipc")]
    fn execute_exact_name_search(&self, query: &SearchQuery) -> Vec<FileEntry> {
        let targets: Vec<String> = if query.case_sensitive {
            query.patterns.clone()
        } else {
            query
                .patterns
                .iter()
                .map(|pattern| lowercase_for_search(pattern))
                .collect()
        };
        let matching_slots = self.filter_slots_parallel(|entry| {
            let candidate = if query.case_sensitive {
                self.name_str(entry)
            } else {
                self.lower_name_str(entry)
            };
            if query.match_all {
                targets.iter().all(|target| candidate == target)
            } else {
                targets.iter().any(|target| candidate == target)
            }
        });
        self.materialize_top_by_path(matching_slots, query.limit)
    }

    /// Execute a [`SearchMode::Path`] query over full paths.
    #[cfg(feature = "ipc")]
    fn execute_path_search(&self, query: &SearchQuery) -> Vec<FileEntry> {
        let needles: Vec<CompiledNeedle> = query
            .patterns
            .iter()
            .map(|pattern| CompiledNeedle::new(pattern, query.case_sensitive))
            .collect();
        let matching_slots = self.filter_slots_parallel(|entry| {
            let haystack = if query.case_sensitive {
                self.full_path_str(entry).as_bytes()
            } else {
                self.lower_full_path_str(entry).as_bytes()
            };
            if query.match_all {
                needles.iter().all(|needle| needle.matches_bytes(haystack))
            } else {
                needles.iter().any(|needle| needle.matches_bytes(haystack))
            }
        });
        self.materialize_top_by_path(matching_slots, query.limit)
    }
}

/// Check whether `full_path` starts with any of the requested drive letters.
#[cfg(feature = "ipc")]
fn path_matches_drives(full_path: &str, drives: &[String]) -> bool {
    let entry_drive = full_path.chars().next().map(|character| character.to_ascii_uppercase());
    entry_drive.is_some_and(|drive_char| {
        drives.iter().any(|drive| {
            drive
                .chars()
                .next()
                .is_some_and(|character| character.to_ascii_uppercase() == drive_char)
        })
    })
}

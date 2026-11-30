//! Index searches by name, exact name, glob, regex, and path.
//!
//! Every search returns at most `limit` file entries,
//! and the multi-pattern searches return only entries that match every pattern.

use std::borrow::Cow;

use anyhow::{Context, Result};
use regex::Regex;

use super::{Database, glob_to_sql_like, row_to_file_entry};
use crate::types::FileEntry;

impl Database {
    /// Search for files by name pattern (case-insensitive).
    ///
    /// Special `SQLite` `LIKE` characters (`%`, `_`, and `\`) are matched literally.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_name(&self, pattern: &str, limit: usize) -> Result<Vec<FileEntry>> {
        self.search_by_name_with_case(pattern, false, limit)
    }

    /// Search for files by name substring with configurable case sensitivity.
    ///
    /// Special `SQLite` `LIKE` characters (`%`, `_`, and `\`) are matched literally.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_name_with_case(
        &self,
        pattern: &str,
        case_sensitive: bool,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        let limit_value = i64::try_from(limit).unwrap_or(i64::MAX);
        if case_sensitive {
            let mut statement = self.connection.prepare(
                r"
                SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
                FROM files
                WHERE instr(name, ?1) > 0
                ORDER BY name
                LIMIT ?2
                ",
            )?;

            let files = statement
                .query_map(rusqlite::params![pattern, limit_value], row_to_file_entry)?
                .collect::<Result<Vec<_>, _>>()
                .context("Failed to search files")?;

            return Ok(files);
        }

        let search_pattern = format!("%{}%", escape_sql_like(pattern));
        let mut statement = self.connection.prepare(
            r"
            SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
            FROM files
            WHERE name LIKE ?1 ESCAPE '\'
            ORDER BY name
            LIMIT ?2
            ",
        )?;

        let files = statement
            .query_map(rusqlite::params![search_pattern, limit_value], row_to_file_entry)?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search files")?;

        Ok(files)
    }

    /// Search for files matching ALL patterns (AND mode, case-insensitive).
    ///
    /// Returns files where the name contains all of the given patterns.
    /// Special `SQLite` `LIKE` characters (`%`, `_`, and `\`) are matched literally.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_names_all(&self, patterns: &[String], limit: usize) -> Result<Vec<FileEntry>> {
        self.search_by_names_all_with_case(patterns, false, limit)
    }

    /// Search for files matching ALL patterns (AND mode) with configurable case sensitivity.
    ///
    /// Returns files where the name contains all of the given patterns.
    /// Special `SQLite` `LIKE` characters (`%`, `_`, and `\`) are matched literally.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_names_all_with_case(
        &self,
        patterns: &[String],
        case_sensitive: bool,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        if patterns.is_empty() {
            return Ok(Vec::new());
        }

        // Build WHERE clause with AND for each pattern
        let where_clauses: Vec<String> = (1..=patterns.len())
            .map(|index| {
                if case_sensitive {
                    format!("instr(name, ?{index}) > 0")
                } else {
                    format!("name LIKE ?{index} ESCAPE '\\'")
                }
            })
            .collect();
        let where_clause = where_clauses.join(" AND ");

        let sql = format!(
            r"
            SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
            FROM files
            WHERE {where_clause}
            ORDER BY name
            LIMIT ?{}
            ",
            patterns.len() + 1
        );

        let mut statement = self.connection.prepare(&sql)?;

        // Bind all pattern parameters
        let search_patterns: Vec<String> = patterns
            .iter()
            .map(|pattern| {
                if case_sensitive {
                    pattern.clone()
                } else {
                    format!("%{}%", escape_sql_like(pattern))
                }
            })
            .collect();
        let mut params_vec: Vec<&dyn rusqlite::ToSql> = search_patterns
            .iter()
            .map(|pattern| pattern as &dyn rusqlite::ToSql)
            .collect();
        let limit_value = i64::try_from(limit).unwrap_or(i64::MAX);
        params_vec.push(&limit_value);

        let files = statement
            .query_map(params_vec.as_slice(), row_to_file_entry)?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search files")?;

        Ok(files)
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
        let sql = if case_sensitive {
            r"
            SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
            FROM files
            WHERE name = ?1 COLLATE NOCASE AND name = ?1 COLLATE BINARY
            ORDER BY full_path
            LIMIT ?2
            "
        } else {
            r"
            SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
            FROM files
            WHERE name = ?1 COLLATE NOCASE
            ORDER BY full_path
            LIMIT ?2
            "
        };
        let mut statement = self.connection.prepare(sql)?;

        let files = statement
            .query_map(
                rusqlite::params![name, i64::try_from(limit).unwrap_or(i64::MAX)],
                row_to_file_entry,
            )?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search files")?;

        Ok(files)
    }

    /// Search for files by glob pattern (case-insensitive).
    ///
    /// Supports `*` (any sequence of characters) and `?` (any single character).
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_glob(&self, pattern: &str, limit: usize) -> Result<Vec<FileEntry>> {
        self.search_by_glob_with_case(pattern, false, limit)
    }

    /// Search for files by glob pattern with configurable case sensitivity.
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
        let limit_value = i64::try_from(limit).unwrap_or(i64::MAX);
        if case_sensitive {
            let sql_pattern = glob_to_sql_glob(pattern);
            let mut statement = self.connection.prepare(
                r"
                SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
                FROM files
                WHERE name GLOB ?1
                ORDER BY name
                LIMIT ?2
                ",
            )?;

            let files = statement
                .query_map(rusqlite::params![sql_pattern, limit_value], row_to_file_entry)?
                .collect::<Result<Vec<_>, _>>()
                .context("Failed to search files by glob")?;

            return Ok(files);
        }

        let sql_pattern = glob_to_sql_like(pattern);

        let mut statement = self.connection.prepare(
            r"
            SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
            FROM files
            WHERE name LIKE ?1 ESCAPE '\'
            ORDER BY name
            LIMIT ?2
            ",
        )?;

        let files = statement
            .query_map(rusqlite::params![sql_pattern, limit_value], row_to_file_entry)?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search files by glob")?;

        Ok(files)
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
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_globs_all_with_case(
        &self,
        patterns: &[String],
        case_sensitive: bool,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        if patterns.is_empty() {
            return Ok(Vec::new());
        }

        // Build WHERE clause with AND for each pattern
        let where_clauses: Vec<String> = (1..=patterns.len())
            .map(|index| {
                if case_sensitive {
                    format!("name GLOB ?{index}")
                } else {
                    format!("name LIKE ?{index} ESCAPE '\\'")
                }
            })
            .collect();
        let where_clause = where_clauses.join(" AND ");

        let sql = format!(
            r"
            SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
            FROM files
            WHERE {where_clause}
            ORDER BY name
            LIMIT ?{}
            ",
            patterns.len() + 1
        );

        let mut statement = self.connection.prepare(&sql)?;

        // Bind all pattern parameters.
        // Collect into Vec<String> because rusqlite's ToSql requires Sized types.
        let sql_patterns: Vec<String> = patterns
            .iter()
            .map(|pattern| {
                if case_sensitive {
                    glob_to_sql_glob(pattern).into_owned()
                } else {
                    glob_to_sql_like(pattern).into_owned()
                }
            })
            .collect();
        let mut params_vec: Vec<&dyn rusqlite::ToSql> = sql_patterns
            .iter()
            .map(|pattern| pattern as &dyn rusqlite::ToSql)
            .collect();
        let limit_value = i64::try_from(limit).unwrap_or(i64::MAX);
        params_vec.push(&limit_value);

        let files = statement
            .query_map(params_vec.as_slice(), row_to_file_entry)?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search files by glob")?;

        Ok(files)
    }

    /// Search for files by regex pattern.
    ///
    /// Uses `SQLite`'s `REGEXP` function (registered at database initialization).
    /// The regex is matched against the file name only, not the full path.
    ///
    /// # Arguments
    /// * `pattern` - A regular expression pattern (Rust regex syntax)
    /// * `case_sensitive` - Whether the match should be case-sensitive
    /// * `limit` - Maximum number of results to return
    ///
    /// # Errors
    /// Returns an error if the regex pattern is invalid or if the database operation fails.
    pub fn search_by_regex(&self, pattern: &str, case_sensitive: bool, limit: usize) -> Result<Vec<FileEntry>> {
        // Validate the regex pattern before querying
        Regex::new(pattern).with_context(|| format!("Invalid regex pattern: {pattern}"))?;

        // Prepend case-insensitive flag if needed
        let effective_pattern = if case_sensitive {
            pattern.to_string()
        } else {
            format!("(?i){pattern}")
        };

        let mut statement = self.connection.prepare(
            r"
            SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
            FROM files
            WHERE name REGEXP ?1
            ORDER BY name
            LIMIT ?2
            ",
        )?;

        let files = statement
            .query_map(
                rusqlite::params![effective_pattern, i64::try_from(limit).unwrap_or(i64::MAX)],
                row_to_file_entry,
            )?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search files by regex")?;

        Ok(files)
    }

    /// Search for files matching ALL regex patterns (AND mode).
    ///
    /// Returns files where the name matches all of the given regex patterns.
    ///
    /// # Errors
    /// Returns an error if any regex pattern is invalid or if the database operation fails.
    pub fn search_by_regexes_all(
        &self,
        patterns: &[String],
        case_sensitive: bool,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        if patterns.is_empty() {
            return Ok(Vec::new());
        }

        // Validate all regex patterns before querying
        for pattern in patterns {
            Regex::new(pattern).with_context(|| format!("Invalid regex pattern: {pattern}"))?;
        }

        // Build WHERE clause with AND for each pattern
        let where_clauses: Vec<String> = (1..=patterns.len())
            .map(|index| format!("name REGEXP ?{index}"))
            .collect();
        let where_clause = where_clauses.join(" AND ");

        let sql = format!(
            r"
            SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
            FROM files
            WHERE {where_clause}
            ORDER BY name
            LIMIT ?{}
            ",
            patterns.len() + 1
        );

        let mut statement = self.connection.prepare(&sql)?;

        // Bind all pattern parameters with case-insensitive flag if needed
        let effective_patterns: Vec<String> = patterns
            .iter()
            .map(|pattern| {
                if case_sensitive {
                    pattern.clone()
                } else {
                    format!("(?i){pattern}")
                }
            })
            .collect();
        let mut params_vec: Vec<&dyn rusqlite::ToSql> = effective_patterns
            .iter()
            .map(|pattern| pattern as &dyn rusqlite::ToSql)
            .collect();
        let limit_value = i64::try_from(limit).unwrap_or(i64::MAX);
        params_vec.push(&limit_value);

        let files = statement
            .query_map(params_vec.as_slice(), row_to_file_entry)?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search files by regex")?;

        Ok(files)
    }

    /// Search for files by path substring (case-insensitive).
    ///
    /// Special `SQLite` `LIKE` characters (`%`, `_`, and `\`) are matched literally.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_path(&self, pattern: &str, limit: usize) -> Result<Vec<FileEntry>> {
        self.search_by_path_with_case(pattern, false, limit)
    }

    /// Search for files by path substring with configurable case sensitivity.
    ///
    /// Special `SQLite` `LIKE` characters (`%`, `_`, and `\`) are matched literally.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_path_with_case(
        &self,
        pattern: &str,
        case_sensitive: bool,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        let limit_value = i64::try_from(limit).unwrap_or(i64::MAX);
        if case_sensitive {
            let mut statement = self.connection.prepare(
                r"
                SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
                FROM files
                WHERE instr(full_path, ?1) > 0
                ORDER BY full_path
                LIMIT ?2
                ",
            )?;

            let files = statement
                .query_map(rusqlite::params![pattern, limit_value], row_to_file_entry)?
                .collect::<Result<Vec<_>, _>>()
                .context("Failed to search files by path")?;

            return Ok(files);
        }

        let search_pattern = format!("%{}%", escape_sql_like(pattern));
        let mut statement = self.connection.prepare(
            r"
            SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
            FROM files
            WHERE full_path LIKE ?1 ESCAPE '\'
            ORDER BY full_path
            LIMIT ?2
            ",
        )?;

        let files = statement
            .query_map(rusqlite::params![search_pattern, limit_value], row_to_file_entry)?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search files by path")?;

        Ok(files)
    }
}

/// Escape literal `SQLite` `LIKE` wildcard and escape characters using `\` as the escape character.
fn escape_sql_like(pattern: &str) -> Cow<'_, str> {
    if !pattern.contains(['%', '_', '\\']) {
        return Cow::Borrowed(pattern);
    }

    let mut escaped = String::with_capacity(pattern.len() * 2);
    for character in pattern.chars() {
        match character {
            '%' => escaped.push_str("\\%"),
            '_' => escaped.push_str("\\_"),
            '\\' => escaped.push_str("\\\\"),
            _ => escaped.push(character),
        }
    }
    Cow::Owned(escaped)
}

/// Convert a `*` and `?` glob pattern to a `SQLite` `GLOB` pattern with literal brackets.
///
/// `SQLite` `GLOB` treats `[` as the start of a character class, so each `[` is escaped as `[[]`.
fn glob_to_sql_glob(pattern: &str) -> Cow<'_, str> {
    if !pattern.contains('[') {
        return Cow::Borrowed(pattern);
    }

    let mut escaped = String::with_capacity(pattern.len() + 4);
    for character in pattern.chars() {
        if character == '[' {
            escaped.push_str("[[]");
        } else {
            escaped.push(character);
        }
    }
    Cow::Owned(escaped)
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
}

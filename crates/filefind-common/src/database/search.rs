//! Index searches by name, exact name, glob, regex, and path.
//!
//! Every search returns at most `limit` file entries,
//! and the multi-pattern searches return only entries that match every pattern.

use anyhow::{Context, Result};
use regex::Regex;

use super::{Database, glob_to_sql_like, row_to_file_entry};
use crate::types::FileEntry;

impl Database {
    /// Search for files by name pattern (case-insensitive).
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_name(&self, pattern: &str, limit: usize) -> Result<Vec<FileEntry>> {
        let search_pattern = format!("%{pattern}%");

        let mut statement = self.connection.prepare(
            r"
            SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
            FROM files
            WHERE name LIKE ?1
            ORDER BY name
            LIMIT ?2
            ",
        )?;

        let files = statement
            .query_map(
                rusqlite::params![search_pattern, i64::try_from(limit).unwrap_or(i64::MAX)],
                row_to_file_entry,
            )?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search files")?;

        Ok(files)
    }

    /// Search for files matching ALL patterns (AND mode, case-insensitive).
    ///
    /// Returns files where the name contains all of the given patterns.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_names_all(&self, patterns: &[String], limit: usize) -> Result<Vec<FileEntry>> {
        if patterns.is_empty() {
            return Ok(Vec::new());
        }

        // Build WHERE clause with AND for each pattern
        let where_clauses: Vec<String> = (1..=patterns.len())
            .map(|index| format!("name LIKE ?{index}"))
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
        let search_patterns: Vec<String> = patterns.iter().map(|pattern| format!("%{pattern}%")).collect();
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
        let mut statement = self.connection.prepare(
            r"
            SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
            FROM files
            WHERE name = ?1 COLLATE NOCASE
            ORDER BY full_path
            LIMIT ?2
            ",
        )?;

        let files = statement
            .query_map(
                rusqlite::params![name, i64::try_from(limit).unwrap_or(i64::MAX)],
                row_to_file_entry,
            )?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search files")?;

        Ok(files)
    }

    /// Search for files by glob pattern.
    ///
    /// Converts glob pattern to SQL LIKE pattern:
    /// - `*` becomes `%`
    /// - `?` becomes `_`
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_glob(&self, pattern: &str, limit: usize) -> Result<Vec<FileEntry>> {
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
            .query_map(
                rusqlite::params![sql_pattern, i64::try_from(limit).unwrap_or(i64::MAX)],
                row_to_file_entry,
            )?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search files by glob")?;

        Ok(files)
    }

    /// Search for files matching ALL glob patterns (AND mode).
    ///
    /// Returns files where the name matches all of the given glob patterns.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_globs_all(&self, patterns: &[String], limit: usize) -> Result<Vec<FileEntry>> {
        if patterns.is_empty() {
            return Ok(Vec::new());
        }

        // Build WHERE clause with AND for each pattern
        let where_clauses: Vec<String> = (1..=patterns.len())
            .map(|index| format!("name LIKE ?{index} ESCAPE '\\'"))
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
        // Collect into Vec<String> because rusqlite's ToSql requires Sized types
        let sql_patterns: Vec<String> = patterns
            .iter()
            .map(|pattern| glob_to_sql_like(pattern).into_owned())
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

    /// Search for files by path pattern.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn search_by_path(&self, pattern: &str, limit: usize) -> Result<Vec<FileEntry>> {
        let search_pattern = format!("%{pattern}%");

        let mut statement = self.connection.prepare(
            r"
            SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
            FROM files
            WHERE full_path LIKE ?1
            ORDER BY full_path
            LIMIT ?2
            ",
        )?;

        let files = statement
            .query_map(
                rusqlite::params![search_pattern, i64::try_from(limit).unwrap_or(i64::MAX)],
                row_to_file_entry,
            )?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search files by path")?;

        Ok(files)
    }
}

//! Path reconciliation for [`ScanCache`].
//!
//! Keeps `scanned_files`, `file_hashes`, and `pending_files` synchronized across file moves,
//! directory rebases, and deletions in single atomic `redb` transactions.
//! Also prunes the entries of files that no longer exist, checking the files of each drive in parallel.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cli_tools_common::{PathChange, is_definitively_missing, volume_mount_root};
use cli_tools_db::store;
use cli_tools_db::{PostcardValue, StoredValue};
use rayon::prelude::*;
use redb::{ReadableTable, ReadableTableMetadata, TableDefinition, TableHandle, WriteTransaction};
use serde::{Deserialize, Serialize};

use super::{FILE_HASHES_TABLE, PENDING_FILES_TABLE, SCANNED_FILES_TABLE, ScanCache};

impl ScanCache {
    /// Update the cached path key of a renamed or moved file across `scanned_files`,
    /// `file_hashes`, and `pending_files`.
    ///
    /// # Errors
    /// Returns an error if the update transaction fails.
    pub fn move_cached_path(&mut self, old_path: &Path, new_path: &Path) -> Result<()> {
        self.move_cached_paths(&[(old_path.to_path_buf(), new_path.to_path_buf())])
    }

    /// Update the cached path keys of several renamed or moved files, given as `(old, new)` pairs, in one transaction.
    ///
    /// The moves apply in order, so a later move may start from the new path of an earlier one.
    /// Pairs with a non-UTF-8 path, or with the same old and new path, are skipped.
    ///
    /// # Errors
    /// Returns an error if the update transaction fails. No move is applied then.
    pub fn move_cached_paths(&mut self, moves: &[(PathBuf, PathBuf)]) -> Result<()> {
        let valid_moves: Vec<(&str, &str)> = moves
            .iter()
            .filter_map(|(old_path, new_path)| Some((old_path.to_str()?, new_path.to_str()?)))
            .filter(|(old_str, new_str)| old_str != new_str)
            .collect();
        if valid_moves.is_empty() {
            return Ok(());
        }

        let database = self.database.writable()?;
        let write_txn = database
            .begin_write()
            .context("Failed to begin move_cached_paths transaction")?;
        let has_pending = write_table_exists(&write_txn, PENDING_FILES_TABLE.name())?;

        {
            let mut scanned = write_txn
                .open_table(SCANNED_FILES_TABLE)
                .context("Failed to open scanned_files table")?;
            let mut hashes = write_txn
                .open_table(FILE_HASHES_TABLE)
                .context("Failed to open file_hashes table")?;

            for &(old_str, new_str) in &valid_moves {
                let _ = scanned
                    .remove(new_str)
                    .context("Failed to clear target scanned entry")?;
                let moved_scanned = scanned
                    .remove(old_str)
                    .context("Failed to remove source scanned entry")?
                    .map(|guard| guard.value());
                if let Some(existing) = moved_scanned {
                    scanned
                        .insert(new_str, &existing)
                        .context("Failed to insert moved scanned entry")?;
                }

                let _ = hashes.remove(new_str).context("Failed to clear target hash entry")?;
                let moved_hash = hashes
                    .remove(old_str)
                    .context("Failed to remove source hash entry")?
                    .map(|guard| guard.value());
                if let Some(existing) = moved_hash {
                    hashes
                        .insert(new_str, &existing)
                        .context("Failed to insert moved hash entry")?;
                }
            }
        }

        if has_pending {
            let mut pending = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
            for &(old_str, new_str) in &valid_moves {
                let _ = pending
                    .remove(new_str)
                    .context("Failed to clear target pending entry")?;
                let moved_pending = pending
                    .remove(old_str)
                    .context("Failed to remove source pending entry")?
                    .map(|guard| guard.value().to_vec());
                if let Some(bytes) = moved_pending {
                    pending
                        .insert(new_str, bytes.as_slice())
                        .context("Failed to insert moved pending entry")?;
                }
            }
        }

        write_txn.commit().context("Failed to commit move_cached_paths")?;
        Ok(())
    }

    /// Remove cached scan, hash, and pending entries for a deleted file path.
    ///
    /// # Errors
    /// Returns an error if the delete transaction fails.
    pub fn remove_cached_path(&mut self, path: &Path) -> Result<()> {
        self.remove_cached_paths(&[path.to_path_buf()])
    }

    /// Remove cached scan, hash, and pending entries for several deleted file paths in one transaction.
    ///
    /// Non-UTF-8 paths are skipped, since the cache never stores them.
    ///
    /// # Errors
    /// Returns an error if the delete transaction fails. No entry is removed then.
    pub fn remove_cached_paths(&mut self, paths: &[PathBuf]) -> Result<()> {
        let path_strings: Vec<&str> = paths.iter().filter_map(|path| path.to_str()).collect();
        if path_strings.is_empty() {
            return Ok(());
        }

        let database = self.database.writable()?;
        let write_txn = database
            .begin_write()
            .context("Failed to begin remove_cached_paths transaction")?;
        let has_pending = write_table_exists(&write_txn, PENDING_FILES_TABLE.name())?;

        {
            let mut scanned = write_txn
                .open_table(SCANNED_FILES_TABLE)
                .context("Failed to open scanned_files table")?;
            let mut hashes = write_txn
                .open_table(FILE_HASHES_TABLE)
                .context("Failed to open file_hashes table")?;
            for &path_str in &path_strings {
                let _ = scanned.remove(path_str).context("Failed to delete scanned entry")?;
                let _ = hashes.remove(path_str).context("Failed to delete hash entry")?;
            }
        }

        if has_pending {
            let mut pending = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
            for &path_str in &path_strings {
                let _ = pending.remove(path_str).context("Failed to delete pending entry")?;
            }
        }

        write_txn.commit().context("Failed to commit remove_cached_paths")?;
        Ok(())
    }

    /// Reconcile completed file and directory moves and removals across `scanned_files`,
    /// `file_hashes`, and `pending_files` in a single atomic transaction.
    ///
    /// Directory moves rebase all matching descendant keys on component boundaries,
    /// and directory removals delete all matching descendant keys.
    ///
    /// # Errors
    /// Returns an error if the database is read-only or the transaction fails.
    pub fn reconcile_path_changes(&mut self, changes: &[PathChange]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }

        let database = self.database.writable()?;
        let write_txn = database
            .begin_write()
            .context("Failed to begin reconcile_path_changes transaction")?;
        let has_pending = write_table_exists(&write_txn, PENDING_FILES_TABLE.name())?;

        {
            let mut scanned = write_txn
                .open_table(SCANNED_FILES_TABLE)
                .context("Failed to open scanned_files table")?;
            let mut hashes = write_txn
                .open_table(FILE_HASHES_TABLE)
                .context("Failed to open file_hashes table")?;

            for change in changes {
                match change {
                    PathChange::Moved { from, to, is_directory } => {
                        let (Some(old_str), Some(new_str)) = (from.to_str(), to.to_str()) else {
                            continue;
                        };
                        if old_str == new_str {
                            continue;
                        }
                        if *is_directory {
                            move_directory_keys_in_table(&mut scanned, old_str, new_str)?;
                            move_directory_keys_in_table(&mut hashes, old_str, new_str)?;
                        } else {
                            move_single_key_in_table(&mut scanned, old_str, new_str)?;
                            move_single_key_in_table(&mut hashes, old_str, new_str)?;
                        }
                    }
                    PathChange::Removed { path, is_directory } => {
                        let Some(path_str) = path.to_str() else {
                            continue;
                        };
                        if *is_directory {
                            remove_directory_keys_in_table(&mut scanned, path_str)?;
                            remove_directory_keys_in_table(&mut hashes, path_str)?;
                        } else {
                            let _ = scanned.remove(path_str).context("Failed to remove scanned entry")?;
                            let _ = hashes.remove(path_str).context("Failed to remove hash entry")?;
                        }
                    }
                    // A cached row records the size and time of its file,
                    // so a replaced file is noticed when it is read.
                    PathChange::Created { .. } => {}
                }
            }
        }

        if has_pending {
            let mut pending = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
            for change in changes {
                match change {
                    PathChange::Moved { from, to, is_directory } => {
                        let (Some(old_str), Some(new_str)) = (from.to_str(), to.to_str()) else {
                            continue;
                        };
                        if old_str == new_str {
                            continue;
                        }
                        if *is_directory {
                            move_directory_pending_keys(&mut pending, old_str, new_str)?;
                        } else {
                            move_single_pending_key(&mut pending, old_str, new_str)?;
                        }
                    }
                    PathChange::Removed { path, is_directory } => {
                        let Some(path_str) = path.to_str() else {
                            continue;
                        };
                        if *is_directory {
                            remove_directory_pending_keys(&mut pending, path_str)?;
                        } else {
                            let _ = pending.remove(path_str).context("Failed to remove pending entry")?;
                        }
                    }
                    PathChange::Created { .. } => {}
                }
            }
        }

        write_txn.commit().context("Failed to commit reconcile_path_changes")?;
        Ok(())
    }

    /// Remove entries from `scanned_files` whose files no longer exist on mounted volumes.
    ///
    /// The files are checked before the write transaction starts, in parallel for each drive.
    /// Paths on unmounted drives and paths that fail with permission or IO errors are preserved.
    ///
    /// # Errors
    /// Returns an error if querying or deleting fails.
    pub fn remove_missing_scanned_files(&mut self) -> Result<usize> {
        self.remove_missing_entries(SCANNED_FILES_TABLE)
    }

    /// Remove entries from `file_hashes` whose files no longer exist on mounted volumes.
    ///
    /// The files are checked as in [`Self::remove_missing_scanned_files`].
    ///
    /// # Errors
    /// Returns an error if querying or deleting fails.
    pub fn remove_missing_file_hashes(&mut self) -> Result<usize> {
        self.remove_missing_entries(FILE_HASHES_TABLE)
    }

    /// Remove the entries of one table whose files no longer exist on mounted volumes, and return their count.
    fn remove_missing_entries<V: redb::Value + 'static>(
        &self,
        definition: TableDefinition<'_, &str, V>,
    ) -> Result<usize> {
        let paths = {
            let read_txn = self.database.begin_read()?;
            let Some(table) = store::open_table_if_exists(&read_txn, definition)? else {
                return Ok(0);
            };
            collect_table_keys(&table)?
        };
        let missing = find_missing_paths(paths);
        if missing.is_empty() {
            return Ok(0);
        }

        let table_name = definition.name();
        let database = self.database.writable()?;
        let write_txn = database
            .begin_write()
            .with_context(|| format!("Failed to begin pruning {table_name}"))?;
        let mut removed = 0;
        {
            let mut table = write_txn
                .open_table(definition)
                .with_context(|| format!("Failed to open {table_name} table"))?;
            for path in &missing {
                if table
                    .remove(path.as_str())
                    .with_context(|| format!("Failed to delete missing entry from {table_name}"))?
                    .is_some()
                {
                    removed += 1;
                }
            }
        }
        write_txn
            .commit()
            .with_context(|| format!("Failed to commit pruning {table_name}"))?;
        Ok(removed)
    }
}

/// Collect all string keys from a read-only table.
fn collect_table_keys<V: redb::Value + 'static>(table: &redb::ReadOnlyTable<&str, V>) -> Result<Vec<String>> {
    let mut keys = Vec::with_capacity(usize::try_from(table.len().unwrap_or(0)).unwrap_or(0));
    for entry in table.iter().context("Failed to iterate cache table")? {
        let (key, _value) = entry.context("Failed to read cache entry")?;
        keys.push(key.value().to_string());
    }
    Ok(keys)
}

/// Return the paths that are confirmed missing on mounted volumes.
///
/// Drives are checked in parallel and the files of one drive in order,
/// so a slow network drive does not hold up the others and no drive gets many requests at once.
fn find_missing_paths(paths: Vec<String>) -> Vec<String> {
    group_paths_by_volume(paths)
        .into_par_iter()
        .flat_map_iter(|(_volume, paths)| {
            paths
                .into_iter()
                .filter(|path| is_definitively_missing(Path::new(path)))
        })
        .collect()
}

/// Group paths by the drive, share, or mount they are on.
/// Paths on no separate volume form one group under `None`.
fn group_paths_by_volume(paths: Vec<String>) -> HashMap<Option<PathBuf>, Vec<String>> {
    let mut groups: HashMap<Option<PathBuf>, Vec<String>> = HashMap::new();
    for path in paths {
        groups
            .entry(volume_mount_root(Path::new(&path)))
            .or_default()
            .push(path);
    }
    groups
}

/// Return whether a table named `table_name` already exists inside `write_txn`.
fn write_table_exists(write_txn: &WriteTransaction, table_name: &str) -> Result<bool> {
    let tables = write_txn.list_tables().context("Failed to list redb tables")?;
    Ok(tables.into_iter().any(|handle| handle.name() == table_name))
}

/// Move one key from `old_str` to `new_str` inside a typed `PostcardValue` table.
fn move_single_key_in_table<T>(
    table: &mut redb::Table<'_, &str, PostcardValue<T>>,
    old_str: &str,
    new_str: &str,
) -> Result<()>
where
    T: StoredValue + Serialize + for<'de> Deserialize<'de>,
{
    let _ = table.remove(new_str).context("Failed to clear target cache entry")?;
    let moved = table
        .remove(old_str)
        .context("Failed to remove source cache entry")?
        .map(|guard| guard.value());
    if let Some(existing) = moved {
        table
            .insert(new_str, &existing)
            .context("Failed to insert moved cache entry")?;
    }
    Ok(())
}

/// Rebase all descendant keys under `old_dir` to `new_dir` inside a typed `PostcardValue` table.
fn move_directory_keys_in_table<T>(
    table: &mut redb::Table<'_, &str, PostcardValue<T>>,
    old_dir: &str,
    new_dir: &str,
) -> Result<()>
where
    T: StoredValue + Serialize + for<'de> Deserialize<'de>,
{
    let mut moved_entries = Vec::new();
    for entry in table.iter().context("Failed to iterate cache table")? {
        let (key, value) = entry.context("Failed to read cache entry")?;
        if let Some(rebased) = rebase_directory_prefix(key.value(), old_dir, new_dir) {
            moved_entries.push((key.value().to_owned(), rebased, value.value()));
        }
    }
    for (old_key, _, _) in &moved_entries {
        let _ = table
            .remove(old_key.as_str())
            .context("Failed to remove moved directory cache entry")?;
    }
    for (_, new_key, value) in moved_entries {
        table
            .insert(new_key.as_str(), &value)
            .context("Failed to insert rebased directory cache entry")?;
    }
    Ok(())
}

/// Remove all keys at or beneath `directory` inside a typed `PostcardValue` table.
fn remove_directory_keys_in_table<T>(table: &mut redb::Table<'_, &str, PostcardValue<T>>, directory: &str) -> Result<()>
where
    T: StoredValue + Serialize + for<'de> Deserialize<'de>,
{
    let mut keys_to_remove = Vec::new();
    for entry in table.iter().context("Failed to iterate cache table")? {
        let (key, _) = entry.context("Failed to read cache entry")?;
        if is_under_directory(key.value(), directory) {
            keys_to_remove.push(key.value().to_owned());
        }
    }
    for key in keys_to_remove {
        let _ = table
            .remove(key.as_str())
            .context("Failed to remove directory cache entry")?;
    }
    Ok(())
}

/// Move one key from `old_str` to `new_str` inside `pending_files`.
fn move_single_pending_key(table: &mut redb::Table<'_, &str, &[u8]>, old_str: &str, new_str: &str) -> Result<()> {
    let _ = table.remove(new_str).context("Failed to clear target pending entry")?;
    let moved = table
        .remove(old_str)
        .context("Failed to remove source pending entry")?
        .map(|guard| guard.value().to_vec());
    if let Some(bytes) = moved {
        table
            .insert(new_str, bytes.as_slice())
            .context("Failed to insert moved pending entry")?;
    }
    Ok(())
}

/// Rebase all descendant keys under `old_dir` to `new_dir` inside `pending_files`.
fn move_directory_pending_keys(table: &mut redb::Table<'_, &str, &[u8]>, old_dir: &str, new_dir: &str) -> Result<()> {
    let mut moved_entries = Vec::new();
    for entry in table.iter().context("Failed to iterate pending_files table")? {
        let (key, value) = entry.context("Failed to read pending_files entry")?;
        if let Some(rebased) = rebase_directory_prefix(key.value(), old_dir, new_dir) {
            moved_entries.push((key.value().to_owned(), rebased, value.value().to_vec()));
        }
    }
    for (old_key, _, _) in &moved_entries {
        let _ = table
            .remove(old_key.as_str())
            .context("Failed to remove moved directory pending entry")?;
    }
    for (_, new_key, bytes) in moved_entries {
        table
            .insert(new_key.as_str(), bytes.as_slice())
            .context("Failed to insert rebased directory pending entry")?;
    }
    Ok(())
}

/// Remove all keys at or beneath `directory` inside `pending_files`.
fn remove_directory_pending_keys(table: &mut redb::Table<'_, &str, &[u8]>, directory: &str) -> Result<()> {
    let mut keys_to_remove = Vec::new();
    for entry in table.iter().context("Failed to iterate pending_files table")? {
        let (key, _) = entry.context("Failed to read pending_files entry")?;
        if is_under_directory(key.value(), directory) {
            keys_to_remove.push(key.value().to_owned());
        }
    }
    for key in keys_to_remove {
        let _ = table
            .remove(key.as_str())
            .context("Failed to remove directory pending entry")?;
    }
    Ok(())
}

/// Rebase `path_str` from `old_dir` to `new_dir` when it lies beneath `old_dir` on a component boundary.
///
/// On Windows the rest of the key takes the backslashes of a `new_dir` that is written with them,
/// which is the spelling tools look entries up with.
fn rebase_directory_prefix(path_str: &str, old_dir: &str, new_dir: &str) -> Option<String> {
    let old_trimmed = old_dir.trim_end_matches(['/', '\\']);
    let new_trimmed = new_dir.trim_end_matches(['/', '\\']);
    if old_trimmed.is_empty() || old_trimmed == new_trimmed {
        return None;
    }
    let rest = strip_directory_prefix(path_str, old_trimmed)?;
    if !(rest.starts_with('/') || rest.starts_with('\\')) {
        return None;
    }
    if cfg!(windows) && new_trimmed.contains('\\') {
        Some(format!("{new_trimmed}{}", rest.replace('/', "\\")))
    } else {
        Some(format!("{new_trimmed}{rest}"))
    }
}

/// Return the rest of `path_str` after `directory` when `path_str` starts with it.
///
/// On Windows both separators match each other and letters match without regard to case,
/// since one directory reaches the cache in the spelling each tool run was given,
/// such as `z:/Videos` and `Z:\Videos` on a network drive.
/// On other platforms the text has to match exactly.
fn strip_directory_prefix<'path>(path_str: &'path str, directory: &str) -> Option<&'path str> {
    if !cfg!(windows) {
        return path_str.strip_prefix(directory);
    }
    let mut path_characters = path_str.chars();
    for expected in directory.chars() {
        let actual = path_characters.next()?;
        if !windows_path_characters_match(actual, expected) {
            return None;
        }
    }
    Some(path_characters.as_str())
}

/// Return whether two characters of a Windows path stand for the same thing.
fn windows_path_characters_match(first: char, second: char) -> bool {
    let is_separator = |character: char| character == '/' || character == '\\';
    first == second || (is_separator(first) && is_separator(second)) || first.to_lowercase().eq(second.to_lowercase())
}

/// Return whether `path_str` equals `directory` or lies beneath it on a component boundary.
fn is_under_directory(path_str: &str, directory: &str) -> bool {
    let trimmed = directory.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return false;
    }
    strip_directory_prefix(path_str, trimmed)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\'))
}

#[cfg(test)]
mod test_directory_prefixes {
    use super::*;

    #[test]
    fn rebases_only_on_a_component_boundary() {
        assert_eq!(
            rebase_directory_prefix("/media/show/ep.mkv", "/media/show", "/media/other").as_deref(),
            Some("/media/other/ep.mkv")
        );
        assert_eq!(
            rebase_directory_prefix("/media/show/ep.mkv", "/media/show/", "/media/other/").as_deref(),
            Some("/media/other/ep.mkv")
        );
        assert_eq!(
            rebase_directory_prefix("/media/showcase/ep.mkv", "/media/show", "/media/other"),
            None
        );
        assert_eq!(
            rebase_directory_prefix("/media/show", "/media/show", "/media/other"),
            None
        );
        assert_eq!(
            rebase_directory_prefix("/media/show/ep.mkv", "/media/show", "/media/show"),
            None
        );
        assert_eq!(rebase_directory_prefix("/media/show/ep.mkv", "", "/media/other"), None);
    }

    #[test]
    fn a_path_is_under_itself_and_under_its_ancestors_only() {
        assert!(is_under_directory("/media/show/ep.mkv", "/media/show"));
        assert!(is_under_directory("/media/show", "/media/show/"));
        assert!(!is_under_directory("/media/showcase/ep.mkv", "/media/show"));
        assert!(!is_under_directory("/media", "/media/show"));
        assert!(!is_under_directory("/media/show/ep.mkv", ""));
    }
}

#[cfg(test)]
#[cfg(windows)]
mod test_windows_directory_prefixes {
    use super::super::CachedFileHash;
    use super::*;

    /// A cache whose hash table holds one entry per key in `keys`.
    fn cache_with_keys(keys: &[&str]) -> ScanCache {
        let hash = CachedFileHash {
            size_bytes: 10,
            modified_time_ns: 42,
            blake3_hash: "abc123".to_string(),
        };
        let mut cache = ScanCache::open_in_memory().unwrap();
        let entries: Vec<(&Path, &CachedFileHash)> = keys.iter().map(|key| (Path::new(key), &hash)).collect();
        cache.batch_upsert_hashes(&entries).unwrap();
        cache
    }

    /// The keys of the hash table in sorted order.
    fn sorted_keys(cache: &ScanCache) -> Vec<String> {
        let mut keys: Vec<String> = cache.get_all_hashes().unwrap().into_keys().collect();
        keys.sort();
        keys
    }

    #[test]
    fn matches_a_directory_spelled_with_other_separators_and_letter_case() {
        assert_eq!(
            rebase_directory_prefix(r"z:/Videos\Show\ep.mkv", r"Z:\Videos\Show", r"Z:\Videos\Other").as_deref(),
            Some(r"Z:\Videos\Other\ep.mkv")
        );
        assert_eq!(
            rebase_directory_prefix("z:/videos/show/season 1/ep.mkv", r"Z:\Videos\Show", r"Z:\Videos\Other").as_deref(),
            Some(r"Z:\Videos\Other\season 1\ep.mkv")
        );
        assert_eq!(
            rebase_directory_prefix(r"Z:\Videos\ÄÄNI\ep.mkv", r"Z:\Videos\ääni", r"Z:\Videos\Other").as_deref(),
            Some(r"Z:\Videos\Other\ep.mkv")
        );
        assert_eq!(
            rebase_directory_prefix(r"z:/Videos\Showcase\ep.mkv", r"Z:\Videos\Show", r"Z:\Videos\Other"),
            None
        );
        assert!(is_under_directory(r"z:/Videos\Show\ep.mkv", r"Z:\Videos\Show"));
        assert!(is_under_directory("z:/videos/show", r"Z:\Videos\Show\"));
        assert!(!is_under_directory(r"z:/Videos\Showcase\ep.mkv", r"Z:\Videos\Show"));
    }

    #[test]
    fn a_directory_move_rebases_keys_spelled_with_other_separators_and_letter_case() {
        let mut cache = cache_with_keys(&[
            r"z:/Videos\Show\ep.mkv",
            r"Z:\Videos\Show\Season 1\ep2.mkv",
            r"Z:\Videos\Showcase\other.mkv",
        ]);

        cache
            .reconcile_path_changes(&[PathChange::Moved {
                from: PathBuf::from(r"Z:\Videos\Show"),
                to: PathBuf::from(r"Z:\Videos\Renamed"),
                is_directory: true,
            }])
            .unwrap();

        assert_eq!(
            sorted_keys(&cache),
            [
                r"Z:\Videos\Renamed\Season 1\ep2.mkv",
                r"Z:\Videos\Renamed\ep.mkv",
                r"Z:\Videos\Showcase\other.mkv",
            ]
        );
    }

    #[test]
    fn a_directory_removal_deletes_keys_spelled_with_other_separators_and_letter_case() {
        let mut cache = cache_with_keys(&[
            r"z:/Videos\Show\ep.mkv",
            r"Z:\videos\show\Season 1\ep2.mkv",
            r"Z:\Videos\Showcase\other.mkv",
        ]);

        cache
            .reconcile_path_changes(&[PathChange::Removed {
                path: PathBuf::from(r"Z:\Videos\Show"),
                is_directory: true,
            }])
            .unwrap();

        assert_eq!(sorted_keys(&cache), [r"Z:\Videos\Showcase\other.mkv"]);
    }
}

#[cfg(test)]
mod test_group_paths_by_volume {
    use super::*;

    /// Group the paths and return the group sizes in ascending order.
    fn group_sizes(paths: &[&str]) -> Vec<usize> {
        let groups = group_paths_by_volume(paths.iter().map(ToString::to_string).collect());
        let mut sizes: Vec<usize> = groups.values().map(Vec::len).collect();
        sizes.sort_unstable();
        sizes
    }

    #[test]
    fn no_paths_make_no_groups() {
        assert!(group_paths_by_volume(Vec::new()).is_empty());
    }

    #[test]
    fn paths_on_no_separate_volume_form_one_group() {
        let groups = group_paths_by_volume(vec![
            "/home/user/a.mkv".to_string(),
            "/tmp/c.mkv".to_string(),
            "videos/file.mkv".to_string(),
        ]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups.get(&None).unwrap().len(), 3);
    }

    #[cfg(windows)]
    #[test]
    fn both_cases_of_a_drive_letter_form_one_group() {
        assert_eq!(group_sizes(&[r"C:\a.mkv", r"c:\b.mkv"]), [2]);
    }

    #[cfg(windows)]
    #[test]
    fn each_drive_forms_its_own_group() {
        let groups = group_paths_by_volume(
            [r"C:\a.mkv", r"D:\b.mkv", r"C:\c.mkv", r"D:\d.mkv", r"E:\e.mkv"]
                .map(str::to_string)
                .to_vec(),
        );
        assert_eq!(groups.len(), 3);
        let group = |root: &str| groups.get(&Some(PathBuf::from(root))).unwrap().as_slice();
        assert_eq!(group(r"C:\"), [r"C:\a.mkv", r"C:\c.mkv"]);
        assert_eq!(group(r"D:\"), [r"D:\b.mkv", r"D:\d.mkv"]);
        assert_eq!(group(r"E:\"), [r"E:\e.mkv"]);
    }

    #[cfg(windows)]
    #[test]
    fn a_network_share_forms_its_own_group() {
        assert_eq!(
            group_sizes(&[r"C:\local.mkv", r"\\server\share\remote.mkv", r"C:\other.mkv"]),
            [1, 2]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn each_mount_forms_its_own_group() {
        assert_eq!(
            group_sizes(&["/home/user/a.mkv", "/mnt/data/b.mkv", "/mnt/data/c.mkv"]),
            [1, 2]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn each_mount_forms_its_own_group() {
        assert_eq!(
            group_sizes(&["/Users/user/a.mkv", "/Volumes/Data/b.mkv", "/Volumes/Data/c.mkv"]),
            [1, 2]
        );
    }
}

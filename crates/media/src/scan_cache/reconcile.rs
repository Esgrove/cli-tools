//! Path reconciliation and mount-root availability checks for [`ScanCache`].
//!
//! Keeps `scanned_files`, `file_hashes`, and `pending_files` synchronized across file moves,
//! directory rebases, and deletions in single atomic `redb` transactions,
//! and detects whether removable or network volumes are mounted before pruning missing entries.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cli_tools_common::PathChange;
use cli_tools_db::{PostcardValue, StoredValue};
use redb::{ReadableTable, ReadableTableMetadata, TableHandle, WriteTransaction};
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

        let database = self.require_writable()?;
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

        let database = self.require_writable()?;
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

        let database = self.require_writable()?;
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
                }
            }
        }

        write_txn.commit().context("Failed to commit reconcile_path_changes")?;
        Ok(())
    }
}

/// Return whether `path` is confirmed missing on a currently mounted volume.
///
/// Paths on unmounted external/network volumes
/// or paths whose existence check fails with a transient permission/IO error return `false`
/// so valid cache entries are not wiped.
#[must_use]
pub fn is_definitively_missing(path: &Path) -> bool {
    if !mount_root_is_available(path) {
        return false;
    }
    matches!(path.try_exists(), Ok(false))
}

/// Return whether the drive or mount root containing `path` appears to be online/mounted.
#[must_use]
pub fn mount_root_is_available(path: &Path) -> bool {
    let Some(mount_root) = volume_mount_root(path) else {
        return true;
    };
    matches!(mount_root.try_exists(), Ok(true))
}

/// Collect all string keys from a read-only table.
pub(super) fn collect_table_keys<V: redb::Value + 'static>(
    table: &redb::ReadOnlyTable<&str, V>,
) -> Result<Vec<String>> {
    let mut keys = Vec::with_capacity(usize::try_from(table.len().unwrap_or(0)).unwrap_or(0));
    for entry in table.iter().context("Failed to iterate cache table")? {
        let (key, _value) = entry.context("Failed to read cache entry")?;
        keys.push(key.value().to_string());
    }
    Ok(keys)
}

/// Extract the mount root for removable/network volumes so offline mounts can be detected.
pub(super) fn volume_mount_root(path: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let mut components = path.components();
        if matches!(components.next(), Some(std::path::Component::RootDir))
            && matches!(components.next(), Some(std::path::Component::Normal(name)) if name == "Volumes")
            && let Some(std::path::Component::Normal(volume)) = components.next()
        {
            return Some(Path::new("/Volumes").join(volume));
        }
        None
    }
    #[cfg(target_os = "linux")]
    {
        let mut components = path.components();
        if matches!(components.next(), Some(std::path::Component::RootDir))
            && let Some(std::path::Component::Normal(first)) = components.next()
        {
            if first == "mnt"
                && let Some(std::path::Component::Normal(mount)) = components.next()
            {
                return Some(Path::new("/mnt").join(mount));
            }
            if first == "media"
                && let Some(std::path::Component::Normal(user)) = components.next()
                && let Some(std::path::Component::Normal(mount)) = components.next()
            {
                return Some(Path::new("/media").join(user).join(mount));
            }
        }
        None
    }
    #[cfg(windows)]
    {
        let mut components = path.components();
        if let Some(std::path::Component::Prefix(prefix)) = components.next() {
            let mut root = PathBuf::from(prefix.as_os_str());
            root.push(std::path::MAIN_SEPARATOR_STR);
            return Some(root);
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = path;
        None
    }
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
fn rebase_directory_prefix(path_str: &str, old_dir: &str, new_dir: &str) -> Option<String> {
    let old_trimmed = old_dir.trim_end_matches(['/', '\\']);
    let new_trimmed = new_dir.trim_end_matches(['/', '\\']);
    if old_trimmed.is_empty() || old_trimmed == new_trimmed {
        return None;
    }
    let rest = path_str.strip_prefix(old_trimmed)?;
    if rest.starts_with('/') || rest.starts_with('\\') {
        Some(format!("{new_trimmed}{rest}"))
    } else {
        None
    }
}

/// Return whether `path_str` equals `directory` or lies beneath it on a component boundary.
fn is_under_directory(path_str: &str, directory: &str) -> bool {
    let trimmed = directory.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return false;
    }
    path_str
        .strip_prefix(trimmed)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\'))
}

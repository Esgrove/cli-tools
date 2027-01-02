//! Scoped `redb` write session for batching index mutations in a single atomic transaction.
//!
//! Both standalone [`crate::Database`] mutation calls and batched [`crate::IndexUpdater`] /
//! [`crate::index_queue`] updates share [`DatabaseWriteSession`],
//! so multi-change batches commit with one transaction instead of one per file.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashSet;
use std::time::SystemTime;

use anyhow::{Context, Result};
use cli_tools_common::system_time_to_unix_seconds;
use redb::{Database as RedbDatabase, ReadableMultimapTable, ReadableTable, Table, WriteTransaction};

use super::schema::{
    FILES_BY_FOLDED_PATH_TABLE, FILES_BY_MFT_TABLE, FILES_TABLE, META_NEXT_FILE_ID, META_TABLE, RAW_PENDING_TABLES,
    StoredFile, StoredPendingBatch, VOLUMES_TABLE, bump_index_revision_in_write, decode_pending_batch, fold_path_key,
    remove_folded_paths, secondary_indexes_active_in_write, unique_stored_path_ignoring_case,
};
use super::{
    BatchInsertError, DirectoryMoveOutcome, SimultaneousFileMove, SimultaneousMoveCounts, allocate_entry_id,
    insert_files_until_error_in_tx, record_committed_revision,
};
use crate::scope::{IndexScope, VolumeMount, find_most_specific_volume};
use crate::strip_prefix_ignore_case;
use crate::types::{FileEntry, IndexedVolume, VolumeType};

/// An open `redb` write transaction with cached volume metadata for batched index mutations.
pub struct DatabaseWriteSession {
    /// Owning [`crate::Database`] instance identifier for revision tracking.
    database_instance_id: u64,
    /// Underlying `redb` write transaction, dropped on rollback or committed via [`Self::commit`].
    transaction: WriteTransaction,
    /// Snapshot of indexed volumes loaded when the session starts.
    volumes: Vec<IndexedVolume>,
    /// Whether `FILES_BY_MFT_TABLE` should be kept updated by mutations in this session.
    secondary_indexes_active: bool,
    /// Whether any query-visible file or volume row changed in this transaction.
    mutated: Cell<bool>,
}

/// The outcome of [`DatabaseWriteSession::insert_files_until_error`].
pub struct PartialInsert {
    /// Number of entries inserted before the failure, or all of them without one.
    pub(crate) inserted: usize,
    /// The first failed insert, after which no further entry was inserted.
    pub(crate) failure: Option<BatchInsertError>,
}

impl DatabaseWriteSession {
    /// Begin a new atomic write session on `database`.
    ///
    /// # Errors
    /// Returns an error if the write transaction or volume metadata cannot be opened.
    pub(crate) fn begin(database_instance_id: u64, database: &RedbDatabase) -> Result<Self> {
        let transaction = database
            .begin_write()
            .context("Failed to begin index write transaction")?;
        let secondary_indexes_active = secondary_indexes_active_in_write(&transaction)?;
        let volumes = load_volumes_in_write(&transaction)?;
        Ok(Self {
            database_instance_id,
            transaction,
            volumes,
            secondary_indexes_active,
            mutated: Cell::new(false),
        })
    }

    /// Commit every mutation performed in this session atomically.
    ///
    /// Advances the durable index revision in the same transaction when any query-visible row changed.
    ///
    /// # Errors
    /// Returns an error if committing the `redb` transaction fails.
    pub(crate) fn commit(self) -> Result<()> {
        let committed_revision = if self.mutated.get() {
            Some(bump_index_revision_in_write(&self.transaction)?)
        } else {
            None
        };
        self.transaction
            .commit()
            .context("Failed to commit index write transaction")?;
        if let Some(revision) = committed_revision {
            record_committed_revision(self.database_instance_id, revision);
        }
        Ok(())
    }

    /// Commit the session when any query-visible row changed, and discard the transaction otherwise.
    ///
    /// Returns the durable index revision the commit advanced to, or `None` when nothing was committed.
    /// A discarded transaction costs no fsync,
    /// so this suits sessions whose every write is a query-visible file or volume change.
    ///
    /// # Errors
    /// Returns an error if committing or discarding the `redb` transaction fails.
    pub(crate) fn commit_if_mutated(self) -> Result<Option<u64>> {
        if !self.mutated.get() {
            self.transaction
                .abort()
                .context("Failed to discard unchanged index write transaction")?;
            return Ok(None);
        }
        let revision = bump_index_revision_in_write(&self.transaction)?;
        self.transaction
            .commit()
            .context("Failed to commit index write transaction")?;
        record_committed_revision(self.database_instance_id, revision);
        Ok(Some(revision))
    }

    /// Return the indexed volumes cached by this session.
    #[must_use]
    pub(crate) fn volumes(&self) -> &[IndexedVolume] {
        &self.volumes
    }

    /// Resolve the best matching indexed volume ID for `path`.
    #[must_use]
    pub(crate) fn volume_id_for_path(&self, path: &str) -> Option<i64> {
        self.volume_for_path(path).map(|mount| mount.volume_id)
    }

    /// Resolve the best matching indexed volume ID and mount point for `path`.
    #[must_use]
    pub(crate) fn volume_for_path(&self, path: &str) -> Option<VolumeMount> {
        let mounts: Vec<VolumeMount> = self.volumes.iter().filter_map(VolumeMount::from_volume).collect();
        find_most_specific_volume(path, &mounts).cloned()
    }

    /// Return whether `path` belongs to an indexed NTFS volume.
    #[must_use]
    pub(crate) fn is_on_ntfs_volume(&self, path: &str) -> bool {
        let Some(volume_id) = self.volume_id_for_path(path) else {
            return false;
        };
        self.volumes
            .iter()
            .find(|volume| volume.id == Some(volume_id))
            .is_some_and(|volume| volume.volume_type == VolumeType::Ntfs)
    }

    /// Fetch the entry stored at exact `path` inside the current transaction.
    ///
    /// # Errors
    /// Returns an error if the files table cannot be read.
    pub(crate) fn get_file_by_path(&self, path: &str) -> Result<Option<FileEntry>> {
        let files_table = self.transaction.open_table(FILES_TABLE)?;
        let entry = files_table
            .get(path)?
            .map(|guard| guard.value().into_entry(path.to_string()));
        Ok(entry)
    }

    /// Fetch the single entry whose path matches `path` when letter case is ignored.
    ///
    /// Reads the folded path index, and scans the files table only while the secondary indexes are dropped.
    /// Returns `None` when zero or more than one entry matches (ambiguous on case-sensitive trees).
    ///
    /// # Errors
    /// Returns an error if the folded path index or the files table cannot be read.
    pub(crate) fn get_file_by_path_ignoring_case(&self, path: &str) -> Result<Option<FileEntry>> {
        if !self.secondary_indexes_active {
            let files_table = self.transaction.open_table(FILES_TABLE)?;
            return scan_for_path_ignoring_case(&files_table, path);
        }
        let stored_path = {
            let folded_table = self.transaction.open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
            unique_stored_path_ignoring_case(&folded_table, path)?
        };
        let Some(stored_path) = stored_path else {
            return Ok(None);
        };
        let files_table = self.transaction.open_table(FILES_TABLE)?;
        let entry = files_table
            .get(stored_path.as_str())?
            .map(|guard| guard.value().into_entry(stored_path));
        Ok(entry)
    }

    /// Return the spelling the index stores for the Windows directory `path`, ignoring letter case.
    ///
    /// The spelling comes from the entry at exactly `path`, else from the first entry indexed under the directory,
    /// else from the one entry of the directory itself in another letter case.
    /// Returns `None` when the index knows no spelling of `path`, for a Unix path key,
    /// and without an exact entry while the secondary indexes are dropped.
    ///
    /// # Errors
    /// Returns an error if the files table or the folded path index cannot be read.
    pub(crate) fn stored_directory_spelling(&self, path: &str) -> Result<Option<String>> {
        if is_unix_path_key(path) {
            return Ok(None);
        }
        let has_exact_entry = self.transaction.open_table(FILES_TABLE)?.get(path)?.is_some();
        if has_exact_entry {
            return Ok(Some(path.to_string()));
        }
        if !self.secondary_indexes_active {
            return Ok(None);
        }
        let folded_table = self.transaction.open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
        if let Some(spelling) = descendant_directory_spellings(&folded_table, path, 1)?.pop() {
            return Ok(Some(spelling));
        }
        unique_stored_path_ignoring_case(&folded_table, path)
    }

    /// Spell the directories of the Windows path `destination` the way the index stores the nearest one it knows.
    ///
    /// The final name is kept. Returns `None` when the index knows no directory above `destination`.
    ///
    /// # Errors
    /// Returns an error if the files table or the folded path index cannot be read.
    pub(crate) fn spell_stored_directories(&self, destination: &str) -> Result<Option<String>> {
        let mut ancestor_end = destination.rfind(['\\', '/']);
        while let Some(end) = ancestor_end {
            let Some(ancestor) = destination.get(..end) else {
                break;
            };
            if ancestor.trim_matches(['\\', '/']).is_empty() {
                break;
            }
            if let Some(stored_ancestor) = self.stored_directory_spelling(ancestor)? {
                let remainder = destination.get(end..).unwrap_or_default();
                return Ok(Some(format!("{stored_ancestor}{remainder}")));
            }
            ancestor_end = ancestor.rfind(['\\', '/']);
        }
        Ok(None)
    }

    /// Spell the mount point of the volume of `destination` the way the volume stores it.
    ///
    /// Returns `None` when no indexed volume holds `destination` in the same separator style.
    #[must_use]
    pub(crate) fn spell_stored_mount_point(&self, destination: &str) -> Option<String> {
        let volume = self.volume_for_path(destination)?;
        let mount_point = volume.mount_point.trim_end_matches(['\\', '/']);
        let remainder = strip_prefix_ignore_case(destination, &mount_point.to_lowercase())?;
        remainder
            .starts_with(['\\', '/'])
            .then(|| format!("{mount_point}{remainder}"))
    }

    /// Return the one spelling of the Windows directory `path` that the entries indexed under it share,
    /// ignoring letter case.
    ///
    /// Returns `None` when nothing is indexed under any spelling of `path`,
    /// when the entries disagree on the spelling, as they can in a case-sensitive directory,
    /// for a Unix path key, and while the secondary indexes are dropped.
    ///
    /// # Errors
    /// Returns an error if the folded path index cannot be read.
    pub(crate) fn unique_subtree_spelling_ignoring_case(&self, path: &str) -> Result<Option<String>> {
        if !self.secondary_indexes_active || is_unix_path_key(path) {
            return Ok(None);
        }
        let folded_table = self.transaction.open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
        let mut spellings = descendant_directory_spellings(&folded_table, path, usize::MAX)?;
        if spellings.len() == 1 {
            Ok(spellings.pop())
        } else {
            Ok(None)
        }
    }

    /// Return whether `path` or any descendant under `path` is indexed.
    ///
    /// # Errors
    /// Returns an error if the files table cannot be queried.
    pub(crate) fn has_entries_under_path(&self, path: &str) -> Result<bool> {
        let files_table = self.transaction.open_table(FILES_TABLE)?;
        has_subtree_entries(&files_table, path)
    }

    /// Find an indexed path by volume and MFT reference inside the current transaction.
    ///
    /// Reads the MFT index, and scans the files table only while the secondary indexes are dropped.
    ///
    /// # Errors
    /// Returns an error if the MFT index or the files table cannot be read.
    pub(crate) fn get_path_by_mft_reference(&self, volume_id: i64, reference: u64) -> Result<Option<String>> {
        if self.secondary_indexes_active {
            let mft_table = self.transaction.open_multimap_table(FILES_BY_MFT_TABLE)?;
            let Some(first) = mft_table.get((volume_id, reference))?.next() else {
                return Ok(None);
            };
            return Ok(Some(first?.value().to_string()));
        }

        let files_table = self.transaction.open_table(FILES_TABLE)?;
        for row in files_table.iter()? {
            let (path_guard, file_guard) = row?;
            let stored = file_guard.value();
            if stored.volume_id == volume_id && stored.mft_reference == Some(reference) {
                return Ok(Some(path_guard.value().to_string()));
            }
        }
        Ok(None)
    }

    /// Insert or replace the entry stored at `file.full_path`, returning its entry identifier.
    ///
    /// A replaced entry keeps its identifier, and a new one takes the next free identifier.
    ///
    /// # Errors
    /// Returns an error if `file.volume_id` does not exist or a table cannot be updated.
    pub(crate) fn insert_file(&self, file: &FileEntry) -> Result<i64> {
        if !self.volumes.iter().any(|volume| volume.id == Some(file.volume_id)) {
            anyhow::bail!(
                "FOREIGN KEY constraint failed: volume {} does not exist",
                file.volume_id
            );
        }

        let mut next_file_id = self.read_meta(META_NEXT_FILE_ID, 1)?;
        let previous = self.get_stored_file(&file.full_path)?;
        let entry_id = allocate_entry_id(previous.as_ref(), &mut next_file_id);
        {
            let mut files_table = self.transaction.open_table(FILES_TABLE)?;
            files_table.insert(file.full_path.as_str(), StoredFile::from_entry(entry_id, file))?;
        }

        if self.secondary_indexes_active {
            let mut mft_table = self.transaction.open_multimap_table(FILES_BY_MFT_TABLE)?;
            if let Some(old_entry) = previous
                && let Some(old_reference) = old_entry.mft_reference
                && (old_entry.volume_id != file.volume_id || old_entry.mft_reference != file.mft_reference)
            {
                mft_table.remove((old_entry.volume_id, old_reference), file.full_path.as_str())?;
            }
            if let Some(new_reference) = file.mft_reference {
                mft_table.insert((file.volume_id, new_reference), file.full_path.as_str())?;
            }
            drop(mft_table);
            let mut folded_table = self.transaction.open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
            folded_table.insert(fold_path_key(&file.full_path).as_ref(), file.full_path.as_str())?;
        }

        self.write_meta(META_NEXT_FILE_ID, next_file_id)?;
        self.mutated.set(true);
        Ok(entry_id)
    }

    /// Insert `files` one at a time, stopping at the first failed insert.
    ///
    /// The entries inserted before a failure stay in the transaction, as with a series of [`Self::insert_file`] calls,
    /// and the entries after it are not inserted.
    pub(crate) fn insert_files_until_error(&self, files: &[FileEntry]) -> PartialInsert {
        if files.is_empty() {
            return PartialInsert {
                inserted: 0,
                failure: None,
            };
        }
        let valid_volumes: HashSet<i64> = self.volumes.iter().filter_map(|volume| volume.id).collect();
        match insert_files_until_error_in_tx(&self.transaction, files, &valid_volumes, self.secondary_indexes_active) {
            Ok((inserted, failure)) => {
                if inserted > 0 {
                    self.mutated.set(true);
                }
                PartialInsert { inserted, failure }
            }
            Err(error) => PartialInsert {
                inserted: 0,
                failure: Some(error),
            },
        }
    }

    /// Delete the entries of `volume_id` stored under any of `mft_references`, returning the number of deleted rows.
    ///
    /// Reads the MFT index, and scans the files table only while the secondary indexes are dropped.
    ///
    /// # Errors
    /// Returns an error if the files table or a secondary index table cannot be updated.
    pub(crate) fn delete_files_by_mft_references(&self, volume_id: i64, mft_references: &[u64]) -> Result<usize> {
        if mft_references.is_empty() {
            return Ok(0);
        }

        let mut to_delete: Vec<(String, u64)> = Vec::new();
        if self.secondary_indexes_active {
            let mft_table = self.transaction.open_multimap_table(FILES_BY_MFT_TABLE)?;
            let mut seen = HashSet::new();
            for &reference in mft_references {
                for value in mft_table.get((volume_id, reference))? {
                    let full_path = value?.value().to_string();
                    if seen.insert(full_path.clone()) {
                        to_delete.push((full_path, reference));
                    }
                }
            }
        } else {
            let target_references: HashSet<u64> = mft_references.iter().copied().collect();
            let files_table = self.transaction.open_table(FILES_TABLE)?;
            for row in files_table.iter()? {
                let (path_guard, file_guard) = row?;
                let stored = file_guard.value();
                if stored.volume_id == volume_id
                    && let Some(reference) = stored.mft_reference
                    && target_references.contains(&reference)
                {
                    to_delete.push((path_guard.value().to_string(), reference));
                }
            }
        }
        if to_delete.is_empty() {
            return Ok(0);
        }

        {
            let mut files_table = self.transaction.open_table(FILES_TABLE)?;
            for (full_path, _) in &to_delete {
                let _ = files_table.remove(full_path.as_str())?;
            }
        }
        if self.secondary_indexes_active {
            let mut mft_table = self.transaction.open_multimap_table(FILES_BY_MFT_TABLE)?;
            for (full_path, reference) in &to_delete {
                mft_table.remove((volume_id, *reference), full_path.as_str())?;
            }
            drop(mft_table);
            remove_folded_paths(
                &self.transaction,
                to_delete.iter().map(|(full_path, _)| full_path.as_str()),
            )?;
        }
        self.mutated.set(true);
        Ok(to_delete.len())
    }

    /// Update the last USN value and scan time of one volume, returning whether the volume exists.
    ///
    /// # Errors
    /// Returns an error if the volumes table cannot be updated.
    pub(crate) fn update_volume_usn(&mut self, volume_id: i64, usn: i64) -> Result<bool> {
        let now = SystemTime::now();
        {
            let mut volumes_table = self.transaction.open_table(VOLUMES_TABLE)?;
            let existing = volumes_table.get(volume_id)?.map(|guard| guard.value());
            let Some(mut stored) = existing else {
                return Ok(false);
            };
            stored.last_usn = Some(usn);
            stored.last_scan_time = Some(system_time_to_unix_seconds(now));
            volumes_table.insert(volume_id, stored)?;
        }
        if let Some(cached) = self.volumes.iter_mut().find(|volume| volume.id == Some(volume_id)) {
            cached.last_usn = Some(usn);
            cached.last_scan_time = Some(now);
        }
        self.mutated.set(true);
        Ok(true)
    }

    /// Update the last USN value and scan time of the volumes mounted at `drive_letter`.
    ///
    /// Returns whether at least one matching volume row was updated.
    ///
    /// # Errors
    /// Returns an error if the volumes table cannot be updated.
    pub(crate) fn update_volume_usn_by_drive(&mut self, drive_letter: char, usn: i64) -> Result<bool> {
        let mount_point = format!("{}:", drive_letter.to_ascii_uppercase());
        let mount_point_with_slash = format!("{mount_point}\\");
        let matching: Vec<i64> = self
            .volumes
            .iter()
            .filter(|volume| volume.mount_point == mount_point || volume.mount_point == mount_point_with_slash)
            .filter_map(|volume| volume.id)
            .collect();
        for volume_id in &matching {
            self.update_volume_usn(*volume_id, usn)?;
        }
        Ok(!matching.is_empty())
    }

    /// Delete the entry stored at exact `path`, returning whether a row was removed.
    ///
    /// # Errors
    /// Returns an error if the files or MFT index table cannot be updated.
    pub(crate) fn delete_file_by_path(&self, path: &str) -> Result<bool> {
        let removed = {
            let mut files_table = self.transaction.open_table(FILES_TABLE)?;
            files_table.remove(path)?.map(|guard| guard.value())
        };
        let Some(removed) = removed else {
            return Ok(false);
        };

        if self.secondary_indexes_active {
            if let Some(mft_reference) = removed.mft_reference {
                let mut mft_table = self.transaction.open_multimap_table(FILES_BY_MFT_TABLE)?;
                mft_table.remove((removed.volume_id, mft_reference), path)?;
            }
            let mut folded_table = self.transaction.open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
            folded_table.remove(fold_path_key(path).as_ref(), path)?;
        }
        self.mutated.set(true);
        Ok(true)
    }

    /// Delete `path` and every descendant entry under it, returning the number of deleted rows.
    ///
    /// # Errors
    /// Returns an error if the files or MFT index table cannot be updated.
    pub(crate) fn delete_files_under_path(&self, path: &str) -> Result<usize> {
        let entries = {
            let files_table = self.transaction.open_table(FILES_TABLE)?;
            collect_subtree_entries(&files_table, path, true)?
        };
        if entries.is_empty() {
            return Ok(0);
        }

        let count = entries.len();
        self.remove_collected_entries(&entries)?;
        Ok(count)
    }

    /// Refresh `mft_reference` on `path` and every descendant using `reference_of`.
    ///
    /// # Errors
    /// Returns an error if the files or MFT index table cannot be updated.
    pub(crate) fn refresh_mft_references_under_path(
        &self,
        path: &str,
        reference_of: impl Fn(&str) -> Option<u64>,
    ) -> Result<usize> {
        let entries = {
            let files_table = self.transaction.open_table(FILES_TABLE)?;
            collect_subtree_entries(&files_table, path, true)?
        };
        if entries.is_empty() {
            return Ok(0);
        }

        let total_matched = entries.len();
        let mut files_table = self.transaction.open_table(FILES_TABLE)?;
        let mut mft_removals = Vec::new();
        let mut mft_insertions = Vec::new();

        for (full_path, mut stored) in entries {
            let old_reference = stored.mft_reference;
            let new_reference = reference_of(&full_path);
            if old_reference != new_reference {
                if let Some(old_ref) = old_reference {
                    mft_removals.push(((stored.volume_id, old_ref), full_path.clone()));
                }
                if let Some(new_ref) = new_reference {
                    mft_insertions.push(((stored.volume_id, new_ref), full_path.clone()));
                }
                stored.mft_reference = new_reference;
                files_table.insert(full_path.as_str(), stored)?;
            }
        }
        drop(files_table);

        if !mft_removals.is_empty() || !mft_insertions.is_empty() {
            self.mutated.set(true);
            if self.secondary_indexes_active {
                let mut mft_table = self.transaction.open_multimap_table(FILES_BY_MFT_TABLE)?;
                for (key, full_path) in &mft_removals {
                    mft_table.remove(*key, full_path.as_str())?;
                }
                for (key, full_path) in &mft_insertions {
                    mft_table.insert(*key, full_path.as_str())?;
                }
            }
        }

        Ok(total_matched)
    }

    /// Rebase `old_path` and its descendants to `new_path`, failing if any destination path already exists.
    ///
    /// # Errors
    /// Returns an error if a destination path conflicts with another indexed entry.
    pub(crate) fn rebase_files_under_path(&self, old_path: &str, new_path: &str, new_name: &str) -> Result<usize> {
        let source_entries = {
            let files_table = self.transaction.open_table(FILES_TABLE)?;
            collect_subtree_entries(&files_table, old_path, false)?
        };
        if source_entries.is_empty() {
            return Ok(0);
        }

        let source_keys: HashSet<&str> = source_entries.iter().map(|(key, _)| key.as_str()).collect();
        let mut rebased = Vec::with_capacity(source_entries.len());
        {
            let files_table = self.transaction.open_table(FILES_TABLE)?;
            for (full_path, stored) in &source_entries {
                let suffix = full_path.get(old_path.len()..).unwrap_or_default();
                let target_path = format!("{new_path}{suffix}");
                if !source_keys.contains(target_path.as_str()) && files_table.get(target_path.as_str())?.is_some() {
                    anyhow::bail!("UNIQUE constraint failed: files.full_path already contains {target_path}");
                }
                let mut updated = stored.clone();
                if full_path == old_path {
                    updated.name = new_name.to_string();
                }
                rebased.push((target_path, updated));
            }
        }

        let count = rebased.len();
        self.remove_collected_entries(&source_entries)?;
        self.insert_collected_entries(&rebased)?;
        Ok(count)
    }

    /// Replace stale destination entries, rebase a directory subtree, and update volume ownership.
    ///
    /// # Errors
    /// Returns an error if the destination is not inside an indexed volume.
    pub(crate) fn reconcile_moved_directory(&self, old_path: &str, new_path: &str, new_name: &str) -> Result<usize> {
        if old_path == new_path {
            return Ok(0);
        }

        let source_entries = {
            let files_table = self.transaction.open_table(FILES_TABLE)?;
            collect_subtree_entries(&files_table, old_path, false)?
        };
        if source_entries.is_empty() {
            return Ok(0);
        }

        let Some(target_volume_id) = self.volume_id_for_path(new_path) else {
            anyhow::bail!("Destination volume is not indexed: {new_path}");
        };

        // Snapshot destination entries to clear before mutating.
        let dest_entries = {
            let files_table = self.transaction.open_table(FILES_TABLE)?;
            collect_subtree_entries(&files_table, new_path, true)?
        };

        let mut rebased = Vec::with_capacity(source_entries.len());
        for (full_path, mut stored) in source_entries.iter().cloned() {
            let suffix = full_path.get(old_path.len()..).unwrap_or_default();
            let target_path = format!("{new_path}{suffix}");
            if full_path == old_path {
                stored.name = new_name.to_string();
            }
            if stored.volume_id != target_volume_id {
                stored.mft_reference = None;
                stored.volume_id = target_volume_id;
            }
            rebased.push((target_path, stored));
        }

        let count = rebased.len();
        self.remove_collected_entries(&dest_entries)?;
        self.remove_collected_entries(&source_entries)?;
        self.insert_collected_entries(&rebased)?;
        Ok(count)
    }

    /// Replace stale destination entries, rebase a directory subtree, update volume ownership,
    /// and prune descendants excluded by `scope`.
    ///
    /// # Errors
    /// Returns an error if the destination is not inside an indexed volume.
    pub(crate) fn reconcile_moved_directory_in_scope(
        &self,
        old_path: &str,
        new_path: &str,
        new_name: &str,
        scope: &IndexScope,
    ) -> Result<DirectoryMoveOutcome> {
        if old_path == new_path {
            return Ok(DirectoryMoveOutcome::default());
        }

        let source_entries = {
            let files_table = self.transaction.open_table(FILES_TABLE)?;
            collect_subtree_entries(&files_table, old_path, false)?
        };
        if source_entries.is_empty() {
            return Ok(DirectoryMoveOutcome::default());
        }

        let Some(target_volume) = self.volume_for_path(new_path) else {
            anyhow::bail!("Destination volume is not indexed: {new_path}");
        };

        let dest_entries = {
            let files_table = self.transaction.open_table(FILES_TABLE)?;
            collect_subtree_entries(&files_table, new_path, true)?
        };

        let mut outcome = DirectoryMoveOutcome::default();
        let mut kept = Vec::with_capacity(source_entries.len());

        for (full_path, mut stored) in source_entries.iter().cloned() {
            let suffix = full_path.get(old_path.len()..).unwrap_or_default();
            let rebased_path = format!("{new_path}{suffix}");
            if scope.is_subtree_entry_included(&rebased_path, new_path, Some(&target_volume.mount_point)) {
                if full_path == old_path {
                    stored.name = new_name.to_string();
                }
                if stored.volume_id != target_volume.volume_id {
                    stored.mft_reference = None;
                    stored.volume_id = target_volume.volume_id;
                }
                kept.push((rebased_path, stored));
                outcome.moved += 1;
            } else {
                outcome.pruned += 1;
                if stored.is_directory {
                    outcome.pruned_directories.push(rebased_path);
                }
            }
        }

        self.remove_collected_entries(&dest_entries)?;
        self.remove_collected_entries(&source_entries)?;
        self.insert_collected_entries(&kept)?;
        Ok(outcome)
    }

    /// Update a file's path and name while clearing its MFT reference, failing on destination collision.
    ///
    /// # Errors
    /// Returns an error if `new_path` already exists when `new_path != old_path`.
    pub(crate) fn update_file_path(&self, old_path: &str, new_path: &str, new_name: &str) -> Result<bool> {
        let Some(mut stored) = self.get_stored_file(old_path)? else {
            return Ok(false);
        };
        if old_path != new_path && self.get_stored_file(new_path)?.is_some() {
            anyhow::bail!("UNIQUE constraint failed: files.full_path already contains {new_path}");
        }

        let old_entry = (old_path.to_string(), stored.clone());
        stored.name = new_name.to_string();
        stored.mft_reference = None;

        self.remove_collected_entries(&[old_entry])?;
        self.insert_collected_entries(&[(new_path.to_string(), stored)])?;
        Ok(true)
    }

    /// Reconcile a moved file and replace any stale or overwritten destination row.
    ///
    /// # Errors
    /// Returns an error if the destination is not inside an indexed volume.
    pub(crate) fn reconcile_moved_file(
        &self,
        old_path: &str,
        new_path: &str,
        new_name: &str,
        overwrite: bool,
        mft_reference: Option<u64>,
    ) -> Result<bool> {
        let Some(source_stored) = self.get_stored_file(old_path)? else {
            return Ok(false);
        };

        let existing_dest = if old_path == new_path {
            Some(source_stored.clone())
        } else {
            self.get_stored_file(new_path)?
        };

        let destination_volume_id = existing_dest
            .as_ref()
            .map(|entry| entry.volume_id)
            .or_else(|| self.volume_id_for_path(new_path));
        let Some(target_volume_id) = destination_volume_id else {
            anyhow::bail!("Destination volume is not indexed: {new_path}");
        };

        let _ = overwrite;
        let mut to_remove = vec![(old_path.to_string(), source_stored.clone())];
        if old_path != new_path
            && let Some(dest_stored) = existing_dest
        {
            to_remove.push((new_path.to_string(), dest_stored));
        }

        let mut updated = source_stored;
        updated.name = new_name.to_string();
        updated.volume_id = target_volume_id;
        updated.mft_reference = mft_reference;

        self.remove_collected_entries(&to_remove)?;
        self.insert_collected_entries(&[(new_path.to_string(), updated)])?;
        Ok(true)
    }

    /// Reconcile a simultaneous batch of file moves (swaps and chains) without losing metadata.
    ///
    /// # Errors
    /// Returns an error if duplicate sources/destinations appear or an in-scope destination has no volume.
    pub(crate) fn reconcile_simultaneous_file_moves(
        &self,
        moves: &[SimultaneousFileMove],
    ) -> Result<SimultaneousMoveCounts> {
        if moves.is_empty() {
            return Ok(SimultaneousMoveCounts::default());
        }

        let mut seen_sources = HashSet::with_capacity(moves.len());
        let mut seen_destinations = HashSet::with_capacity(moves.len());
        let mut indexed_volumes = Vec::with_capacity(moves.len());

        for item in moves {
            if !seen_sources.insert(item.old_path.as_str()) {
                anyhow::bail!(
                    "Duplicate source path in simultaneous file move batch: {}",
                    item.old_path
                );
            }
            if let Some(ref dest) = item.new_path {
                if !seen_destinations.insert(dest.as_str()) {
                    anyhow::bail!("Duplicate destination path in simultaneous file move batch: {dest}");
                }
                indexed_volumes.push(self.volume_id_for_path(dest));
            } else {
                indexed_volumes.push(None);
            }
        }

        let mut snapshots = Vec::new();
        let mut to_remove = Vec::new();
        let mut counts = SimultaneousMoveCounts::default();

        // Snapshot source presence up front so chain continuations know
        // when their predecessor was already observed
        // (leaving the intermediate path already populated with the moved file).
        let mut source_rows = Vec::with_capacity(moves.len());
        let mut unreplenished_destinations = HashSet::new();
        for item in moves {
            if item.new_path.as_deref() == Some(item.old_path.as_str()) {
                source_rows.push(None);
                continue;
            }
            let source_row = self.get_stored_file(&item.old_path)?;
            if source_row.is_none()
                && let Some(ref dest) = item.new_path
            {
                unreplenished_destinations.insert(dest.as_str());
            }
            source_rows.push(source_row);
        }

        for ((item, indexed_volume), source_row) in moves.iter().zip(indexed_volumes).zip(source_rows) {
            if item.new_path.as_deref() == Some(item.old_path.as_str()) {
                continue;
            }
            let Some(stored) = source_row else {
                counts.not_indexed += 1;
                continue;
            };

            let dest_row = if let Some(ref dest) = item.new_path {
                self.get_stored_file(dest)?
            } else {
                None
            };
            if let Some(ref existing_dest) = dest_row {
                let already_observed_by_mft = item.mft_reference.is_some()
                    && existing_dest.mft_reference == item.mft_reference
                    && stored.mft_reference != item.mft_reference;
                let already_observed_chain_step = unreplenished_destinations.contains(item.old_path.as_str());
                if already_observed_by_mft || already_observed_chain_step {
                    counts.not_indexed += 1;
                    continue;
                }
            }

            let target_volume_id = if let Some(ref dest) = item.new_path {
                let existing_dest_volume = dest_row.as_ref().map(|entry| entry.volume_id);
                let Some(volume_id) = existing_dest_volume.or(indexed_volume) else {
                    anyhow::bail!("Destination volume is not indexed: {dest}");
                };
                Some(volume_id)
            } else {
                None
            };

            if let (Some(dest), Some(existing_dest)) = (&item.new_path, dest_row) {
                to_remove.push((dest.clone(), existing_dest));
            }
            to_remove.push((item.old_path.clone(), stored.clone()));
            snapshots.push((stored, item, target_volume_id));
        }

        if to_remove.is_empty() && snapshots.is_empty() {
            return Ok(counts);
        }

        self.remove_collected_entries(&to_remove)?;

        let mut next_file_id = self.read_meta(META_NEXT_FILE_ID, 1)?;
        let mut to_insert = Vec::with_capacity(snapshots.len());
        for (mut stored, item, target_volume_id) in snapshots {
            let (Some(dest), Some(volume_id)) = (&item.new_path, target_volume_id) else {
                counts.removed += 1;
                continue;
            };
            stored.id = next_file_id;
            next_file_id = next_file_id.saturating_add(1);
            stored.volume_id = volume_id;
            stored.name.clone_from(&item.new_name);
            stored.mft_reference = item.mft_reference;
            to_insert.push((dest.clone(), stored));
            counts.moved += 1;
        }

        self.insert_collected_entries(&to_insert)?;
        self.write_meta(META_NEXT_FILE_ID, next_file_id)?;
        Ok(counts)
    }

    /// Remove the source entry when the destination already exists, otherwise move it to `new_path`.
    ///
    /// # Errors
    /// Returns an error if the destination does not exist and is not inside an indexed volume.
    pub(crate) fn reconcile_identical_file(&self, old_path: &str, new_path: &str, new_name: &str) -> Result<bool> {
        let Some(mut stored) = self.get_stored_file(old_path)? else {
            return Ok(false);
        };

        if self.get_stored_file(new_path)?.is_some() {
            return self.delete_file_by_path(old_path);
        }

        let Some(target_volume_id) = self.volume_id_for_path(new_path) else {
            anyhow::bail!("Destination volume is not indexed: {new_path}");
        };

        let old_entry = (old_path.to_string(), stored.clone());
        stored.name = new_name.to_string();
        stored.volume_id = target_volume_id;
        stored.mft_reference = None;

        self.remove_collected_entries(&[old_entry])?;
        self.insert_collected_entries(&[(new_path.to_string(), stored)])?;
        Ok(true)
    }

    /// Read the oldest queued batch of pending path changes inside this write transaction.
    ///
    /// The batch is an error when its stored bytes cannot be decoded.
    ///
    /// # Errors
    /// Returns an error if the pending changes table cannot be read.
    pub(crate) fn read_oldest_pending_batch(&self) -> Result<Option<(u64, Result<StoredPendingBatch>)>> {
        let mut oldest: Option<(u64, Result<StoredPendingBatch>)> = None;
        for definition in RAW_PENDING_TABLES {
            let pending_table = self.transaction.open_table(definition)?;
            if let Some((key_guard, value_guard)) = pending_table.first()?
                && oldest
                    .as_ref()
                    .is_none_or(|(batch_id, _)| key_guard.value() < *batch_id)
            {
                oldest = Some((key_guard.value(), decode_pending_batch(value_guard.value())));
            }
        }
        Ok(oldest)
    }

    /// Delete one pending path change batch by its `batch_id` inside this write transaction.
    ///
    /// # Errors
    /// Returns an error if the pending changes table cannot be updated.
    pub(crate) fn delete_pending_batch(&self, batch_id: u64) -> Result<()> {
        for definition in RAW_PENDING_TABLES {
            let mut pending_table = self.transaction.open_table(definition)?;
            let _ = pending_table.remove(batch_id)?;
        }
        Ok(())
    }

    /// Fetch the raw [`StoredFile`] at `path`.
    fn get_stored_file(&self, path: &str) -> Result<Option<StoredFile>> {
        let files_table = self.transaction.open_table(FILES_TABLE)?;
        Ok(files_table.get(path)?.map(|guard| guard.value()))
    }

    /// Remove collected `(full_path, stored)` rows from `FILES_TABLE` and the secondary index tables.
    fn remove_collected_entries(&self, entries: &[(String, StoredFile)]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        {
            let mut files_table = self.transaction.open_table(FILES_TABLE)?;
            for (full_path, _) in entries {
                let _ = files_table.remove(full_path.as_str())?;
            }
        }
        if self.secondary_indexes_active {
            let mut mft_table = self.transaction.open_multimap_table(FILES_BY_MFT_TABLE)?;
            for (full_path, stored) in entries {
                if let Some(mft_reference) = stored.mft_reference {
                    mft_table.remove((stored.volume_id, mft_reference), full_path.as_str())?;
                }
            }
            drop(mft_table);
            let mut folded_table = self.transaction.open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
            for (full_path, _) in entries {
                folded_table.remove(fold_path_key(full_path).as_ref(), full_path.as_str())?;
            }
        }
        self.mutated.set(true);
        Ok(())
    }

    /// Insert collected `(full_path, stored)` rows into `FILES_TABLE` and the secondary index tables.
    fn insert_collected_entries(&self, entries: &[(String, StoredFile)]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        {
            let mut files_table = self.transaction.open_table(FILES_TABLE)?;
            for (full_path, stored) in entries {
                files_table.insert(full_path.as_str(), stored.clone())?;
            }
        }
        if self.secondary_indexes_active {
            let mut mft_table = self.transaction.open_multimap_table(FILES_BY_MFT_TABLE)?;
            for (full_path, stored) in entries {
                if let Some(mft_reference) = stored.mft_reference {
                    mft_table.insert((stored.volume_id, mft_reference), full_path.as_str())?;
                }
            }
            drop(mft_table);
            let mut folded_table = self.transaction.open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
            for (full_path, _) in entries {
                folded_table.insert(fold_path_key(full_path).as_ref(), full_path.as_str())?;
            }
        }
        self.mutated.set(true);
        Ok(())
    }

    /// Read a metadata integer from `META_TABLE`, returning `default` if absent.
    fn read_meta(&self, key: &str, default: i64) -> Result<i64> {
        let meta_table = self.transaction.open_table(META_TABLE)?;
        Ok(meta_table.get(key)?.map_or(default, |guard| guard.value()))
    }

    /// Write a metadata integer to `META_TABLE`.
    fn write_meta(&self, key: &str, value: i64) -> Result<()> {
        let mut meta_table = self.transaction.open_table(META_TABLE)?;
        meta_table.insert(key, value)?;
        Ok(())
    }
}

/// Return whether `path` is a Unix path key whose only directory separator is `/`.
pub(super) fn is_unix_path_key(path: &str) -> bool {
    crate::scope::is_unix_path_key(path)
}

/// Return the backslash spelling of a Windows path, avoiding allocation when already using backslashes.
pub(super) fn windows_backslash_spelling(path: &str) -> Cow<'_, str> {
    if path.contains('/') {
        Cow::Owned(path.replace('/', "\\"))
    } else {
        Cow::Borrowed(path)
    }
}

/// Return the spellings of the directory `path` whose entries belong to its subtree, as they are stored.
///
/// A Windows path written with forward slashes also stands for its backslash spelling
/// when `include_backslash_spelling` is set.
/// A trailing separator is part of the spelling, so such a path names only an entry that is stored with it.
pub fn subtree_roots(path: &str, include_backslash_spelling: bool) -> Vec<Cow<'_, str>> {
    let mut roots = vec![Cow::Borrowed(path)];
    if include_backslash_spelling
        && !is_unix_path_key(path)
        && let Cow::Owned(backslash_path) = windows_backslash_spelling(path)
    {
        roots.push(Cow::Owned(backslash_path));
    }
    roots
}

/// Return the separators that continue the directory `path` to the paths below it, in ascending order.
///
/// A Unix path nests only below "/", since "\\" is a file name character there.
pub fn subtree_separators(path: &str) -> &'static [char] {
    if is_unix_path_key(path) { &['/'] } else { &['/', '\\'] }
}

/// Return the half-open lexicographic range `[start, end)` covering all strings starting with `prefix` + `separator`.
///
/// Supports `/` (`0x2F` -> `0x30` `'0'`) and `\` (`0x5C` -> `0x5D` `']'`).
pub(super) fn subtree_range_bounds(prefix: &str, separator: char) -> (String, String) {
    let next_char = match separator {
        '/' => '0',
        '\\' => ']',
        other => other,
    };
    let mut start = String::with_capacity(prefix.len() + 1);
    start.push_str(prefix);
    start.push(separator);

    let mut end = String::with_capacity(prefix.len() + 1);
    end.push_str(prefix);
    end.push(next_char);
    (start, end)
}

/// Scan `table` for the single entry whose path matches `path` when letter case is ignored.
///
/// This is the slow path for the time the folded path index is dropped, during a clean scan.
///
/// # Errors
/// Returns an error if the table cannot be scanned.
pub(super) fn scan_for_path_ignoring_case<T>(table: &T, path: &str) -> Result<Option<FileEntry>>
where
    T: ReadableTable<&'static str, cli_tools_db::PostcardValue<StoredFile>>,
{
    let folded_path = fold_path_key(path);
    let mut matched: Option<(String, StoredFile)> = None;
    for row in table.iter()? {
        let (key_guard, value_guard) = row?;
        let key = key_guard.value();
        if fold_path_key(key) == folded_path {
            if matched.is_some() {
                return Ok(None);
            }
            matched = Some((key.to_string(), value_guard.value()));
        }
    }
    Ok(matched.map(|(full_path, stored)| stored.into_entry(full_path)))
}

/// Return whether `table` contains `path` or any descendant under `path`.
///
/// # Errors
/// Returns an error if querying the table fails.
pub(super) fn has_subtree_entries<T>(table: &T, path: &str) -> Result<bool>
where
    T: ReadableTable<&'static str, cli_tools_db::PostcardValue<StoredFile>>,
{
    if is_unix_path_key(path) {
        if table.get(path)?.is_some() {
            return Ok(true);
        }
        let (start, end) = subtree_range_bounds(path, '/');
        return Ok(table.range(start.as_str()..end.as_str())?.next().is_some());
    }

    let backslash_path = windows_backslash_spelling(path);
    let roots: Vec<&str> = if backslash_path.as_ref() == path {
        vec![path]
    } else {
        vec![path, backslash_path.as_ref()]
    };

    for root in roots {
        if table.get(root)?.is_some() {
            return Ok(true);
        }
        for separator in ['\\', '/'] {
            let (start, end) = subtree_range_bounds(root, separator);
            if table.range(start.as_str()..end.as_str())?.next().is_some() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Collect the distinct stored spellings of the Windows directory `path` from the entries indexed under it,
/// ignoring letter case.
///
/// Reads at most `entry_limit` entries, and stops as soon as two entries disagree on the spelling.
pub(super) fn descendant_directory_spellings<T>(folded_table: &T, path: &str, entry_limit: usize) -> Result<Vec<String>>
where
    T: ReadableMultimapTable<&'static str, &'static str>,
{
    let mut spellings: Vec<String> = Vec::new();
    let directory = path.trim_end_matches(['\\', '/']);
    if directory.is_empty() || entry_limit == 0 {
        return Ok(spellings);
    }
    let separator_count = directory.matches(['\\', '/']).count();
    let folded_directory = fold_path_key(directory);
    let folded_backslash_directory = windows_backslash_spelling(folded_directory.as_ref());
    let folded_roots: Vec<&str> = if folded_backslash_directory.as_ref() == folded_directory.as_ref() {
        vec![folded_directory.as_ref()]
    } else {
        vec![folded_directory.as_ref(), folded_backslash_directory.as_ref()]
    };

    let mut entries_read = 0usize;
    for folded_root in folded_roots {
        for separator in ['\\', '/'] {
            let (start, end) = subtree_range_bounds(folded_root, separator);
            for row in folded_table.range(start.as_str()..end.as_str())? {
                let (_, stored_paths) = row?;
                for stored_path in stored_paths {
                    let stored_path = stored_path?;
                    if let Some(spelling) = directory_prefix(stored_path.value(), separator_count)
                        && !spellings.iter().any(|found| found == spelling)
                    {
                        spellings.push(spelling.to_string());
                    }
                    entries_read += 1;
                    if entries_read >= entry_limit || spellings.len() > 1 {
                        return Ok(spellings);
                    }
                }
            }
        }
    }
    Ok(spellings)
}

/// Return the directory of `path` that holds `separator_count` separators, the part before the next separator.
///
/// Case folding never adds or removes a separator,
/// so the count taken from one spelling of a directory finds the same directory in any other spelling.
fn directory_prefix(path: &str, separator_count: usize) -> Option<&str> {
    let (offset, _) = path.match_indices(['\\', '/']).nth(separator_count)?;
    path.get(..offset)
}

/// Collect `path` and all descendants under `path` from an open writable `FILES_TABLE`.
fn collect_subtree_entries(
    table: &Table<'_, &'static str, cli_tools_db::PostcardValue<StoredFile>>,
    path: &str,
    include_backslash_spelling: bool,
) -> Result<Vec<(String, StoredFile)>> {
    let mut results = Vec::new();
    for root in subtree_roots(path, include_backslash_spelling) {
        if let Some(guard) = table.get(root.as_ref())? {
            results.push((root.to_string(), guard.value()));
        }
        for &separator in subtree_separators(path) {
            let (start, end) = subtree_range_bounds(&root, separator);
            for row in table.range(start.as_str()..end.as_str())? {
                let (key_guard, value_guard) = row?;
                results.push((key_guard.value().to_string(), value_guard.value()));
            }
        }
    }
    Ok(results)
}

/// Load all indexed volumes inside an open write transaction.
fn load_volumes_in_write(transaction: &WriteTransaction) -> Result<Vec<IndexedVolume>> {
    let volumes_table = transaction.open_table(VOLUMES_TABLE)?;
    let mut volumes = Vec::new();
    for row in volumes_table.iter()? {
        let (id_guard, value_guard) = row?;
        volumes.push(value_guard.value().into_volume(id_guard.value()));
    }
    Ok(volumes)
}

#[cfg(test)]
mod test_stored_directory_spellings {
    use super::*;
    use crate::Database;

    /// Open an in-memory index holding files at `paths` on one NTFS volume mounted at `C:`.
    fn database_with_files(paths: &[&str]) -> Database {
        let mut database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("VOL1".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();
        let entries: Vec<FileEntry> = paths
            .iter()
            .map(|path| {
                let name = path.rsplit(['\\', '/']).next().unwrap().to_string();
                FileEntry::new(volume_id, name, (*path).to_string(), false)
            })
            .collect();
        database.insert_files_batch(&entries).unwrap();
        database
    }

    #[test]
    fn directory_prefix_counts_both_separators() {
        let path = "C:\\Media/Show\\Season 1\\clip.mkv";
        assert_eq!(directory_prefix(path, 0), Some("C:"));
        assert_eq!(directory_prefix(path, 1), Some("C:\\Media"));
        assert_eq!(directory_prefix(path, 2), Some("C:\\Media/Show"));
        assert_eq!(directory_prefix(path, 3), Some("C:\\Media/Show\\Season 1"));
        assert_eq!(directory_prefix(path, 4), None);
        assert_eq!(
            directory_prefix("\\\\Server\\Share\\Show\\clip.mkv", 3),
            Some("\\\\Server\\Share")
        );
    }

    #[test]
    fn stored_directory_spelling_prefers_the_exact_entry() {
        let database = database_with_files(&["C:\\Media\\Show", "C:\\Media\\SHOW\\clip.mkv"]);
        let session = database.begin_write_session().unwrap();

        assert_eq!(
            session.stored_directory_spelling("C:\\Media\\Show").unwrap().as_deref(),
            Some("C:\\Media\\Show")
        );
    }

    #[test]
    fn stored_directory_spelling_comes_from_an_entry_under_the_directory() {
        let database = database_with_files(&["C:\\Média\\Show\\Season 1\\clip.mkv"]);
        let session = database.begin_write_session().unwrap();

        assert_eq!(
            session.stored_directory_spelling("c:\\MÉDIA\\show").unwrap().as_deref(),
            Some("C:\\Média\\Show")
        );
        assert_eq!(
            session.stored_directory_spelling("c:/média/show/").unwrap().as_deref(),
            Some("C:\\Média\\Show")
        );
        assert_eq!(session.stored_directory_spelling("c:").unwrap().as_deref(), Some("C:"));
    }

    #[test]
    fn stored_directory_spelling_comes_from_the_entry_of_an_empty_directory() {
        let database = database_with_files(&["C:\\Media\\Empty"]);
        let session = database.begin_write_session().unwrap();

        assert_eq!(
            session
                .stored_directory_spelling("c:\\media\\EMPTY")
                .unwrap()
                .as_deref(),
            Some("C:\\Media\\Empty")
        );
    }

    #[test]
    fn stored_directory_spelling_is_unknown_for_unindexed_and_unix_paths() {
        let database = database_with_files(&["C:\\Media\\Show\\clip.mkv", "/data/Show/clip.mkv"]);
        let session = database.begin_write_session().unwrap();

        assert_eq!(session.stored_directory_spelling("C:\\Media\\Sho").unwrap(), None);
        assert_eq!(session.stored_directory_spelling("C:\\Other").unwrap(), None);
        assert_eq!(session.stored_directory_spelling("").unwrap(), None);
        assert_eq!(session.stored_directory_spelling("/DATA/show").unwrap(), None);
        assert_eq!(
            session.unique_subtree_spelling_ignoring_case("/DATA/show").unwrap(),
            None
        );
    }

    #[test]
    fn stored_directory_spelling_needs_an_exact_entry_while_the_indexes_are_dropped() {
        let database = database_with_files(&["C:\\Media\\Show", "C:\\Media\\Show\\clip.mkv"]);
        database.drop_secondary_file_indexes().unwrap();
        let session = database.begin_write_session().unwrap();

        assert_eq!(
            session.stored_directory_spelling("C:\\Media\\Show").unwrap().as_deref(),
            Some("C:\\Media\\Show")
        );
        assert_eq!(session.stored_directory_spelling("c:\\media\\show").unwrap(), None);
        assert_eq!(session.stored_directory_spelling("c:\\media").unwrap(), None);
        assert_eq!(
            session
                .unique_subtree_spelling_ignoring_case("c:\\media\\show")
                .unwrap(),
            None
        );
    }

    #[test]
    fn unique_subtree_spelling_needs_every_entry_to_agree() {
        let database = database_with_files(&[
            "C:\\Media\\Show\\a.mkv",
            "C:\\Media\\Show\\Extras\\b.mkv",
            "C:\\Media\\Film\\a.mkv",
            "C:\\Media\\FILM\\b.mkv",
        ]);
        let session = database.begin_write_session().unwrap();

        assert_eq!(
            session
                .unique_subtree_spelling_ignoring_case("c:\\media\\SHOW")
                .unwrap()
                .as_deref(),
            Some("C:\\Media\\Show")
        );
        assert_eq!(
            session
                .unique_subtree_spelling_ignoring_case("c:\\media\\film")
                .unwrap(),
            None
        );
        assert_eq!(
            session.unique_subtree_spelling_ignoring_case("c:\\media\\sho").unwrap(),
            None
        );
        assert_eq!(
            session
                .unique_subtree_spelling_ignoring_case("c:\\media")
                .unwrap()
                .as_deref(),
            Some("C:\\Media")
        );
    }
}

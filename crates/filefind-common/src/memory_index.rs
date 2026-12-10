//! Compact in-memory file index with parallel Rayon and SIMD search.
//!
//! [`MemoryIndex`] keeps the active file index in contiguous UTF-8 byte arenas paired with fixed-size metadata records,
//! eliminating per-entry heap fragmentation
//! and allowing `filefindd` to answer substring, exact, glob, regex, path, duplicate, and statistics
//! queries in milliseconds across hundreds of thousands of files
//! while persisting all mutations durably to `filefind.redb`.

use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use anyhow::Result;

use crate::database::schema::{system_time_to_unix, unix_to_system_time};
use crate::database::{
    Database, DatabaseStats, DirectoryMoveOutcome, SimultaneousFileMove, SimultaneousMoveCounts, VolumeStats,
};
use crate::scope::{IndexScope, VolumeMount, find_most_specific_volume};
use crate::types::{FileEntry, IndexedVolume};

mod analytics;
mod rollup;
mod search;
mod web_search;

/// Minimum number of tombstoned entries before automatic arena compaction triggers.
const COMPACT_MIN_DEAD_ENTRIES: usize = 8_192;

/// Compact arena-backed in-memory mirror of the filefind index.
#[derive(Debug, Default)]
pub struct MemoryIndex {
    /// Indexed volumes keyed by volume identifier.
    volumes: HashMap<i64, IndexedVolume>,
    /// Fixed-size entry table (may include tombstoned slots until compacted).
    entries: Vec<CompactEntry>,
    /// Contiguous UTF-8 arena for original file and directory names.
    names: String,
    /// Contiguous UTF-8 arena for lowercased file and directory names.
    lower_names: String,
    /// Contiguous UTF-8 arena for original full paths.
    full_paths: String,
    /// Contiguous UTF-8 arena for lowercased full paths.
    lower_full_paths: String,
    /// Map from exact `full_path` to slot index in [`Self::entries`].
    by_path: HashMap<String, usize>,
    /// Secondary index from `(volume_id, mft_reference)` to live slot indices.
    by_mft: HashMap<(i64, u64), Vec<usize>>,
    /// Number of tombstoned entries currently in [`Self::entries`].
    dead_entries: usize,
    /// Cached count of live non-directory files.
    live_files: u64,
    /// Cached count of live directories.
    live_directories: u64,
    /// Cached sum of byte sizes across live non-directory files.
    total_size: u64,
    /// Monotonic counter incremented on every logical index mutation.
    generation: u64,
    /// Durable database revision that this in-memory snapshot reflects.
    durable_revision: u64,
}

/// Contiguous byte range stored inside one of the UTF-8 arenas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ArenaRange {
    /// Starting byte offset into the arena string.
    offset: usize,
    /// Byte length of the slice.
    length: usize,
}

/// Compact fixed-size metadata record for one indexed file or directory.
#[derive(Debug, Clone, Copy)]
struct CompactEntry {
    /// Database entry identifier, when assigned.
    id: Option<i64>,
    /// Owning volume identifier.
    volume_id: i64,
    /// Optional parent directory identifier.
    parent_id: Option<i64>,
    /// File size in bytes.
    size: u64,
    /// Optional creation time as Unix seconds.
    created_time: Option<i64>,
    /// Optional modification time as Unix seconds.
    modified_time: Option<i64>,
    /// Optional NTFS MFT reference number.
    mft_reference: Option<u64>,
    /// Original file name range in [`MemoryIndex::names`].
    name: ArenaRange,
    /// Lowercased file name range in [`MemoryIndex::lower_names`].
    lower_name: ArenaRange,
    /// Original full path range in [`MemoryIndex::full_paths`].
    full_path: ArenaRange,
    /// Lowercased full path range in [`MemoryIndex::lower_full_paths`].
    lower_full_path: ArenaRange,
    /// Whether this entry represents a directory.
    is_directory: bool,
    /// Whether this entry is live (`false` marks a tombstone awaiting compaction).
    alive: bool,
}

impl MemoryIndex {
    /// Create an empty in-memory index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Load a fresh [`MemoryIndex`] snapshot from `database` in a single linear scan.
    ///
    /// # Errors
    /// Returns an error if reading volumes or files from `database` fails.
    pub fn load_from_database(database: &Database) -> Result<Self> {
        let mut index = Self::new();
        index.reload_from_database(database)?;
        Ok(index)
    }

    /// Replace all in-memory contents with a fresh snapshot from `database`.
    ///
    /// Reads the durable revision, volumes, and file rows inside one consistent read transaction.
    ///
    /// # Errors
    /// Returns an error if reading volumes or files from `database` fails.
    pub fn reload_from_database(&mut self, database: &Database) -> Result<()> {
        let (revision, volumes, files) = database.load_snapshot_with_revision()?;

        self.clear();
        self.entries.reserve(files.len());
        self.by_path.reserve(files.len());
        self.names.reserve(files.len().saturating_mul(24));
        self.lower_names.reserve(files.len().saturating_mul(24));
        self.full_paths.reserve(files.len().saturating_mul(72));
        self.lower_full_paths.reserve(files.len().saturating_mul(72));

        for volume in volumes {
            if let Some(volume_id) = volume.id {
                self.volumes.insert(volume_id, volume);
            }
        }
        for entry in &files {
            self.append_entry(entry);
        }
        self.durable_revision = revision;
        self.bump_generation();
        Ok(())
    }

    /// Return the durable database revision reflected by this snapshot.
    #[must_use]
    pub const fn durable_revision(&self) -> u64 {
        self.durable_revision
    }

    /// Record the durable database revision that this snapshot now reflects.
    pub const fn set_durable_revision(&mut self, revision: u64) {
        self.durable_revision = revision;
    }

    /// Return the monotonic mutation counter incremented on every logical index change.
    ///
    /// Caches key derived snapshots (such as analytics and directory rollups) by this counter.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Set the generation counter to a strictly monotonic published value.
    pub const fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
    }

    /// Remove all entries and volumes from this index.
    pub fn clear(&mut self) {
        self.volumes.clear();
        self.entries.clear();
        self.names.clear();
        self.lower_names.clear();
        self.full_paths.clear();
        self.lower_full_paths.clear();
        self.by_path.clear();
        self.by_mft.clear();
        self.dead_entries = 0;
        self.live_files = 0;
        self.live_directories = 0;
        self.total_size = 0;
        self.bump_generation();
    }

    /// Return the total number of live files and directories currently held in memory.
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_path.len()
    }

    /// Return whether the index contains no live entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_path.is_empty()
    }

    /// Insert or update an indexed volume record.
    pub fn upsert_volume(&mut self, volume: IndexedVolume) {
        if let Some(volume_id) = volume.id {
            self.volumes.insert(volume_id, volume);
            self.bump_generation();
        }
    }

    /// Replace the cached volume list.
    pub fn set_volumes(&mut self, volumes: Vec<IndexedVolume>) {
        self.volumes.clear();
        for volume in volumes {
            if let Some(volume_id) = volume.id {
                self.volumes.insert(volume_id, volume);
            }
        }
        self.bump_generation();
    }

    /// Update the last USN checkpoint and scan timestamp for any volume matching `drive_letter`.
    ///
    /// Returns whether at least one matching volume was updated.
    pub fn update_volume_usn_by_drive(&mut self, drive_letter: char, usn: i64) -> bool {
        let mount_point = format!("{}:", drive_letter.to_ascii_uppercase());
        let mount_point_with_slash = format!("{mount_point}\\");
        let now = SystemTime::now();
        let mut updated = false;
        for volume in self.volumes.values_mut() {
            if volume.mount_point == mount_point || volume.mount_point == mount_point_with_slash {
                volume.last_usn = Some(usn);
                volume.last_scan_time = Some(now);
                updated = true;
            }
        }
        if updated {
            self.bump_generation();
        }
        updated
    }

    /// Insert or replace a single [`FileEntry`] keyed by its `full_path`.
    pub fn upsert_file(&mut self, entry: &FileEntry) {
        if let Some(existing_slot) = self.by_path.remove(&entry.full_path) {
            self.tombstone_slot(existing_slot);
        }
        self.append_entry(entry);
        self.maybe_compact();
        self.bump_generation();
    }

    /// Insert or replace a batch of [`FileEntry`] values.
    pub fn upsert_files(&mut self, entries: &[FileEntry]) {
        if entries.is_empty() {
            return;
        }
        for entry in entries {
            if let Some(existing_slot) = self.by_path.remove(&entry.full_path) {
                self.tombstone_slot(existing_slot);
            }
            self.append_entry(entry);
        }
        self.maybe_compact();
        self.bump_generation();
    }

    /// Remove the entry at exact `full_path`, returning whether an entry existed.
    pub fn delete_file_by_path(&mut self, full_path: &str) -> bool {
        let Some(slot) = self.by_path.remove(full_path) else {
            return false;
        };
        self.tombstone_slot(slot);
        self.maybe_compact();
        self.bump_generation();
        true
    }

    /// Remove all entries matching any path in `paths`, returning the count removed.
    pub fn delete_files_by_paths(&mut self, paths: &[String]) -> usize {
        let mut removed = 0usize;
        for path in paths {
            if let Some(slot) = self.by_path.remove(path) {
                self.tombstone_slot(slot);
                removed += 1;
            }
        }
        if removed > 0 {
            self.maybe_compact();
            self.bump_generation();
        }
        removed
    }

    /// Remove all entries belonging to `volume_id`, returning the count removed.
    pub fn delete_files_by_volume(&mut self, volume_id: i64) -> usize {
        let slots: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(slot, entry)| (entry.alive && entry.volume_id == volume_id).then_some(slot))
            .collect();
        let removed = slots.len();
        for slot in slots {
            if let Some(entry) = self.entries.get(slot) {
                let path = self.full_path_str(entry).to_string();
                let _ = self.by_path.remove(&path);
                self.tombstone_slot(slot);
            }
        }
        if removed > 0 {
            self.maybe_compact();
            self.bump_generation();
        }
        removed
    }

    /// Remove the entry at `path_prefix` and every descendant under it, returning the count removed.
    pub fn delete_files_under_path(&mut self, path_prefix: &str) -> usize {
        let matching_paths = self.collect_subtree_paths(path_prefix);
        self.delete_files_by_paths(&matching_paths)
    }

    /// Remove all entries on `volume_id` matching any MFT reference in `references`.
    pub fn delete_files_by_mft_references(&mut self, volume_id: i64, references: &[u64]) -> usize {
        let mut removed = 0usize;
        for &reference in references {
            if let Some(slots) = self.by_mft.remove(&(volume_id, reference)) {
                for slot in slots {
                    if let Some(entry) = self.entries.get(slot)
                        && entry.alive
                    {
                        let path = self.full_path_str(entry).to_string();
                        let _ = self.by_path.remove(&path);
                        self.tombstone_slot_without_mft_remove(slot);
                        removed += 1;
                    }
                }
            }
        }
        if removed > 0 {
            self.maybe_compact();
            self.bump_generation();
        }
        removed
    }

    /// Rename a single indexed entry from `old_path` to `new_path` with `new_name`.
    pub fn update_file_path(&mut self, old_path: &str, new_path: &str, new_name: &str) -> bool {
        let Some(mut entry) = self.get_file_by_path(old_path) else {
            return false;
        };
        self.delete_file_by_path(old_path);
        entry.full_path = new_path.to_string();
        entry.name = new_name.to_string();
        if let Some(volume_id) = self.volume_id_for_path(new_path) {
            entry.volume_id = volume_id;
        }
        self.upsert_file(&entry);
        true
    }

    /// Rebase `old_prefix` and all its descendants onto `new_prefix`, returning the moved count.
    pub fn rebase_files_under_path(&mut self, old_prefix: &str, new_prefix: &str, new_name: &str) -> usize {
        let subtree_paths = self.collect_subtree_paths(old_prefix);
        if subtree_paths.is_empty() {
            return 0;
        }
        let target_volume_id = self.volume_id_for_path(new_prefix);
        let mut moved_entries = Vec::with_capacity(subtree_paths.len());

        for path in &subtree_paths {
            let Some(mut entry) = self.get_file_by_path(path) else {
                continue;
            };
            let suffix = path.strip_prefix(old_prefix).unwrap_or("");
            let new_path = format!("{new_prefix}{suffix}");
            if suffix.is_empty() {
                entry.name = new_name.to_string();
            }
            entry.full_path = new_path;
            if let Some(volume_id) = target_volume_id {
                entry.volume_id = volume_id;
            }
            moved_entries.push(entry);
        }

        self.delete_files_by_paths(&subtree_paths);
        let moved = moved_entries.len();
        self.upsert_files(&moved_entries);
        moved
    }

    /// Reconcile a moved file entry atomically in memory, optionally updating its MFT reference.
    pub fn reconcile_moved_file(
        &mut self,
        old_path: &str,
        new_path: &str,
        new_name: &str,
        update_mft: bool,
        mft_reference: Option<u64>,
    ) -> bool {
        let Some(mut entry) = self.get_file_by_path(old_path) else {
            return false;
        };
        let target_volume_id = self.volume_id_for_path(new_path).unwrap_or(entry.volume_id);
        self.delete_file_by_path(old_path);
        self.delete_file_by_path(new_path);

        entry.full_path = new_path.to_string();
        entry.name = new_name.to_string();
        entry.volume_id = target_volume_id;
        if update_mft {
            entry.mft_reference = mft_reference;
        }
        self.upsert_file(&entry);
        true
    }

    /// Reconcile a moved directory subtree against `scope`, pruning entries that fall out of scope.
    pub fn reconcile_moved_directory_in_scope(
        &mut self,
        old_prefix: &str,
        new_prefix: &str,
        new_name: &str,
        scope: &IndexScope,
    ) -> DirectoryMoveOutcome {
        if old_prefix == new_prefix {
            return DirectoryMoveOutcome::default();
        }
        let source_paths = self.collect_subtree_paths(old_prefix);
        if source_paths.is_empty() {
            return DirectoryMoveOutcome::default();
        }
        let target_mount = self.volume_for_path(new_prefix);
        let destination_paths = self.collect_subtree_paths(new_prefix);

        let mut rebased = Vec::with_capacity(source_paths.len());
        let mut pruned = 0usize;
        let mut pruned_directories = Vec::new();
        for path in &source_paths {
            let Some(mut entry) = self.get_file_by_path(path) else {
                continue;
            };
            let suffix = path.strip_prefix(old_prefix).unwrap_or("");
            let new_path = format!("{new_prefix}{suffix}");
            let volume_root = target_mount.as_ref().map(|mount| mount.mount_point.as_str());
            if !scope.is_subtree_entry_included(&new_path, new_prefix, volume_root) {
                pruned += 1;
                if entry.is_directory {
                    pruned_directories.push(new_path);
                }
                continue;
            }
            if suffix.is_empty() {
                entry.name = new_name.to_string();
            }
            entry.full_path = new_path;
            if let Some(ref mount) = target_mount
                && entry.volume_id != mount.volume_id
            {
                entry.volume_id = mount.volume_id;
                entry.mft_reference = None;
            }
            rebased.push(entry);
        }

        self.delete_files_by_paths(&source_paths);
        self.delete_files_by_paths(&destination_paths);
        let moved = rebased.len();
        self.upsert_files(&rebased);

        DirectoryMoveOutcome {
            moved,
            pruned,
            pruned_directories,
        }
    }

    /// Apply a simultaneous batch of file moves in memory so swaps and chains never overwrite one another.
    pub fn reconcile_simultaneous_file_moves(&mut self, moves: &[SimultaneousFileMove]) -> SimultaneousMoveCounts {
        let mut counts = SimultaneousMoveCounts::default();
        if moves.is_empty() {
            return counts;
        }

        let mut snapshots = Vec::with_capacity(moves.len());
        for item in moves {
            snapshots.push(self.get_file_by_path(&item.old_path));
        }

        let mut paths_to_delete: HashSet<String> = HashSet::new();
        let mut entries_to_insert: Vec<FileEntry> = Vec::new();

        for (item, snapshot) in moves.iter().zip(snapshots) {
            let Some(mut entry) = snapshot else {
                counts.not_indexed += 1;
                continue;
            };
            paths_to_delete.insert(item.old_path.clone());
            let Some(ref new_path) = item.new_path else {
                counts.removed += 1;
                continue;
            };
            paths_to_delete.insert(new_path.clone());

            entry.full_path.clone_from(new_path);
            entry.name.clone_from(&item.new_name);
            if let Some(volume_id) = self.volume_id_for_path(new_path) {
                entry.volume_id = volume_id;
            }
            entry.mft_reference = item.mft_reference;
            entries_to_insert.push(entry);
            counts.moved += 1;
        }

        let delete_list: Vec<String> = paths_to_delete.into_iter().collect();
        self.delete_files_by_paths(&delete_list);
        self.upsert_files(&entries_to_insert);
        counts
    }

    /// Reclaim space held by tombstoned entries and string arenas.
    pub fn compact(&mut self) {
        if self.dead_entries == 0 {
            return;
        }
        let live_count = self.by_path.len();
        let mut new_entries = Vec::with_capacity(live_count);
        let mut new_names = String::with_capacity(self.names.len());
        let mut new_lower_names = String::with_capacity(self.lower_names.len());
        let mut new_full_paths = String::with_capacity(self.full_paths.len());
        let mut new_lower_full_paths = String::with_capacity(self.lower_full_paths.len());
        let mut new_by_path = HashMap::with_capacity(live_count);
        let mut new_by_mft: HashMap<(i64, u64), Vec<usize>> = HashMap::with_capacity(self.by_mft.len());

        for entry in &self.entries {
            if !entry.alive {
                continue;
            }
            let name = push_arena(&mut new_names, slice_arena(&self.names, entry.name));
            let lower_name = push_arena(&mut new_lower_names, slice_arena(&self.lower_names, entry.lower_name));
            let full_path_str = slice_arena(&self.full_paths, entry.full_path);
            let full_path = push_arena(&mut new_full_paths, full_path_str);
            let lower_full_path = push_arena(
                &mut new_lower_full_paths,
                slice_arena(&self.lower_full_paths, entry.lower_full_path),
            );

            let slot = new_entries.len();
            new_by_path.insert(full_path_str.to_string(), slot);
            if let Some(mft_reference) = entry.mft_reference {
                new_by_mft
                    .entry((entry.volume_id, mft_reference))
                    .or_default()
                    .push(slot);
            }
            new_entries.push(CompactEntry {
                name,
                lower_name,
                full_path,
                lower_full_path,
                ..*entry
            });
        }

        self.entries = new_entries;
        self.names = new_names;
        self.lower_names = new_lower_names;
        self.full_paths = new_full_paths;
        self.lower_full_paths = new_lower_full_paths;
        self.by_path = new_by_path;
        self.by_mft = new_by_mft;
        self.dead_entries = 0;
    }

    /// Look up an entry by exact `full_path`.
    #[must_use]
    pub fn get_file_by_path(&self, full_path: &str) -> Option<FileEntry> {
        let &slot = self.by_path.get(full_path)?;
        let entry = self.entries.get(slot)?;
        entry.alive.then(|| self.materialize_entry(entry))
    }

    /// Return whether a live entry exists at exact `full_path`.
    #[must_use]
    pub fn contains_path(&self, full_path: &str) -> bool {
        let Some(&slot) = self.by_path.get(full_path) else {
            return false;
        };
        self.entries.get(slot).is_some_and(|entry| entry.alive)
    }

    /// Return all indexed volumes sorted by mount point.
    #[must_use]
    pub fn get_all_volumes(&self) -> Vec<IndexedVolume> {
        let mut volumes: Vec<IndexedVolume> = self.volumes.values().cloned().collect();
        volumes.sort_by(|left, right| left.mount_point.cmp(&right.mount_point));
        volumes
    }

    /// Return aggregate index statistics in O(1) time.
    #[must_use]
    pub fn get_stats(&self) -> DatabaseStats {
        DatabaseStats {
            total_files: self.live_files,
            total_directories: self.live_directories,
            volume_count: self.volumes.len() as u64,
            total_size: self.total_size,
        }
    }

    /// Return file, directory, and size statistics for one `volume_id`.
    #[must_use]
    pub fn get_volume_stats(&self, volume_id: i64) -> VolumeStats {
        let mut stats = VolumeStats::default();
        for entry in &self.entries {
            if !entry.alive || entry.volume_id != volume_id {
                continue;
            }
            if entry.is_directory {
                stats.directory_count += 1;
            } else {
                stats.file_count += 1;
                stats.total_size = stats.total_size.saturating_add(entry.size);
            }
        }
        stats
    }

    /// Return per-volume file, directory, and size statistics keyed by volume ID.
    #[must_use]
    pub fn get_all_volume_stats(&self) -> HashMap<i64, VolumeStats> {
        let mut stats: HashMap<i64, VolumeStats> = HashMap::with_capacity(self.volumes.len());
        for entry in &self.entries {
            if !entry.alive {
                continue;
            }
            let volume_stats = stats.entry(entry.volume_id).or_default();
            if entry.is_directory {
                volume_stats.directory_count += 1;
            } else {
                volume_stats.file_count += 1;
                volume_stats.total_size = volume_stats.total_size.saturating_add(entry.size);
            }
        }
        stats
    }

    /// Append one [`FileEntry`] into the arenas and indexes.
    fn append_entry(&mut self, entry: &FileEntry) {
        let name = push_arena(&mut self.names, &entry.name);
        let lower_name = push_arena_lowercase(&mut self.lower_names, &entry.name);
        let full_path = push_arena(&mut self.full_paths, &entry.full_path);
        let lower_full_path = push_arena_lowercase(&mut self.lower_full_paths, &entry.full_path);

        let slot = self.entries.len();
        self.entries.push(CompactEntry {
            id: entry.id,
            volume_id: entry.volume_id,
            parent_id: entry.parent_id,
            size: entry.size,
            created_time: entry.created_time.map(system_time_to_unix),
            modified_time: entry.modified_time.map(system_time_to_unix),
            mft_reference: entry.mft_reference,
            name,
            lower_name,
            full_path,
            lower_full_path,
            is_directory: entry.is_directory,
            alive: true,
        });

        self.by_path.insert(entry.full_path.clone(), slot);
        if let Some(mft_reference) = entry.mft_reference {
            self.by_mft
                .entry((entry.volume_id, mft_reference))
                .or_default()
                .push(slot);
        }

        if entry.is_directory {
            self.live_directories += 1;
        } else {
            self.live_files += 1;
            self.total_size = self.total_size.saturating_add(entry.size);
        }
    }

    /// Mark `slot` as dead and remove it from the MFT index and live counters.
    fn tombstone_slot(&mut self, slot: usize) {
        let Some(entry) = self.entries.get(slot) else {
            return;
        };
        if !entry.alive {
            return;
        }
        let volume_id = entry.volume_id;
        let mft_reference = entry.mft_reference;
        self.tombstone_slot_without_mft_remove(slot);

        if let Some(reference) = mft_reference
            && let Some(slots) = self.by_mft.get_mut(&(volume_id, reference))
        {
            slots.retain(|&candidate| candidate != slot);
            if slots.is_empty() {
                self.by_mft.remove(&(volume_id, reference));
            }
        }
    }

    /// Mark `slot` as dead and update live counters without touching `by_mft`.
    fn tombstone_slot_without_mft_remove(&mut self, slot: usize) {
        let Some(entry) = self.entries.get_mut(slot) else {
            return;
        };
        if !entry.alive {
            return;
        }
        entry.alive = false;
        self.dead_entries += 1;
        if entry.is_directory {
            self.live_directories = self.live_directories.saturating_sub(1);
        } else {
            self.live_files = self.live_files.saturating_sub(1);
            self.total_size = self.total_size.saturating_sub(entry.size);
        }
    }

    /// Trigger compaction when tombstones exceed the configured ratio and floor.
    fn maybe_compact(&mut self) {
        if self.dead_entries >= COMPACT_MIN_DEAD_ENTRIES && self.dead_entries.saturating_mul(4) > self.entries.len() {
            self.compact();
        }
    }

    /// Increment the logical mutation counter.
    const fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    /// Collect all live `full_path` keys equal to or strictly nested under `path_prefix`.
    fn collect_subtree_paths(&self, path_prefix: &str) -> Vec<String> {
        let mut results = Vec::new();
        if crate::scope::is_unix_path_key(path_prefix) {
            let trimmed = path_prefix.trim_end_matches('/');
            if trimmed.is_empty() {
                for path in self.by_path.keys() {
                    if path.starts_with('/') {
                        results.push(path.clone());
                    }
                }
                return results;
            }
            let slash_prefix = format!("{trimmed}/");
            for path in self.by_path.keys() {
                if path == path_prefix || path == trimmed || path.starts_with(&slash_prefix) {
                    results.push(path.clone());
                }
            }
            return results;
        }

        let trimmed = path_prefix.trim_end_matches(['\\', '/']);
        let slash_prefix = format!("{trimmed}/");
        let backslash_prefix = format!("{trimmed}\\");
        for path in self.by_path.keys() {
            if path == path_prefix
                || path == trimmed
                || path.starts_with(&slash_prefix)
                || path.starts_with(&backslash_prefix)
            {
                results.push(path.clone());
            }
        }
        results
    }

    /// Resolve the best matching volume ID for `path`.
    fn volume_id_for_path(&self, path: &str) -> Option<i64> {
        self.volume_for_path(path).map(|mount| mount.volume_id)
    }

    /// Resolve the best matching volume mount point for `path`.
    fn volume_for_path(&self, path: &str) -> Option<VolumeMount> {
        let mounts: Vec<VolumeMount> = self
            .volumes
            .values()
            .filter_map(|volume| {
                volume.id.map(|volume_id| VolumeMount {
                    volume_id,
                    mount_point: volume.mount_point.clone(),
                })
            })
            .collect();
        find_most_specific_volume(path, &mounts).cloned()
    }

    /// Borrow the original file name slice for `entry`.
    #[inline]
    fn name_str(&self, entry: &CompactEntry) -> &str {
        slice_arena(&self.names, entry.name)
    }

    /// Borrow the lowercased file name slice for `entry`.
    #[inline]
    fn lower_name_str(&self, entry: &CompactEntry) -> &str {
        slice_arena(&self.lower_names, entry.lower_name)
    }

    /// Borrow the original full path slice for `entry`.
    #[inline]
    fn full_path_str(&self, entry: &CompactEntry) -> &str {
        slice_arena(&self.full_paths, entry.full_path)
    }

    /// Borrow the lowercased full path slice for `entry`.
    #[inline]
    fn lower_full_path_str(&self, entry: &CompactEntry) -> &str {
        slice_arena(&self.lower_full_paths, entry.lower_full_path)
    }

    /// Materialize a full owned [`FileEntry`] from a compact slot.
    fn materialize_entry(&self, entry: &CompactEntry) -> FileEntry {
        FileEntry {
            id: entry.id,
            volume_id: entry.volume_id,
            parent_id: entry.parent_id,
            name: self.name_str(entry).to_string(),
            full_path: self.full_path_str(entry).to_string(),
            is_directory: entry.is_directory,
            size: entry.size,
            created_time: entry.created_time.and_then(unix_to_system_time),
            modified_time: entry.modified_time.and_then(unix_to_system_time),
            mft_reference: entry.mft_reference,
        }
    }
}

/// Append `text` to `arena` and return its [`ArenaRange`].
#[inline]
fn push_arena(arena: &mut String, text: &str) -> ArenaRange {
    let offset = arena.len();
    arena.push_str(text);
    ArenaRange {
        offset,
        length: text.len(),
    }
}

/// Append the lowercased form of `text` to `arena` and return its [`ArenaRange`].
#[inline]
fn push_arena_lowercase(arena: &mut String, text: &str) -> ArenaRange {
    let offset = arena.len();
    if text.is_ascii() {
        arena.reserve(text.len());
        for byte in text.bytes() {
            arena.push(char::from(byte.to_ascii_lowercase()));
        }
    } else {
        arena.push_str(&text.to_lowercase());
    }
    ArenaRange {
        offset,
        length: arena.len() - offset,
    }
}

/// Borrow `range` out of `arena`.
#[inline]
fn slice_arena(arena: &str, range: ArenaRange) -> &str {
    arena.get(range.offset..range.offset + range.length).unwrap_or("")
}

#[cfg(test)]
mod test_memory_index_parity {
    use super::*;
    use crate::types::VolumeType;

    fn seeded_database_and_memory() -> (Database, MemoryIndex, i64) {
        let mut database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("MEM-VOL".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();

        let entries = [
            FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "Docs".into(),
                full_path: "C:\\Docs".into(),
                is_directory: true,
                size: 0,
                created_time: None,
                modified_time: None,
                mft_reference: Some(10),
            },
            FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "Report_2026.pdf".into(),
                full_path: "C:\\Docs\\Report_2026.pdf".into(),
                is_directory: false,
                size: 1_500,
                created_time: None,
                modified_time: None,
                mft_reference: Some(11),
            },
            FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "report_2026.txt".into(),
                full_path: "C:\\Archive\\report_2026.txt".into(),
                is_directory: false,
                size: 2_500,
                created_time: None,
                modified_time: None,
                mft_reference: Some(12),
            },
            FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "Config_Backup.json".into(),
                full_path: "C:\\App\\Config_Backup.json".into(),
                is_directory: false,
                size: 800,
                created_time: None,
                modified_time: None,
                mft_reference: Some(13),
            },
            FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "notes.txt".into(),
                full_path: "C:\\Docs\\notes.txt".into(),
                is_directory: false,
                size: 250,
                created_time: None,
                modified_time: None,
                mft_reference: Some(14),
            },
        ];

        database.insert_files_batch(&entries).unwrap();
        let memory = MemoryIndex::load_from_database(&database).unwrap();
        (database, memory, volume_id)
    }

    #[test]
    fn search_modes_match_database_exactly() {
        let (database, memory, volume_id) = seeded_database_and_memory();

        assert_eq!(memory.get_stats(), database.get_stats().unwrap());
        assert_eq!(
            memory.get_volume_stats(volume_id),
            database.get_volume_stats(volume_id).unwrap()
        );
        assert_eq!(memory.get_all_volumes(), database.get_all_volumes().unwrap());

        assert_eq!(
            memory.search_by_name("report", 50),
            database.search_by_name("report", 50).unwrap()
        );
        assert_eq!(
            memory.search_by_name_with_case("Report", true, 50),
            database.search_by_name_with_case("Report", true, 50).unwrap()
        );
        assert_eq!(
            memory.search_by_names_all(&["config".into(), "json".into()], 50),
            database
                .search_by_names_all(&["config".into(), "json".into()], 50)
                .unwrap()
        );
        assert_eq!(
            memory.search_by_exact_name("notes.txt", 50),
            database.search_by_exact_name("notes.txt", 50).unwrap()
        );
        assert_eq!(
            memory.search_by_glob("*.txt", 50),
            database.search_by_glob("*.txt", 50).unwrap()
        );
        assert_eq!(
            memory.search_by_globs_all(&["*report*".into(), "*.pdf".into()], 50),
            database
                .search_by_globs_all(&["*report*".into(), "*.pdf".into()], 50)
                .unwrap()
        );
        assert_eq!(
            memory.search_by_regex(r"^report_\d+\.", false, 50).unwrap(),
            database.search_by_regex(r"^report_\d+\.", false, 50).unwrap()
        );
        assert_eq!(
            memory
                .search_by_regexes_all(&[r"report".into(), r"2026".into()], false, 50)
                .unwrap(),
            database
                .search_by_regexes_all(&[r"report".into(), r"2026".into()], false, 50)
                .unwrap()
        );
        assert_eq!(
            memory.search_by_path("docs", 50),
            database.search_by_path("docs", 50).unwrap()
        );
        assert_eq!(memory.find_duplicates(), database.find_duplicates().unwrap());
    }

    #[test]
    fn mutations_and_compaction_preserve_consistency() {
        let (_, mut memory, volume_id) = seeded_database_and_memory();

        assert_eq!(memory.len(), 5);
        assert!(memory.reconcile_moved_file(
            "C:\\Docs\\notes.txt",
            "C:\\Docs\\renamed.txt",
            "renamed.txt",
            true,
            Some(99),
        ));
        assert!(memory.get_file_by_path("C:\\Docs\\notes.txt").is_none());
        let renamed = memory.get_file_by_path("C:\\Docs\\renamed.txt").unwrap();
        assert_eq!(renamed.mft_reference, Some(99));

        assert_eq!(memory.delete_files_by_mft_references(volume_id, &[99]), 1);
        assert!(memory.get_file_by_path("C:\\Docs\\renamed.txt").is_none());

        let scope = IndexScope::new(vec!["C:".into()], Vec::new(), Vec::new());
        let outcome = memory.reconcile_moved_directory_in_scope("C:\\Docs", "C:\\Documents", "Documents", &scope);
        assert_eq!(outcome.moved, 2);
        assert!(memory.get_file_by_path("C:\\Documents\\Report_2026.pdf").is_some());

        let swaps = [
            SimultaneousFileMove {
                old_path: "C:\\Documents\\Report_2026.pdf".into(),
                new_path: Some("C:\\Archive\\report_2026.txt".into()),
                new_name: "report_2026.txt".into(),
                mft_reference: None,
            },
            SimultaneousFileMove {
                old_path: "C:\\Archive\\report_2026.txt".into(),
                new_path: Some("C:\\Documents\\Report_2026.pdf".into()),
                new_name: "Report_2026.pdf".into(),
                mft_reference: None,
            },
        ];
        let swap_counts = memory.reconcile_simultaneous_file_moves(&swaps);
        assert_eq!(swap_counts.moved, 2);
        assert_eq!(
            memory.get_file_by_path("C:\\Archive\\report_2026.txt").unwrap().size,
            1_500
        );
        assert_eq!(
            memory.get_file_by_path("C:\\Documents\\Report_2026.pdf").unwrap().size,
            2_500
        );

        memory.compact();
        assert_eq!(memory.dead_entries, 0);
        assert_eq!(memory.len(), 4);
        assert_eq!(memory.get_stats().total_files, 3);
        assert_eq!(memory.get_stats().total_directories, 1);
    }

    #[test]
    fn moved_directory_prunes_descendants_under_excluded_ancestor() {
        let mut database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("VOL".into(), "/".into(), VolumeType::Local))
            .unwrap();
        let entries = vec![
            FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "src".into(),
                full_path: "/root/src".into(),
                is_directory: true,
                size: 0,
                created_time: None,
                modified_time: None,
                mft_reference: Some(10),
            },
            FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "secret".into(),
                full_path: "/root/src/secret".into(),
                is_directory: true,
                size: 0,
                created_time: None,
                modified_time: None,
                mft_reference: Some(11),
            },
            FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "nested.txt".into(),
                full_path: "/root/src/secret/sub/nested.txt".into(),
                is_directory: false,
                size: 42,
                created_time: None,
                modified_time: None,
                mft_reference: Some(12),
            },
            FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "keep.txt".into(),
                full_path: "/root/src/keep.txt".into(),
                is_directory: false,
                size: 7,
                created_time: None,
                modified_time: None,
                mft_reference: Some(13),
            },
        ];
        database.insert_files_batch(&entries).unwrap();
        let mut memory = MemoryIndex::load_from_database(&database).unwrap();

        let scope = IndexScope::new(vec!["/root".into()], Vec::new(), vec!["secret".into()]);
        let db_outcome = database
            .reconcile_moved_directory_in_scope("/root/src", "/root/dst", "dst", &scope)
            .unwrap();
        let mem_outcome = memory.reconcile_moved_directory_in_scope("/root/src", "/root/dst", "dst", &scope);

        assert_eq!(mem_outcome.moved, db_outcome.moved);
        assert_eq!(mem_outcome.pruned, db_outcome.pruned);
        assert_eq!(mem_outcome.moved, 2);
        assert_eq!(mem_outcome.pruned, 2);
        assert!(
            database
                .get_file_by_path("/root/dst/secret/sub/nested.txt")
                .unwrap()
                .is_none()
        );
        assert!(memory.get_file_by_path("/root/dst/secret/sub/nested.txt").is_none());
        assert_eq!(
            memory.get_file_by_path("/root/dst/keep.txt").unwrap().mft_reference,
            Some(13),
            "same-volume move must preserve MFT reference in MemoryIndex just like Database"
        );
    }

    #[test]
    fn unix_paths_with_literal_backslashes_are_not_split() {
        let mut database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("VOL".into(), "/".into(), VolumeType::Local))
            .unwrap();
        let entries = vec![
            FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "dir".into(),
                full_path: "/data/dir".into(),
                is_directory: true,
                size: 0,
                created_time: None,
                modified_time: None,
                mft_reference: None,
            },
            FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: "inside.txt".into(),
                full_path: "/data/dir/inside.txt".into(),
                is_directory: false,
                size: 10,
                created_time: None,
                modified_time: None,
                mft_reference: None,
            },
            FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: r"dir\sibling.txt".into(),
                full_path: r"/data/dir\sibling.txt".into(),
                is_directory: false,
                size: 20,
                created_time: None,
                modified_time: None,
                mft_reference: None,
            },
        ];
        database.insert_files_batch(&entries).unwrap();
        let mut memory = MemoryIndex::load_from_database(&database).unwrap();

        let db_deleted = database.delete_files_under_path("/data/dir").unwrap();
        let mem_deleted = memory.delete_files_under_path("/data/dir");
        assert_eq!(db_deleted, 2);
        assert_eq!(mem_deleted, 2);
        assert!(database.get_file_by_path(r"/data/dir\sibling.txt").unwrap().is_some());
        assert!(memory.get_file_by_path(r"/data/dir\sibling.txt").is_some());

        assert_eq!(
            crate::web_query::parent_directory_of(r"/data/dir\sibling.txt"),
            Some("/data".to_string())
        );
        let crumbs = crate::web_query::build_breadcrumbs(r"/data/dir\sibling.txt");
        assert_eq!(
            crumbs.last().map(|crumb| crumb.label.as_str()),
            Some(r"dir\sibling.txt")
        );
        assert_ne!(
            crate::web_query::normalize_directory_key(r"/data/dir\"),
            crate::web_query::normalize_directory_key("/data/dir")
        );
    }

    #[test]
    fn unicode_context_sensitive_lowercasing_matches_database() {
        let mut database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("VOL".into(), "/".into(), VolumeType::Local))
            .unwrap();
        let entry = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "ΚΟΣΜΟΣ 1.txt".into(),
            full_path: "/data/ΚΟΣΜΟΣ 1.txt".into(),
            is_directory: false,
            size: 128,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database.insert_files_batch(&[entry]).unwrap();
        let memory = MemoryIndex::load_from_database(&database).unwrap();

        assert_eq!(
            memory.search_by_name("κοσμος", 10),
            database.search_by_name("κοσμος", 10).unwrap()
        );
        assert_eq!(memory.search_by_name("κοσμος", 10).len(), 1);
        assert_eq!(
            memory.search_by_exact_name("κοσμος 1.txt", 10),
            database.search_by_exact_name("κοσμος 1.txt", 10).unwrap()
        );
        assert_eq!(memory.search_by_exact_name("κοσμος 1.txt", 10).len(), 1);
        assert_eq!(
            memory.search_by_glob("*μος 1.txt", 10),
            database.search_by_glob("*μος 1.txt", 10).unwrap()
        );
        assert_eq!(memory.search_by_glob("*μος 1.txt", 10).len(), 1);
    }
}
